#!/usr/bin/env bash
# Mayor review demands namespace-cleanup evidence from a --focus run. `sonobuoy
# delete` prints nothing when no previous run exists, so 06-run-sonobuoy.sh logs
# the line itself, but only when the sonobuoy namespace is verifiably gone -- a
# line printed unconditionally would be false evidence. The real function is
# extracted from the real script and run against a kubectl stub.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
SCRIPT="$DIR/conformance/06-run-sonobuoy.sh"

PASS=0
FAIL=0
check() {
  if [ "$2" = "$3" ]; then echo "PASS: $1"; PASS=$(( PASS + 1 )); else echo "FAIL: $1 (got '$3', want '$2')"; FAIL=$(( FAIL + 1 )); fi
}

T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
sed -n '/^run_bounded() {/,/^}/p;/^log_sonobuoy_namespace_gone() {/,/^}/p' "$SCRIPT" > "$T/fn.sh"
[ -s "$T/fn.sh" ] || { echo "FAIL: log_sonobuoy_namespace_gone not found in $SCRIPT"; exit 1; }

mkdir "$T/bin"
# MODE=present: namespace exists; notfound: API says NotFound; down: connection refused.
cat > "$T/bin/kubectl" <<'STUB'
#!/usr/bin/env bash
case "$MODE" in
  present) echo "NAME      STATUS   AGE"; exit 0 ;;
  notfound) echo 'Error from server (NotFound): namespaces "sonobuoy" not found' >&2; exit 1 ;;
  down) echo 'The connection to the server 127.0.0.1:6443 was refused - did you specify the right host or port?' >&2; exit 1 ;;
esac
STUB
chmod +x "$T/bin/kubectl"

run() {
  PATH="$T/bin:$PATH" MODE="$1" KUBECONFIG=/dev/null \
    bash -c "source '$T/fn.sh'; log_sonobuoy_namespace_gone"
}

check "logs the cleanup line only when the API reports NotFound (also when no previous run existed)" \
  'Namespace "sonobuoy" has been deleted' "$(run notfound)"
check "API failure warns instead of claiming deletion -- an unreachable API is not evidence the namespace is gone" \
  'WARN: could not verify sonobuoy namespace deletion: The connection to the server 127.0.0.1:6443 was refused - did you specify the right host or port?' "$(run down)"
check "logs nothing while the sonobuoy namespace still exists -- false evidence would hide a stuck cleanup" \
  "" "$(run present)"

# run_bounded reports a timeout as 124 the moment the child is gone; the kill and the timeout
# marker must not race, or callers see 143 and mistake a hang for a plain failure.
for _ in 1 2 3 4 5; do
  rb=0; bash -c "source '$T/fn.sh'; run_bounded 1 sleep 30" || rb=$?
  [ "$rb" = 124 ] || break
done
check "run_bounded returns 124 for a timed-out child on every attempt -- a lost marker turns a hang into an unreported plain failure" 124 "$rb"
rb=0; bash -c "source '$T/fn.sh'; run_bounded 30 true" || rb=$?
check "run_bounded returns 0 for a child that finishes in time -- a stray timeout marker would fail healthy teardowns" 0 "$rb"

# Post-run teardown: without it a --focus gate leaves the sonobuoy namespace
# behind (cleanup used to run only before a run). It must fire from the EXIT
# trap so failures are covered too, and must not alter the script's exit status.
sed -n '/^SONOBUOY_[A-Z_]*=/p;/^teardown_sonobuoy_namespace() {/,/^}/p;/^_exit_cleanup() {/,/^}/p' "$SCRIPT" > "$T/teardown.sh"
grep -q '^trap _exit_cleanup EXIT$' "$SCRIPT" && TRAP_WIRED=1 || TRAP_WIRED=0
check "06-run-sonobuoy.sh wires _exit_cleanup as its EXIT trap" 1 "$TRAP_WIRED"

cat > "$T/bin/limactl" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  *"sonobuoy delete"*) echo "limactl-delete" >> "$CALLS" ;;
  *"sonobuoy status"*) exit 1 ;;
esac
STUB
chmod +x "$T/bin/limactl"

run_exit_cleanup() {
  : > "$T/calls"
  PATH="$T/bin:$PATH" MODE=notfound CALLS="$T/calls" KUBECONFIG=/dev/null VM_NAME=vm \
    _TEARDOWN_SONOBUOY="$1" REWRITTEN="$T/rewritten" _WATCHDOG_PID="" \
    bash -c "source '$T/fn.sh'; source '$T/teardown.sh'; trap _exit_cleanup EXIT; exit 7"
}

