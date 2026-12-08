#!/usr/bin/env bash
# Logic test for the release-gate progress watchdog (scripts/release-gate/lib.sh, "progress
# watchdog") against a fake kubectl on PATH. The point of the watchdog: a wait that is slow but
# progressing must still pass (no false FAIL on a 1 GiB node), while a hung init or a crash loop
# must fail within the stall window instead of burning the full fixed timeout. No VM needed.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib.sh
. "$HERE/lib.sh"

PASS=0; FAIL=0
assert() {
  local label="$1" ok="$2"
  if [ "$ok" = 1 ]; then echo "PASS: $label"; PASS=$((PASS + 1)); else echo "FAIL: $label"; FAIL=$((FAIL + 1)); fi
}
yes_if() { if "$@"; then echo 1; else echo 0; fi; }
no_if() { if "$@"; then echo 0; else echo 1; fi; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAKE_DIR="$TMP/state"; export FAKE_DIR
mkdir -p "$TMP/bin" "$FAKE_DIR"

# Fake kubectl. State files are indexed by poll tick (<name>.<tick>, the latest file at or below
# the current tick wins); the tick advances once per pod-status probe, i.e. once per poll.
cat > "$TMP/bin/kubectl" <<'EOF'
#!/usr/bin/env bash
F="$FAKE_DIR"
if [ -f "$F/fail_rc" ]; then cat "$F/fail_msg" >&2; exit "$(cat "$F/fail_rc")"; fi
tick="$(cat "$F/tick" 2>/dev/null || echo 0)"
pick() { local i=$tick; while [ "$i" -ge 0 ]; do [ -f "$F/$1.$i" ] && { cat "$F/$1.$i"; return 0; }; i=$((i - 1)); done; }
case "$*" in
  *containerStatuses*) tick=$((tick + 1)); echo "$tick" > "$F/tick"; pick pods ;;
  *" logs "*) pick logs ;;
  *events*) pick events ;;
  *"get deployment"*) pick deploy ;;
  *lastTransitionTime*) pick nodecond ;;
  *"kube-system get pods"*) pick kspods ;;
  *"get nodes"*) pick node ;;
  *"get pods"*) pick ready ;;
esac
EOF
chmod +x "$TMP/bin/kubectl"

# Fake journalctl -k: prints $FAKE_DIR/klog ("<epoch> kernel: <msg>" lines, as -o short-unix).
cat > "$TMP/bin/journalctl" <<'EOF'
#!/usr/bin/env bash
if [ "$1" = -u ]; then
  [ ! -f "$FAKE_DIR/journal_fail" ] || { echo "Failed to open journal" >&2; exit 1; }
  cat "$FAKE_DIR/j.$2" 2>/dev/null || true; exit 0
fi
if [ -f "$FAKE_DIR/klog_fail" ]; then echo "Failed to open journal" >&2; exit 1; fi
cat "$FAKE_DIR/klog" 2>/dev/null || true
EOF
chmod +x "$TMP/bin/journalctl"

# Fake systemctl show -p ...: prints $FAKE_DIR/unit.<name> (KEY=VALUE lines), healthy by default.
cat > "$TMP/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
[ ! -f "$FAKE_DIR/systemctl_fail" ] || { echo "Failed to connect to bus" >&2; exit 1; }
cat "$FAKE_DIR/unit.${@: -1}" 2>/dev/null || printf 'ActiveState=active\nSubState=running\nNRestarts=0\n'
EOF
chmod +x "$TMP/bin/systemctl"
cat > "$TMP/bin/fuser" <<'EOF'
#!/usr/bin/env bash
[ -f "$FAKE_DIR/fuser_held" ] || exit 1
FP="$(cat "$FAKE_DIR/fuser_pid" 2>/dev/null || echo 4242)"
if [ "$1" = -v ]; then echo "${@: -1}: root 4242 F.... unattended-upgr"; else echo "$FP"; fi
EOF
chmod +x "$TMP/bin/fuser"
PATH="$TMP/bin:$PATH"
k() { kubectl "$@"; }

