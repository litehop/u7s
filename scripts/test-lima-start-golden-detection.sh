#!/usr/bin/env bash
# Unit test for scripts/conformance/lima-start.sh's VM sourcing: lima-golden is the single
# source of VM state, so a slot VM must be cloned from a baked (Stopped) golden whose pin
# stamp matches lima/kubelet.yaml, must boot with an empty provision (no package manager
# runs on a clone), and a stale golden or stale kept VM must be refused BEFORE anything boots.
# With no usable golden there is no fresh-provision fallback: a VM provisioned from scratch
# would drift from every other slot.
#
# Exercises the REAL lima-start.sh as a subprocess against stubbed `limactl`/`kubectl` on PATH
# (no real VM/lima install, no live apiserver needed). The script legitimately aborts shortly
# after the sourcing decision (this fake workdir has no ca.crt, so the konnectivity-agent cert
# step's real `openssl` call fails) -- the decision and the resulting limactl invocations both
# happen well before that point, which is all this test asserts on.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$REPO/scripts/conformance/lima-start.sh"
# shellcheck source=scripts/conformance/_lib.sh
source "$REPO/scripts/conformance/_lib.sh"

PASS=0
FAIL=0

assert() {
  local label="$1" ok="$2"
  if [ "$ok" = "1" ]; then
    echo "PASS: $label"
    PASS=$(( PASS + 1 ))
  else
    echo "FAIL: $label"
    FAIL=$(( FAIL + 1 ))
  fi
}

# `limactl` records every invocation to $LIMACTL_LOG. $GOLDEN_STATUS is what `list` reports
# for lima-golden; `template yq` answers every instance's recorded pin stamp with $RECORDED_STAMP.
# Every other subcommand exits 0 so the script proceeds past the decision.
setup_stub_bin() {
  local bindir="$1"
  mkdir -p "$bindir"
  cat > "$bindir/limactl" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$LIMACTL_LOG"
case "$1" in
  list)
    [ "${GOLDEN_STATUS:-Stopped}" = none ] || echo "lima-golden ${GOLDEN_STATUS:-Stopped}"
    ;;
  clone)
    mkdir -p "$HOME/.lima/$3"
    ;;
  template)
    echo "${RECORDED_STAMP:-}"
    ;;
esac
exit 0
STUB
  cat > "$bindir/kubectl" <<'STUB'
#!/usr/bin/env bash
exit 0
STUB
  chmod +x "$bindir/limactl" "$bindir/kubectl"
}

WORKDIR=$(mktemp -d)
trap 'rm -rf "$WORKDIR"' EXIT

STUBBIN="$WORKDIR/bin"
setup_stub_bin "$STUBBIN"
export PATH="$STUBBIN:$PATH"
export LIMACTL_LOG="$WORKDIR/limactl.log"
CURRENT_STAMP="$(lima_pin_stamp "$REPO/lima/kubelet.yaml")"

run_lima_start() {
  # --workdir also becomes the kubeconfig dir (find_kubeconfig requires the file to already
  # exist); a fake, unused, high port pair avoids colliding with anything a real run might
  # have bound on this machine.
  local rundir="$1"
  mkdir -p "$rundir"
  : > "$rundir/kubeconfig"
  set +e
  bash "$SCRIPT" --vm test-clone-vm --workdir "$rundir" \
    --port 19999 --kubelet-port 19998 >"$rundir/out" 2>&1
  set -e
}

started() { grep -q '^start ' "$LIMACTL_LOG" && echo 1 || echo 0; }
cloned() { grep -q '^clone ' "$LIMACTL_LOG" && echo 1 || echo 0; }

# 1. No golden at all -> refuse; never provision from scratch.
: > "$LIMACTL_LOG"
export HOME="$WORKDIR/home-absent"
mkdir -p "$HOME"
export GOLDEN_STATUS=none RECORDED_STAMP="$CURRENT_STAMP"
run_lima_start "$WORKDIR/run-absent"
assert "no golden: lima-start.sh boots nothing (a VM provisioned from scratch would drift from the other slots)" \
  "$([ "$(started)" = 0 ] && [ "$(cloned)" = 0 ] && echo 1 || echo 0)"
assert "no golden: the error names the bake script" \
  "$(grep -q 'lima-golden-bake.sh' "$WORKDIR/run-absent/out" && echo 1 || echo 0)"