OUT=$(run_exit_cleanup 1) && RC=0 || RC=$?
check "armed EXIT trap deletes the sonobuoy namespace and logs it after the run" \
  'Namespace "sonobuoy" has been deleted' "$(printf '%s\n' "$OUT" | grep 'has been deleted' || true)"
check "armed EXIT trap issues sonobuoy delete" "limactl-delete" "$(cat "$T/calls")"
check "teardown preserves the script's exit status -- a failed spec run must stay failed" 7 "$RC"
OUT=$(run_exit_cleanup 0) && RC=0 || RC=$?
check "unarmed EXIT trap (script died before the run) deletes nothing" "" "$(cat "$T/calls")"

# An interrupt before pod-log evacuation must leave the namespace (and its
# pod logs) in place, so the flag may only be armed after the evacuation loop.
: > "$T/calls"
OUT=$(PATH="$T/bin:$PATH" MODE=notfound CALLS="$T/calls" KUBECONFIG=/dev/null VM_NAME=vm \
  _TEARDOWN_SONOBUOY=0 REWRITTEN="$T/rewritten" _WATCHDOG_PID="" \
  bash -c "source '$T/fn.sh'; source '$T/teardown.sh'; trap _exit_cleanup EXIT; kill -TERM \$\$" 2>&1) || true
check "SIGTERM before evacuation leaves the sonobuoy namespace undeleted -- deleting it would lose the pod logs" "" "$(cat "$T/calls")"
ARM_LINES=$(grep -n '^_TEARDOWN_SONOBUOY=1$' "$SCRIPT" | cut -d: -f1)
EVAC_END=$(grep -n 'pod-logs-evacuation.tar.gz 2>/dev/null || true$' "$SCRIPT" | tail -1 | cut -d: -f1)
RETRIEVE_FAIL=$(grep -n 'sonobuoy retrieve produced no results tarball" >&2; exit 1' "$SCRIPT" | tail -1 | cut -d: -f1)
COPY_FAIL=$(grep -n 'failed to copy results tarball' "$SCRIPT" | tail -1 | cut -d: -f1)
check "flag is armed exactly once" 1 "$(printf '%s\n' "$ARM_LINES" | wc -l | tr -d ' ')"
[ "$ARM_LINES" -gt "$EVAC_END" ] && ARMED_AFTER=1 || ARMED_AFTER=0
check "flag is armed only after pod-log evacuation, an interrupt must not delete unevacuated logs" 1 "$ARMED_AFTER"
[ -n "$RETRIEVE_FAIL" ] && [ "$ARM_LINES" -gt "$RETRIEVE_FAIL" ] && ARMED_AFTER=1 || ARMED_AFTER=0
check "flag is armed only after a successful retrieve, a failed retrieve must not delete the only copy of the results" 1 "$ARMED_AFTER"
[ -n "$COPY_FAIL" ] && [ "$ARM_LINES" -gt "$COPY_FAIL" ] && ARMED_AFTER=1 || ARMED_AFTER=0
check "flag is armed only after the tarball is copied to the host, a failed copy must not delete the only copy of the results" 1 "$ARMED_AFTER"
grep -q 'copied results tarball .* is missing or empty' "$SCRIPT" && VERIFIED=1 || VERIFIED=0
check "host copy is verified present before arming" 1 "$VERIFIED"

# A drain that never completes must not hang the EXIT path or change its status.
cat > "$T/bin/limactl" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  *"sonobuoy delete"*) echo "limactl-delete" >> "$CALLS" ;;
  *"sonobuoy status"*) exit 0 ;;
esac
STUB
: > "$T/calls"
START=$SECONDS
OUT=$(PATH="$T/bin:$PATH" MODE=present CALLS="$T/calls" KUBECONFIG=/dev/null VM_NAME=vm \
  SONOBUOY_DRAIN_TIMEOUT_SECONDS=3 _TEARDOWN_SONOBUOY=1 REWRITTEN="$T/rewritten" _WATCHDOG_PID="" \
  timeout 30 bash -c "source '$T/fn.sh'; source '$T/teardown.sh'; trap _exit_cleanup EXIT; exit 7" 2>&1) && RC=0 || RC=$?
