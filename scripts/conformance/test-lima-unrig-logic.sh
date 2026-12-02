#!/usr/bin/env bash
# install.sh-path verifications on a rig VM must never see the rig's kubelet
# drop-in (its bare ExecStart= overrides install.sh's kubelet.service) or
# kube-proxy.service. Covers: lima-unrig.sh removes both; --check fails loudly
# when the drop-in is present; lima-install-test.sh unrigs and checks BEFORE
# running install.sh and never runs install.sh if the check fails.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/../lib/drain-grep.sh"

DIR="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin"
# Fake limactl: logs args; the drop-in probe prints a verdict per $TMP/dropin and exits with $TMP/probe-rc (default 0);
# $TMP/lima-fails makes every call error; $TMP/no-verdict makes the probe print nothing.
cat > "$TMP/bin/limactl" <<EOF
#!/bin/sh
echo "\$*" >> "$TMP/calls"
[ ! -e "$TMP/lima-fails" ] || { echo "limactl: instance is not running" >&2; exit 1; }
case "\$*" in
  *"test -e"*)
    if [ ! -e "$TMP/no-verdict" ]; then
      if [ -e "$TMP/dropin" ]; then echo U7S_DROPIN_PRESENT; else echo U7S_DROPIN_ABSENT; fi
    fi
    [ ! -e "$TMP/probe-rc" ] || exit "\$(cat "$TMP/probe-rc")" ;;
esac
EOF
chmod +x "$TMP/bin/limactl"