# 2. Golden Stopped with the current stamp -> clone with an empty provision, then start it.
: > "$LIMACTL_LOG"
export HOME="$WORKDIR/home-stopped"
mkdir -p "$HOME/.lima/lima-golden"
export GOLDEN_STATUS="Stopped" RECORDED_STAMP="$CURRENT_STAMP"
run_lima_start "$WORKDIR/run-stopped"
assert "current golden: lima-start.sh clones it" \
  "$(grep -q '^clone lima-golden test-clone-vm' "$LIMACTL_LOG" && echo 1 || echo 0)"
assert "current golden: the clone's provision is emptied, so booting it runs no package manager" \
  "$(grep '^clone lima-golden test-clone-vm' "$LIMACTL_LOG" | grep -qF '.provision = []' && echo 1 || echo 0)"
clone_ln=$(grep -n '^clone lima-golden test-clone-vm' "$LIMACTL_LOG" | head -1 | cut -d: -f1 || true)
start_ln=$(grep -n '^start --tty=false test-clone-vm$' "$LIMACTL_LOG" | head -1 | cut -d: -f1 || true)
assert "current golden: the clone is started after it is cloned" \
  "$([ -n "$clone_ln" ] && [ -n "$start_ln" ] && [ "$clone_ln" -lt "$start_ln" ] && echo 1 || echo 0)"
assert "current golden: no limactl edit (the clone's provision is not synced from lima/kubelet.yaml)" \
  "$(grep -q '^edit ' "$LIMACTL_LOG" && echo 0 || echo 1)"
assert "clone path: nothing in the limactl log runs apt/dpkg in the VM" \
  "$(grep -qE 'apt|dpkg' "$LIMACTL_LOG" && echo 0 || echo 1)"

# 3. Golden Stopped but its stamp differs from lima/kubelet.yaml's pins -> refuse before any
#    clone or boot, with the exact rebake command.
: > "$LIMACTL_LOG"
export HOME="$WORKDIR/home-stale"
mkdir -p "$HOME/.lima/lima-golden"
export GOLDEN_STATUS="Stopped" RECORDED_STAMP="0000stale0000"
run_lima_start "$WORKDIR/run-stale"
assert "stale golden: neither cloned nor started (a stale clone would run old pins, e.g. sonobuoy 0.57.3 against a 0.57.5 pin)" \
  "$([ "$(started)" = 0 ] && [ "$(cloned)" = 0 ] && echo 1 || echo 0)"
assert "stale golden: the error says it is stale and names the rebake command" \
  "$(grep -q 'lima-golden is stale' "$WORKDIR/run-stale/out" && grep -qF 'lima-golden-bake.sh --force' "$WORKDIR/run-stale/out" && echo 1 || echo 0)"

# 4. Golden Broken (interrupted bake) -> refuse; never clone a broken template.
: > "$LIMACTL_LOG"
export HOME="$WORKDIR/home-broken"
mkdir -p "$HOME/.lima/lima-golden"
export GOLDEN_STATUS="Broken" RECORDED_STAMP="$CURRENT_STAMP"
run_lima_start "$WORKDIR/run-broken"
assert "broken golden: neither cloned nor started" \
  "$([ "$(started)" = 0 ] && [ "$(cloned)" = 0 ] && echo 1 || echo 0)"

# 5. A kept slot VM whose stamp is stale is refused before it boots.
: > "$LIMACTL_LOG"
export HOME="$WORKDIR/home-kept-stale"
mkdir -p "$HOME/.lima/test-clone-vm"
printf "portForwards:\n  - guestPort: 10250\n    hostPort: 19998\n" > "$HOME/.lima/test-clone-vm/lima.yaml"
export GOLDEN_STATUS="Stopped" RECORDED_STAMP="0000stale0000"
run_lima_start "$WORKDIR/run-kept-stale"
assert "stale kept VM: not started (it would run outdated pins)" \
  "$([ "$(started)" = 0 ] && echo 1 || echo 0)"
assert "stale kept VM: the error names the VM and the rebake command" \
  "$(grep -q 'test-clone-vm is stale' "$WORKDIR/run-kept-stale/out" && grep -qF 'lima-golden-bake.sh --force' "$WORKDIR/run-kept-stale/out" && echo 1 || echo 0)"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
if [ "$FAIL" -gt 0 ]; then
  exit 1
fi