ELAPSED=$(( SECONDS - START ))
check "never-draining namespace preserves the script's exit status (not a timeout kill) instead of hanging" 7 "$RC"
[ "$ELAPSED" -lt 15 ] && BOUNDED=1 || BOUNDED=0
check "drain wait returns within its deadline -- an unbounded wait hangs every run's exit" 1 "$BOUNDED"
check "drain timeout is logged loudly" 1 "$(printf '%s\n' "$OUT" | grep -c 'did not drain within 3s')"

# Pre-run: an undrained namespace must abort, never let a run reach a verdict.
OUT=$(PATH="$T/bin:$PATH" MODE=present CALLS="$T/calls" KUBECONFIG=/dev/null VM_NAME=vm \
  SONOBUOY_DRAIN_TIMEOUT_SECONDS=3 \
  timeout 30 bash -c "source '$T/fn.sh'; source '$T/teardown.sh'; teardown_sonobuoy_namespace pre 'pre'; echo REACHED-RUN" 2>&1) && RC=0 || RC=$?
check "pre-run drain timeout exits non-zero -- continuing would grade a run against a dirty namespace" 1 "$RC"
check "pre-run drain timeout does not fall through to the run" 0 "$(printf '%s\n' "$OUT" | grep -c 'REACHED-RUN')"
check "pre-run drain timeout says it refuses to start a run" 1 "$(printf '%s\n' "$OUT" | grep -c 'refusing to start a run')"

# The delete itself runs under the same budget: --wait can block forever on a stuck finalizer.
cat > "$T/bin/limactl" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  *"sonobuoy delete"*) echo "$*" >> "$CALLS" ;;
  *"sonobuoy status"*) exit 1 ;;
esac
STUB
: > "$T/calls"
PATH="$T/bin:$PATH" MODE=notfound CALLS="$T/calls" KUBECONFIG=/dev/null VM_NAME=vm \
  SONOBUOY_DRAIN_TIMEOUT_SECONDS=42 \
  bash -c "source '$T/fn.sh'; source '$T/teardown.sh'; teardown_sonobuoy_namespace pre 'pre'" >/dev/null 2>&1
check "sonobuoy delete --wait runs under timeout with the drain budget -- an unbounded delete hangs the run before the drain deadline applies" 1 \
  "$(grep -c 'sudo timeout 42 sonobuoy delete --all --wait' "$T/calls")"

# Real `limactl shell` forks ssh, and real kubectl may fork helpers: a hung stub
# must therefore leave a NON-exec grandchild, and teardown must kill the whole
# process group. A surviving grandchild keeps the caller's stdout open and
# hangs the run's exit.
HANG_STUB='#!/usr/bin/env bash
sleep 120 &
echo $! >> "$GC"
wait'
pid_alive() { # a zombie awaiting reaping is dead
  local st
  st=$(ps -o stat= -p "$1" 2>/dev/null) || return 1
  [ -n "$st" ] && [[ "$st" != Z* ]]
}
# SIGTERM delivery is asynchronous: under load the grandchild can outlive the teardown's return
# by a scheduling quantum, so poll for its death instead of sampling once.
grandchildren_dead() {
  local p n=0 alive=0 tries
  [ -s "$GC" ] || { echo "no-grandchild-recorded"; return; }
  while read -r p; do
    n=$(( n + 1 ))
    for tries in $(seq 1 100); do
      pid_alive "$p" || break
      sleep 0.1
    done
    pid_alive "$p" && alive=$(( alive + 1 ))
  done < "$GC"
  [ "$alive" -eq 0 ] && echo "dead" || echo "$alive-of-$n-alive"
}
run_hang() {
  : > "$GC"
  START=$SECONDS
  OUT=$(PATH="$T/bin:$PATH" MODE=present CALLS="$T/calls" KUBECONFIG=/dev/null VM_NAME=vm GC="$GC" \
    SONOBUOY_DRAIN_TIMEOUT_SECONDS=2 SONOBUOY_HOST_GRACE_SECONDS=1 SONOBUOY_KUBECTL_TIMEOUT_SECONDS=1 \
    _TEARDOWN_SONOBUOY=1 REWRITTEN="$T/rewritten" _WATCHDOG_PID="" \
    timeout 60 bash -c "source '$T/fn.sh'; source '$T/teardown.sh'; trap _exit_cleanup EXIT; exit 7" 2>&1) && RC=0 || RC=$?
  ELAPSED=$(( SECONDS - START ))
}
GC="$T/grandchildren"