# Virtual clock for the tick-driven sections: the fake kubectl changes state per poll, not per
# second, so a wall-clock stall window turns CPU starvation (one poll taking seconds) into a
# false stall. date +%s and sleep advance by whole poll intervals instead; dropped before the
# install stage, whose writers are real background processes.
VNOW="$(command date +%s)"
date() { if [ "${1:-}" = +%s ]; then echo "$VNOW"; else command date "$@"; fi; }
sleep() { VNOW=$((VNOW + ${1%%.*})); }
RG_POLL_SECS=1
RG_STALL_SECS=3

reset() { rm -f "$FAKE_DIR"/*; }
RUNNING='pod|mariadb-0|Running|False|/0/;'

wait_mariadb() { # backstop
  RC=0
  rg_wait_workload mariadb default app.kubernetes.io/name=mariadb - "$1" || RC=$?
}

# ---- progressing but slow: passes ----
# Each variant keeps every other signal constant, so a watchdog that ignores that one signal
# stalls at 2 s and FAILs a run that was healthy (init that takes 3 s here, minutes on e2-micro).
for sig in logs events pod-state; do
  reset
  echo "$RUNNING" > "$FAKE_DIR/pods.0"
  for i in $(seq 1 24); do
    case "$sig" in
      logs) echo "init step $i" > "$FAKE_DIR/logs.$i" ;;
      events) echo "Pulled$i;" > "$FAKE_DIR/events.$i" ;;
      pod-state) echo "pod|mariadb-0|Pending|False|$([ $((i % 2)) = 0 ] && echo ContainerCreating || echo PodInitializing)/0/;" > "$FAKE_DIR/pods.$i" ;;
    esac
  done
  echo True > "$FAKE_DIR/ready.25"
  wait_mariadb 120
  assert "slow wait progressing only by $sig outlives the stall window and passes (a false FAIL would reject a healthy slow node)" \
    "$([ "$RC" = 0 ] && [ "$RG_WAIT_SECS" -ge 3 ] && echo 1 || echo 0)"
done

# ---- stall: fails within the window, not at the backstop ----
reset
echo "$RUNNING" > "$FAKE_DIR/pods.0"
echo "Initializing database files" > "$FAKE_DIR/logs.0"
wait_mariadb 60
assert "no signal changes for 3 s -> stalled (rc 1), not the rc 3 backstop at 60 s: a hung init must not burn the full fixed timeout" \
  "$([ "$RC" = 1 ] && [ "$RG_WAIT_SECS" -le 10 ] && echo 1 || echo 0)"
assert "stall reason names the workload and the last log line so the operator sees where it hung" \
  "$([[ "$RG_WAIT_REASON" == "mariadb stalled: no progress for"*"last log line: Initializing database files" ]] && echo 1 || echo 0)"
assert "a stall without a catalogued signature carries no 'known incident' tag" \
  "$([[ "$RG_WAIT_REASON" != *"known incident"* ]] && echo 1 || echo 0)"

reset
echo "$RUNNING" > "$FAKE_DIR/pods.0"
printf '%s\n' "Initializing database files" "[Warning] Signal handler thread did not exit in a timely manner. Continuing to wait for it to stop.." > "$FAKE_DIR/logs.0"
wait_mariadb 60
assert "the 2026-11-16 MariaDB AppArmor hang log signature is named in the stall reason (incident catalogue)" \
  "$([ "$RC" = 1 ] && [[ "$RG_WAIT_REASON" == *"known incident: mariadb-apparmor-signal-hang" ]] && echo 1 || echo 0)"

# ---- stuck: fails immediately, without waiting out the stall window ----
RG_STALL_SECS=60
stuck_case() { # label pod-line expected-substring
  reset
  echo "$2" > "$FAKE_DIR/pods.0"
  wait_mariadb 300
  assert "$1 -> stuck at once (rc 2, no 60 s stall wait): the pod cannot recover by waiting" \
    "$([ "$RC" = 2 ] && [ "$RG_WAIT_SECS" -lt 60 ] && [[ "$RG_WAIT_REASON" == *"stuck: mariadb-0 $3"* ]] && echo 1 || echo 0)"
}
stuck_case "CrashLoopBackOff" 'pod|mariadb-0|Running|False|CrashLoopBackOff/2/Error;' CrashLoopBackOff
stuck_case "ImagePullBackOff" 'pod|mariadb-0|Pending|False|ImagePullBackOff/0/;' ImagePullBackOff
stuck_case "ErrImagePull" 'pod|mariadb-0|Pending|False|ErrImagePull/0/;' ErrImagePull
stuck_case "OOMKilled last termination" 'pod|mariadb-0|Running|False|/1/OOMKilled;' OOMKilled
stuck_case "restartCount at the limit (3)" 'pod|mariadb-0|Running|False|/3/Error;' "restarted 3x"
RG_STALL_SECS=3
reset
echo 'pod|mariadb-0|Running|False|/2/Error;' > "$FAKE_DIR/pods.0"
wait_mariadb 60
assert "restartCount below the limit (2) is not stuck, it falls through to the stall watchdog (a single restart during init is normal)" \
  "$([ "$RC" = 1 ] && echo 1 || echo 0)"

# ---- backstop: progress forever still ends at the absolute cap ----
reset
echo "$RUNNING" > "$FAKE_DIR/pods.0"
for i in $(seq 1 100); do echo "line $i" > "$FAKE_DIR/logs.$i"; done
wait_mariadb 2
assert "a wait that keeps progressing but never gets Ready ends at the backstop (rc 3), distinct from a stall" \
  "$([ "$RC" = 3 ] && [[ "$RG_WAIT_REASON" == *"still progressing"* ]] && echo 1 || echo 0)"

assert "backstop (rc 3) records workload_fail: a workload not Ready by the cap is not a healthy install, measuring bursts on it can PASS misleadingly" \
  "$([ "$(rg_wait_outcome_key 3)" = workload_fail ] && echo 1 || echo 0)"
assert "stall (1) and stuck (2) record workload_fail" \
  "$([ "$(rg_wait_outcome_key 1)$(rg_wait_outcome_key 2)" = workload_failworkload_fail ] && echo 1 || echo 0)"

# ---- kubectl failures: harness vs u7s ----
kubectl_fails() { # rc message
  reset
  echo "$1" > "$FAKE_DIR/fail_rc"; echo "$2" > "$FAKE_DIR/fail_msg"
  wait_mariadb 60
}
kubectl_fails 1 'error: stat /nonexistent/kubeconfig: no such file or directory'
assert "a broken kubeconfig ends at once as harness error (rc 4), not a 90 s stall FAIL: a dead kubectl must not fail a release" \
  "$([ "$RC" = 4 ] && [[ "$RG_WAIT_REASON" == "mariadb harness error: rc=1: error: stat"* ]] && echo 1 || echo 0)"
assert "a harness error maps to the harness_error results key (INVALID)" \
  "$([ "$(rg_wait_outcome_key "$RC")" = harness_error ] && echo 1 || echo 0)"
kubectl_fails 1 'The connection to the server 127.0.0.1:6443 was refused'
assert "an unreachable API is a no-progress stall (rc 1), u7s's fault: API outage must still FAIL" \
  "$([ "$RC" = 1 ] && echo 1 || echo 0)"
kubectl_fails 1 'Error from server (Forbidden): pods is forbidden'
assert "an API error answer is a no-progress stall (rc 1), u7s's fault" \
  "$([ "$RC" = 1 ] && echo 1 || echo 0)"
reset

# ---- deployment readiness ----
RG_WL_NS=kube-system; RG_WL_SEL=k8s-app=kube-dns; RG_WL_DEPLOY=deployment/coredns
reset
echo "1/0/1/1" > "$FAKE_DIR/deploy.0"
assert "mid-rollout (old pod Ready, new not updated) is not ready: the wait must not pass on the old coredns pod" \
  "$(no_if rg_wl_ready)"
echo "1/1/1/1" > "$FAKE_DIR/deploy.0"
assert "all replicas updated and Ready -> ready" "$(yes_if rg_wl_ready)"
echo "///" > "$FAKE_DIR/deploy.0"
assert "empty deployment status (not created yet) is not ready" "$(no_if rg_wl_ready)"

# ---- kernel-log stuck signals ----
FUT=$(( $(date +%s) + 1000 ))
klog_case() { # label expect(stuck|ok) line [ts]
  reset
  echo "$RUNNING" > "$FAKE_DIR/pods.0"
  printf '%s kernel: %s\n' "${4:-$FUT}" "$3" > "$FAKE_DIR/klog"
  wait_mariadb 60
  if [ "$2" = stuck ]; then
    assert "$1 -> stuck (rc 2) immediately with the kernel line as evidence: the workload can never recover, so waiting out the stall window wastes the run" \
      "$([ "$RC" = 2 ] &&[[ "$RG_WAIT_REASON" == *"kernel: "*"$3"* ]] && echo 1 || echo 0)"
  else
    assert "$1 -> not stuck (falls to the stall window, rc 1): flagging benign kernel noise would FAIL healthy runs" "$([ "$RC" = 1 ] && echo 1 || echo 0)"
  fi
}
AA='apparmor="DENIED" operation="signal" class="signal" profile="crio-default" comm="mariadbd" requested_mask="send" signal=term peer="crio-default//&unconfined"'
klog_case "AppArmor signal-to-unconfined (mariadb incident)" stuck "$AA"
assert "the incident signature in the kernel evidence names the known incident" "$([[ "$RG_WAIT_REASON" == *"known incident: mariadb-apparmor-signal-hang"* ]] && echo 1 || echo 0)"
klog_case "AppArmor DENIED under crio-default" stuck 'audit: type=1400 apparmor="DENIED" operation="open" profile="crio-default" name="/x"'
klog_case "AppArmor DENIED under u7s-default" stuck 'audit: type=1400 apparmor="DENIED" operation="mknod" profile="u7s-default" name="/x"'
klog_case "seccomp kill" stuck 'audit: type=1326 audit(1.2:3): auid=0 uid=0 comm="x" sig=31 arch=c000003e syscall=1 compat=0 ip=0x1 code=0x80000000'
klog_case "OOM kill (oom-kill:)" stuck 'oom-kill:constraint=CONSTRAINT_MEMCG,nodemask=(null),task=mariadbd,pid=9'
klog_case "OOM kill (Out of memory)" stuck 'Out of memory: Killed process 9 (mariadbd) total-vm:1kB'
klog_case "AppArmor DENIED under an unrelated profile" ok 'audit: type=1400 apparmor="DENIED" operation="open" profile="snap.foo" name="/x"'
klog_case "seccomp log-only action" ok 'audit: type=1326 audit(1.2:3): comm="x" sig=0 code=0x7ffc0000'
klog_case "denial from before the stage began" ok "$AA" 1000

reset
echo "$RUNNING" > "$FAKE_DIR/pods.0"; : > "$FAKE_DIR/klog_fail"
wait_mariadb 60
assert "an unreadable kernel log is a harness error (rc 4, INVALID), not a workload verdict" \
  "$([ "$RC" = 4 ] && [ "$(rg_wait_outcome_key "$RC")" = harness_error ] && [[ "$RG_WAIT_REASON" == *"kernel log unreadable"* ]] && echo 1 || echo 0)"

# ---- install stage ----
unset -f date sleep
RG_POLL_SECS=0.2
# install.sh runs in the background writing a log and, when done, an rc file. RG_INSTALL_STALL_SECS
# (6 s here) stands in for the 120 s production window.
RG_INSTALL_STALL_SECS=6
RG_STUCK_RESTARTS=3
RG_DPKG_LOG="$TMP/dpkg.log"
RG_DPKG_LOCKS="$TMP/lock-frontend"
ILOG="$TMP/install.log"; IRC="$TMP/install.rc"
wait_install() { # backstop
  RC=0; RG_INSTALL_BACKSTOP_SECS="$1"
  rg_wait_install "$ILOG" "$IRC" "${2:-}" || RC=$?
}
install_reset() { reset; : > "$ILOG"; rm -rf "$IRC" "$IRC.units" "$RG_DPKG_LOG" "$RG_DPKG_LOCKS"; RG_INSTALL_PID=""; echo True > "$FAKE_DIR/node.0"; }
later() { local s="$1"; shift; ( sleep "$s"; "$@" ) & LATER=$!; }
# Background writer: one change of kind $1 every 0.5 s for ${2:-12} ticks (6 s by default, three
# stall windows), then install.sh exits 0.
install_writer() {
  (
    for i in $(seq 1 "${2:-16}"); do
      sleep 0.5
      case "$1" in
        log) echo "Unpacking pkg$i" >> "$ILOG" ;;
        dpkg) echo "status $i" >> "$RG_DPKG_LOG" ;;
        journal) echo "msg $i" >> "$FAKE_DIR/j.crio" ;;
      esac
    done
    echo 0 > "$IRC"
  ) &
  WRITER=$!
}
for sig in log dpkg journal; do
  install_reset
  install_writer "$sig"
  wait_install 60; wait "$WRITER"
  assert "slow install progressing only by $sig outlives the 6 s stall window and passes (a false FAIL would reject a healthy 1 GiB install)" \
    "$([ "$RC" = 0 ] && [ "$RG_WAIT_SECS" -ge 7 ] && echo 1 || echo 0)"
done

install_reset
echo "Setting up cri-o" >> "$ILOG"
s0="$(date +%s)"; wait_install 600; elapsed=$(( $(date +%s) - s0 ))
assert "no install signal changes for the window -> stalled (rc 1) long before the backstop: a hung apt must not burn the full timeout" \
  "$([ "$RC" = 1 ] && [ "$elapsed" -le 300 ] && [[ "$RG_WAIT_REASON" == "install stalled"*"last log line: Setting up cri-o"* ]] && echo 1 || echo 0)"

# install.sh's apt waits up to 300 s, silently, for a foreign dpkg lock (unattended-upgrades on a
# fresh VM): longer than the stall window, but healthy.
install_reset
touch "$RG_DPKG_LOCKS" "$FAKE_DIR/fuser_held"
later 9 sh -c "echo 0 > '$IRC'; rm -f '$FAKE_DIR/fuser_held'"
wait_install 60; wait
assert "a foreign apt/dpkg lock held with no other output for longer than the stall window is not a stall (rc 0): a fresh VM held by unattended-upgrades must not FAIL a healthy install" \
  "$([ "$RC" = 0 ] && [ "$RG_WAIT_SECS" -ge 8 ] && echo 1 || echo 0)"

install_reset
touch "$RG_DPKG_LOCKS" "$FAKE_DIR/fuser_held"
echo "Waiting for lock" >> "$ILOG"
later 1 rm -f "$FAKE_DIR/fuser_held"
wait_install 60; wait
assert "once the lock is released, silence stalls normally (rc 1): the lock exemption must not mask a hang after the holder is gone" \
  "$([ "$RC" = 1 ] && echo 1 || echo 0)"

install_reset
touch "$RG_DPKG_LOCKS" "$FAKE_DIR/fuser_held"
wait_install 3
assert "a lock held to the backstop ends rc 3 naming the holder: the exemption is bounded and the operator sees who blocks" \
  "$([ "$RC" = 3 ] && [[ "$RG_WAIT_REASON" == *"lock-frontend held by:"*"unattended-upgr"* ]] && echo 1 || echo 0)"

install_reset
touch "$RG_DPKG_LOCKS" "$FAKE_DIR/fuser_held"
sleep 30 & own=$!
echo "$own" > "$FAKE_DIR/fuser_pid"
wait_install 60 "$own"; { kill "$own"; wait "$own"; } 2>/dev/null || true
assert "a lock held by install.sh's own apt-get is not progress: a hung apt of our own tree must stall (rc 1), not wait for the backstop" \
  "$([ "$RC" = 1 ] && echo 1 || echo 0)"
install_reset
RG_INSTALL_STALL_SECS=600
# The writer must outlive the wait on a starved runner (one probe took ~5 s in CI): a writer that
# finishes and writes rc 0 mid-wait turns the backstop into a pass.
install_writer log 1000; wait_install 1; { kill "$WRITER"; wait "$WRITER"; } 2>/dev/null || true
RG_INSTALL_STALL_SECS=6
assert "an install that keeps progressing but is not done at the backstop ends rc 3 (workload_fail), distinct from a stall" \
  "$([ "$RC" = 3 ] && [[ "$RG_WAIT_REASON" == *"still progressing"* ]] && echo 1 || echo 0)"

install_reset
printf 'step 1\nE: Unable to locate package cri-o\n' > "$ILOG"; echo 100 > "$IRC"
RG_INSTALL_STALL_SECS=60; wait_install 60; RG_INSTALL_STALL_SECS=6
assert "install.sh exiting non-zero is stuck at once (rc 2, no stall wait) with its last lines: nothing will recover it" \
  "$([ "$RC" = 2 ] && [ "$RG_WAIT_SECS" -lt 300 ] && [[ "$RG_WAIT_REASON" == *"stuck: install.sh exited 100"*"Unable to locate package cri-o"* ]] && echo 1 || echo 0)"

install_reset
# Atomic replace: a poll that reads a half-written file sees no NRestarts and would reset the bad streak.
unit_state() { local t="$FAKE_DIR/tmp.$1.$RANDOM$RANDOM"; printf 'ActiveState=%s\nSubState=%s\nNRestarts=%s\n' "$2" "$3" "$4" > "$t"; mv "$t" "$FAKE_DIR/unit.$1"; }
# Runs the rest after the watchdog has polled the unit once in its healthy state, so a slow runner
# cannot show the bad state on the first poll (a unit never seen started is ignored).
units_seen() { local end=$((SECONDS + 120)); until [ -f "$IRC.units/$1" ]; do [ "$SECONDS" -lt "$end" ] || return 1; sleep 0.02; done; }
# Bounded by wall clock (120 s): a probe that never records the unit fails the case (install stalls, rc 1) instead of hanging CI.
after_polled() { local u="$1"; shift; ( units_seen "$u" && "$@" ) & LATER=$!; }
unit_state kubelet active running 0
after_polled kubelet unit_state kubelet activating auto-restart 3
# Three bad polls cost 3 x poll time, which a loaded CI runner stretches; rc 2 already rules out stall and backstop, so the bound only guards against a hang.
RG_INSTALL_STALL_SECS=60; s0="$(date +%s)"; wait_install 60; elapsed=$(( $(date +%s) - s0 )); RG_INSTALL_STALL_SECS=6
wait
assert "a unit that stays in auto-restart across consecutive polls is stuck (rc 2): waiting out the stall window cannot fix a crash loop" \
  "$([ "$RC" = 2 ] && [ "$elapsed" -le 300 ] && [[ "$RG_WAIT_REASON" == *"unit kubelet failing or restarting for 3 consecutive polls"* ]] && echo 1 || echo 0)"

install_reset
unit_state u7s-apiserver active running 0
after_polled u7s-apiserver unit_state u7s-apiserver failed failed 0
RG_INSTALL_STALL_SECS=60; wait_install 60; RG_INSTALL_STALL_SECS=6; wait
assert "a started unit that stays failed is stuck (rc 2)" "$([ "$RC" = 2 ] && [[ "$RG_WAIT_REASON" == *"unit u7s-apiserver failing"* ]] && echo 1 || echo 0)"

# Restart=always RestartSec=2: NRestarts is cumulative and a healthy bring-up can bounce a unit.
install_reset
unit_state kubelet active running 0
after_polled kubelet unit_state kubelet active running 3
# A 6 s stall window against the 0.5 s writer tolerates a 2 s scheduling gap on a loaded runner.
RG_INSTALL_STALL_SECS=6
install_writer log; wait_install 60; wait
RG_INSTALL_STALL_SECS=6
assert "three quick restarts that settle are not a crash loop: only persistence across polls is stuck, else a transient restart FAILs a healthy release" \
  "$([ "$RC" = 0 ] && echo 1 || echo 0)"

install_reset
unit_state u7s-apiserver active running 0
after_polled u7s-apiserver unit_state u7s-apiserver failed failed 0
install_writer log 200
RG_INSTALL_STALL_SECS=60; s0="$(date +%s)"; wait_install 40; elapsed=$(( $(date +%s) - s0 )); RG_INSTALL_STALL_SECS=6
{ kill "$WRITER"; wait; } 2>/dev/null || true
echo "  stuck-while-progressing: rc=$RC elapsed=${elapsed}s reason=$RG_WAIT_REASON"
assert "a unit that stays failed is stuck (rc 2) even while install.sh keeps logging: progress must not mask a dead service, the writer outlives the 40 s backstop" \
  "$([ "$RC" = 2 ] && [ "$elapsed" -le 300 ] && [[ "$RG_WAIT_REASON" == *"unit u7s-apiserver failing"* ]] && echo 1 || echo 0)"

install_reset
unit_state kubelet active running 0
( units_seen kubelet && for i in $(seq 1 600); do sleep 0.1; unit_state kubelet active running "$i"; done ) &
LOOPER=$!
# No install.sh progress at all: the crash loop alone must end the wait (rc 2) however slowly the runner polls; a finishing install would race it.
RG_INSTALL_STALL_SECS=60; s0="$(date +%s)"; wait_install 60; elapsed=$(( $(date +%s) - s0 )); RG_INSTALL_STALL_SECS=6
{ kill "$LOOPER"; wait; } 2>/dev/null || true
assert "NRestarts that keeps rising across polls is a crash loop (rc 2) even when each sample catches the unit active" \
  "$([ "$RC" = 2 ] && [ "$elapsed" -le 300 ] && [[ "$RG_WAIT_REASON" == *"unit kubelet failing or restarting"* ]] && echo 1 || echo 0)"

install_reset
unit_state crio failed failed 0
install_writer log; wait_install 60; wait "$WRITER"
assert "a unit already failed before install.sh started it is ignored while install.sh is running (stale state from an earlier attempt)" \
  "$([ "$RC" = 0 ] && echo 1 || echo 0)"

install_reset
echo "Unpacking" >> "$ILOG"
sleep 0 & dead=$!; wait "$dead"
RG_INSTALL_STALL_SECS=60; wait_install 60 "$dead"; RG_INSTALL_STALL_SECS=6
assert "install.sh killed with no exit status written is stuck at once (rc 2), not a stall wait that hides the cause" \
  "$([ "$RC" = 2 ] && [ "$RG_WAIT_SECS" -lt 300 ] && [[ "$RG_WAIT_REASON" == *"died without an exit status"* ]] && echo 1 || echo 0)"

# After install.sh exits 0 the node registers and pods start: slow but moving must pass.
install_reset
echo 0 > "$IRC"; echo False > "$FAKE_DIR/node.0"; echo "n=0" > "$FAKE_DIR/nodecond.0"
( for i in $(seq 1 16); do sleep 0.5; echo "n=$i" > "$FAKE_DIR/nodecond.0"; done; echo True > "$FAKE_DIR/node.0" ) &
wait_install 60; wait
assert "post-install node condition changes count as progress, so a slow kubelet registration past the stall window still passes" \
  "$([ "$RC" = 0 ] && [ "$RG_WAIT_SECS" -ge 7 ] && echo 1 || echo 0)"

install_reset
echo 0 > "$IRC"; echo False > "$FAKE_DIR/node.0"; echo "n=0" > "$FAKE_DIR/nodecond.0"
wait_install 60
assert "node never Ready and nothing moving after install.sh exits 0 stalls (rc 1)" "$([ "$RC" = 1 ] && echo 1 || echo 0)"

install_reset
: > "$FAKE_DIR/systemctl_fail"
wait_install 60
assert "a failing systemctl is a harness error (rc 4, INVALID), not a u7s FAIL" \
  "$([ "$RC" = 4 ] && [ "$(rg_wait_outcome_key "$RC")" = harness_error ] && [[ "$RG_WAIT_REASON" == *"systemctl show"* ]] && echo 1 || echo 0)"

install_reset
: > "$FAKE_DIR/journal_fail"
wait_install 60
assert "a failing journalctl is a harness error (rc 4)" "$([ "$RC" = 4 ] && [[ "$RG_WAIT_REASON" == *"journalctl -u"* ]] && echo 1 || echo 0)"

install_reset
mkdir -p "$TMP/min"
for t in date sleep cat tail wc tr cksum head; do ln -sf "$(command -v "$t")" "$TMP/min/$t"; done
SAVE_PATH="$PATH"; PATH="$TMP/min"
wait_install 60
PATH="$SAVE_PATH"
assert "a missing systemctl is a harness error (rc 4, INVALID): a host without systemd says nothing about u7s" \
  "$([ "$RC" = 4 ] && [[ "$RG_WAIT_REASON" == *"systemctl not found"* ]] && echo 1 || echo 0)"
reset

assert "vm-gate.sh's EXIT trap kills the backgrounded install.sh tree: an aborted gate must not leave an install running on the VM" \
  "$(sed -n '/^stop_bg() {/,/^}/p' "$HERE/vm-gate.sh" | grep -q 'rg_kill_tree "\$INSTALL_PID"' && echo 1 || echo 0)"

# ---- short-circuit decision, status line, verdict ----
assert "0 passed of 1 valid: 3/3 is unreachable, the gate stops" "$(no_if rg_pass_reachable 0 1)"
assert "2 passed of 2 valid: still reachable, the gate continues" "$(yes_if rg_pass_reachable 2 2)"
assert "0 passed of 0 valid (only INVALID attempts so far): still reachable, so an INVALID run never short-circuits the next attempt" "$(yes_if rg_pass_reachable 0 0)"
ALL_RUNS=0 RUNS=3 BURST_CAP_SECS=300 WEDGE_SECS=60 WEDGE_STALL_SECS=120 OUT=/o BACKEND=lima TARBALL_DIR=/t MEMORY="" ZRAM_MIB=0 PROBE_KILL_SECS=180 CAPTURE=0 KEEP=0 COREDNS_REQ=0
rg_confirm_sub_args 20
assert "--all-runs is not forwarded unless asked" "$([[ " ${SUB_ARGS[*]} " != *" --all-runs "* ]] && echo 1 || echo 0)"
ALL_RUNS=1; rg_confirm_sub_args 20
assert "--confirm sub-runs inherit --all-runs, else a diagnostic --confirm --all-runs still short-circuits inside each size" \
  "$([[ " ${SUB_ARGS[*]} " == *" --all-runs "* ]] && echo 1 || echo 0)"
assert "burst-gate.sh stops on the first valid FAIL via rg_pass_reachable and honours --all-runs" \
  "$(grep -q 'rg_pass_reachable "\$passed" "\$valid"' "$HERE/burst-gate.sh" && grep -q -- '--all-runs) ALL_RUNS=1' "$HERE/burst-gate.sh" && echo 1 || echo 0)"

line="$(rg_status_line "$TMP/status.log" "$(( $(date +%s) - 700 ))" mariadb Ready after 5s)"
assert "status line carries T+Ns since run start and goes to the tail-able file too" \
  "$([[ "$line" =~ ^T\+70[0-2]s\ mariadb\ Ready\ after\ 5s$ ]] && [ "$(cat "$TMP/status.log")" = "$line" ] && echo 1 || echo 0)"

printf 'install_ok=1\nworkload_fail=mariadb stalled: no progress for 90s\nphase_secs_install=61\nphase_secs_coredns=12\n' > "$TMP/r.env"
V="$(BURST_CAP_SECS=300 rg_verdict "$TMP/r.env")" || true
assert "a workload stall is a FAIL row with its reason in the verdict" \
  "$([[ "$V" == *"FAIL workload"*"mariadb stalled: no progress for 90s"* && "$V" == *"RESULT: FAIL"* ]] && echo 1 || echo 0)"
assert "the verdict records per-phase durations so stall windows can be calibrated" \
  "$([[ "$V" == *"phase durations: install=61s coredns=12s"* ]] && echo 1 || echo 0)"

echo "---- $PASS passed, $FAIL failed ----"
[ "$FAIL" = 0 ]
