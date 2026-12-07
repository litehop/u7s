#!/usr/bin/env bash
# The VM userspace additions (nfs-common, log rotation, journald retention) must reach both
# the host rig and --install mode through one shared step, and be recorded in run-meta.
# Without nfs-common an install-mode run fails every nfs-backed storage spec on a node a
# real user would never have configured that way, and the two topologies stop being
# comparable.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/conformance/_lib.sh
source "$DIR/_lib.sh"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
PASS=0
FAIL=0
ok() { echo "PASS: $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL: $1"; FAIL=$((FAIL + 1)); }
# shellcheck source=scripts/lib/drain-grep.sh
source "$DIR/../lib/drain-grep.sh"
code_of() { grep -vE '^[[:space:]]*#' "$1"; }

for f in lima-start.sh install-bringup.sh; do
  code_of "$DIR/$f" | drain_grep -qxF 'rig_apply_vm_rig_setup "$VM_NAME"' \
    && ok "$f applies the shared VM rig setup -- else that topology lacks journal retention" \
    || bad "$f does not call rig_apply_vm_rig_setup: its VM drifts from the other topology"
done

for f in lima-start.sh install-bringup.sh lima-golden-bake.sh; do
  if code_of "$DIR/$f" | drain_grep -q 'nfs-common'; then
    bad "$f installs nfs-common itself instead of leaving it to the golden bake"
  else
    ok "$f leaves nfs-common to the golden bake"
  fi
done

mkdir -p "$TMP/bin"
cat > "$TMP/bin/limactl" <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "$LIMA_LOG"
cat >/dev/null 2>&1 || true
EOF
chmod +x "$TMP/bin/limactl"
: > "$TMP/log"
LIMA_LOG="$TMP/log" PATH="$TMP/bin:$PATH" rig_apply_vm_rig_setup stubvm </dev/null >/dev/null 2>&1 && rc=0 || rc=$?
[ "$rc" = 0 ] && ok "shared step succeeds against a stubbed VM" || bad "shared step failed (rc=$rc)"
grep -qE 'apt' "$TMP/log" \
  && bad "the shared step runs a package manager on a clone (packages belong to the golden bake)" \
  || ok "the shared step installs no packages on a clone"
grep -qE 'apt-get install -y .*nfs-common' "$DIR/../../lima/kubelet.yaml" \
  && ok "the golden bake installs nfs-common -- nfs storage specs need /sbin/mount.nfs" \
  || bad "lima/kubelet.yaml does not install nfs-common: every nfs storage spec fails on a clone"
grep -q 'journalctl --vacuum-size' "$TMP/log" && grep -q 'systemctl restart logrotate.timer' "$TMP/log" \
  && ok "journald retention and logrotate timer are applied" \
  || bad "journald/logrotate setup missing from the shared step"
for t in vm-nfs-common vm-journald-limits vm-logrotate-interval; do grep -qF "$t" <<<"$RIG_ONLY_SETUP" && ok "$t is in the common RIG_ONLY_SETUP so both topologies record it" || bad "RIG_ONLY_SETUP does not record $t"; done

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" -eq 0 ]