printf '%s\n' "$HANG_STUB" > "$T/bin/limactl"
run_hang
check "hung limactl in post-run teardown preserves the script's exit status" 7 "$RC"
[ "$ELAPSED" -lt 25 ] && BOUNDED=1 || BOUNDED=0
check "hung limactl cannot hold the EXIT path past the drain deadline plus grace" 1 "$BOUNDED"
check "hung limactl's grandchild (ssh) is killed with its process group, not reparented and left holding stdout" dead "$(grandchildren_dead)"
check "hung limactl is reported as not drained, never as drained" 1 "$(printf '%s\n' "$OUT" | grep -c 'did not drain within 2s')"

cat > "$T/bin/limactl" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  *"sonobuoy status"*) exit 1 ;;
esac
STUB
printf '%s\n' "$HANG_STUB" > "$T/bin/kubectl"
run_hang
check "hung host kubectl in post-run teardown preserves the script's exit status" 7 "$RC"
[ "$ELAPSED" -lt 25 ] && BOUNDED=1 || BOUNDED=0
check "hung host kubectl cannot hold the EXIT path past its bound" 1 "$BOUNDED"
check "hung host kubectl's grandchild is killed with its process group" dead "$(grandchildren_dead)"
check "hung host kubectl is not reported as a verified deletion" 0 "$(printf '%s\n' "$OUT" | grep -c 'has been deleted')"

# Pre-run: a wedged limactl on every call must still fail the script at the deadline.
printf '%s\n' "$HANG_STUB" > "$T/bin/limactl"
cat > "$T/bin/kubectl" <<'STUB'
#!/usr/bin/env bash
echo "NAME      STATUS   AGE"
STUB
: > "$GC"
START=$SECONDS
OUT=$(PATH="$T/bin:$PATH" CALLS="$T/calls" KUBECONFIG=/dev/null VM_NAME=vm GC="$GC" \
  SONOBUOY_DRAIN_TIMEOUT_SECONDS=3 SONOBUOY_HOST_GRACE_SECONDS=1 \
  timeout 60 bash -c "source '$T/fn.sh'; source '$T/teardown.sh'; teardown_sonobuoy_namespace pre 'pre'; echo REACHED-RUN" 2>&1) && RC=0 || RC=$?
ELAPSED=$(( SECONDS - START ))
check "pre-run hung limactl exits 1 -- a wedged transport must not read as drained" 1 "$RC"
check "pre-run hung limactl does not fall through to the run" 0 "$(printf '%s\n' "$OUT" | grep -c 'REACHED-RUN')"
[ "$ELAPSED" -lt 25 ] && BOUNDED=1 || BOUNDED=0
check "pre-run hung limactl exits at the deadline instead of blocking forever" 1 "$BOUNDED"
check "pre-run hung limactl's grandchildren are all killed" dead "$(grandchildren_dead)"

# Pre-run: a limactl transport failure (rc 255) is not evidence the namespace drained.
cat > "$T/bin/limactl" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  *"sonobuoy status"*) exit 255 ;;
esac
STUB
cat > "$T/bin/kubectl" <<'STUB'
#!/usr/bin/env bash
echo "NAME      STATUS   AGE"
STUB
START=$SECONDS
OUT=$(PATH="$T/bin:$PATH" CALLS="$T/calls" KUBECONFIG=/dev/null VM_NAME=vm \
  SONOBUOY_DRAIN_TIMEOUT_SECONDS=3 \
  timeout 40 bash -c "source '$T/fn.sh'; source '$T/teardown.sh'; teardown_sonobuoy_namespace pre 'pre'; echo REACHED-RUN" 2>&1) && RC=0 || RC=$?
ELAPSED=$(( SECONDS - START ))
check "pre-run limactl rc 255 with the namespace still present exits 1 -- a transient ssh error must not start a run on an undrained namespace" 1 "$RC"
check "pre-run limactl rc 255 does not fall through to the run" 0 "$(printf '%s\n' "$OUT" | grep -c 'REACHED-RUN')"
[ "$ELAPSED" -ge 3 ] && WAITED=1 || WAITED=0
check "pre-run limactl rc 255 keeps polling until the deadline" 1 "$WAITED"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