PASS=0
FAIL=0
assert() {
  if [ "$2" = 1 ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi
}
CALLS=""
has() { printf '%s' "$CALLS" | drain_grep -qF -- "$1" && echo 1 || echo 0; }
line_of() { printf '%s\n' "$CALLS" | grep -nF -- "$1" | sed -n 1p | cut -d: -f1; }
run() { : > "$TMP/calls"; rc=0; PATH="$TMP/bin:$PATH" "$@" >/dev/null 2>"$TMP/err" || rc=$?; CALLS="$(cat "$TMP/calls")"; }

run "$DIR/lima-unrig.sh" --vm vm-x
assert "targets the named VM" "$(has 'shell vm-x sudo')"
assert "removes kubelet drop-in (else its ExecStart= hijacks install.sh's kubelet.service)" \
  "$(has '/etc/systemd/system/kubelet.service.d/u7s.conf')"
assert "removes kube-proxy.service (else it keeps programming iptables beside install.sh's stack)" \
  "$(has '/etc/systemd/system/kube-proxy.service')"
assert "stops and disables the rig's kubelet and kube-proxy" \
  "$([ "$(has 'disable --now kube-proxy.service')" = 1 ] && [ "$(has 'disable --now kubelet.service')" = 1 ] && echo 1 || echo 0)"
assert "reloads systemd so removal takes effect" "$(has 'daemon-reload')"
kcm_pat="$(printf '%s\n' "$CALLS" | sed -n 's/.*"\(\[k\]ube-controller-manager[^"]*\)".*/\1/p' | sed -n 1p)"
matches() { [[ "$1" =~ $kcm_pat ]] && echo 1 || echo 0; }
assert "kills the rig KCM (else it keeps :10257 and install.sh's u7s-kcm cannot bind)" \
  "$(matches '/bin/bash /tmp/x /home/u/.cache/u7s/kcm/kube-controller-manager-1.37.3-linux-arm64 --kubeconfig=/w/kcm-kubeconfig')"
installed_exec="$(sed -n '/^write_private \/etc\/systemd\/system\/u7s-kcm\.service <</,/^EOF$/p' "$DIR/../install.sh" | sed -n 's/^ExecStart=//p' | sed 's|\$BIN_DIR|/opt/u7s/bin|g; s|\$STATE_DIR|/var/lib/u7s|g')"
assert "extracted the installed u7s-kcm ExecStart from install.sh (else the no-kill check below is vacuous)" \
  "$([[ "$installed_exec" == */kube-controller-manager\ --kubeconfig=* ]] && echo 1 || echo 0)"
assert "does not kill an installed u7s-kcm (unrig on an --install stack must leave the control plane running)" \
  "$([ -n "$kcm_pat" ] && [ -n "$installed_exec" ] && [ "$(matches "$installed_exec")" = 0 ] && echo 1 || echo 0)"
assert "kills the KCM supervisor (else it respawns the KCM that was just killed)" \
  "$(has 'pkill -f "[k]cm-supervisor.sh"')"
assert "stops the signing-key sync loop and removes its mirror dir" \
  "$([ "$(has '[u]7s-kcm-signing-sync')" = 1 ] && [ "$(has 'rm -rf /var/tmp/u7s-kcm-signing')" = 1 ] && echo 1 || echo 0)"
assert "deletes the rig's cni0 bridge (else install.sh's flannel inherits a stale pod CIDR)" \
  "$(has 'ip link delete cni0')"
assert "deletes flannel.1 and the rig flannel CNI conflist and run state" \
  "$([ "$(has 'ip link delete flannel.1')" = 1 ] && [ "$(has '/etc/cni/net.d/10-flannel.conflist')" = 1 ] && [ "$(has 'rm -rf /run/flannel')" = 1 ] && echo 1 || echo 0)"

run "$DIR/lima-unrig.sh"
assert "missing --vm is rejected (exit 2) rather than guessing a VM" "$([ "$rc" = 2 ] && echo 1 || echo 0)"

touch "$TMP/dropin"
run "$DIR/lima-unrig.sh" --vm vm-x --check
assert "--check fails when the rig drop-in is present (reboot-reverts-unrig trap)" "$([ "$rc" = 1 ] && echo 1 || echo 0)"
assert "--check message names the drop-in and the fix" \
  "$(grep -q 'u7s.conf' "$TMP/err" && grep -q 'lima-install-test.sh' "$TMP/err" && echo 1 || echo 0)"
assert "--check removes nothing" "$([ "$(has 'daemon-reload')" = 0 ] && echo 1 || echo 0)"
rm "$TMP/dropin"
run "$DIR/lima-unrig.sh" --vm vm-x --check
assert "--check passes on a clean VM" "$([ "$rc" = 0 ] && echo 1 || echo 0)"

touch "$TMP/lima-fails"
run "$DIR/lima-unrig.sh" --vm vm-x --check
assert "--check fails closed with a distinct exit 3 when limactl errors (stopped VM must not read as a clean VM)" \
  "$([ "$rc" = 3 ] && echo 1 || echo 0)"
assert "--check says it could not check, rather than staying silent" \
  "$(grep -q 'could not check' "$TMP/err" && echo 1 || echo 0)"
rm "$TMP/lima-fails"

echo 1 > "$TMP/probe-rc"
run "$DIR/lima-unrig.sh" --vm vm-x --check
assert "--check fails closed (exit 3) when limactl exits nonzero even though a sentinel was printed (rc must not be ignored)" \
  "$([ "$rc" = 3 ] && echo 1 || echo 0)"
rm "$TMP/probe-rc"

touch "$TMP/no-verdict"
run "$DIR/lima-unrig.sh" --vm vm-x --check
assert "--check fails closed (exit 3) when limactl exits 0 without a sentinel (a sentinel is required, silence is not 'clean')" \
  "$([ "$rc" = 3 ] && echo 1 || echo 0)"
assert "--check no-sentinel case says it could not check" \
  "$(grep -q 'could not check' "$TMP/err" && echo 1 || echo 0)"
rm "$TMP/no-verdict"

# Entry point: unrig, then guard, then install.sh with the passed args.
run "$DIR/lima-install-test.sh" --vm vm-x -- --tarball /h/t.tgz
u=$(line_of 'daemon-reload'); c=$(line_of 'test -e'); i=$(line_of 'install.sh --tarball /h/t.tgz')
assert "install entry point unrigs automatically, no manual step" "$([ -n "$u" ] && echo 1 || echo 0)"
assert "order is unrig, guard, install.sh (guard must see the post-unrig state)" \
  "$([ -n "$u" ] && [ -n "$c" ] && [ -n "$i" ] && [ "$u" -lt "$c" ] && [ "$c" -lt "$i" ] && echo 1 || echo 0)"

# Guard firing: unrig cannot remove the drop-in (simulated by it persisting) -> abort before install.sh.
touch "$TMP/dropin"
run "$DIR/lima-install-test.sh" --vm vm-x -- --tarball /h/t.tgz
assert "install entry point aborts when the drop-in survives unrig" "$([ "$rc" = 1 ] && echo 1 || echo 0)"
assert "install.sh not invoked after a failed guard" "$([ "$(has 'install.sh')" = 0 ] && echo 1 || echo 0)"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
