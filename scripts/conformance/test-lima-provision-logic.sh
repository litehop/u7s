#!/usr/bin/env bash
# lima-golden is the single source of VM state. A pin bump used to reach clones only through a
# post-boot repair path (syncing the provision script, then asserting versions after booting),
# so a stale golden ran old pins -- sonobuoy 0.57.3 against a 0.57.5 pin -- or paid an upgrade
# at every clone. Covers: the pin stamp tracks exactly the pins, a stale stamp is refused before
# boot, clones and kept VMs install nothing, and the provision script writes no kubelet/CNI state.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$DIR/../.." && pwd)"
LIMA_YAML="$REPO/lima/kubelet.yaml"
# shellcheck source=scripts/conformance/_lib.sh
source "$DIR/_lib.sh"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin" "$TMP/home/.lima/vm-x"
PASS=0
FAIL=0
assert() { if [ "$2" = 1 ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi; }

# --- pin stamp ----------------------------------------------------------------------------
base="$(lima_pin_stamp "$LIMA_YAML")"
assert "the stamp is read from lima/kubelet.yaml's pins" "$([ -n "$base" ] && echo 1 || echo 0)"

stamp_with() { sed "$1" "$LIMA_YAML" > "$TMP/mod.yaml"; lima_pin_stamp "$TMP/mod.yaml"; }
for pin in SONOBUOY_VERSION KUBELET_VERSION CRIO_VERSION CNI_PLUGINS_VERSION CRICTL_VERSION; do
  assert "bumping $pin changes the stamp (a golden baked with the old pin must be refused)" \
    "$([ "$(stamp_with "s/^\\( *$pin=\"\\)/\\19/")" != "$base" ] && echo 1 || echo 0)"
done
assert "changing a pre-pulled image tag changes the stamp" \
  "$([ "$(stamp_with 's#\(registry.k8s.io/e2e-test-images/agnhost:\)2.55#\12.56#')" != "$base" ] && echo 1 || echo 0)"
assert "changing a sha256 pin changes the stamp" \
  "$([ "$(stamp_with 's/^\( *KUBELET_SHA256_ARM64="\)./\10/')" != "$base" ] && echo 1 || echo 0)"
assert "editing a comment does not change the stamp (no 9min rebake for prose)" \
  "$([ "$(stamp_with 's/^\( *\)# CNI config is not touched here/\1# edited: CNI config is not touched here/')" = "$base" ] && echo 1 || echo 0)"
assert "editing a provision command changes the stamp (a golden baked with the old script must be refused)" \
  "$([ "$(stamp_with 's/^\( *\)set -euo pipefail$/\1set -eu/')" != "$base" ] && echo 1 || echo 0)"
assert "trailing whitespace in the provision script does not change the stamp (no 9min rebake for an editor's whitespace)" \
  "$([ "$(stamp_with 's/^\( *set -euo pipefail\)$/\1   /')" = "$base" ] && echo 1 || echo 0)"
assert "an added blank line in the provision script does not change the stamp" \
  "$([ "$(stamp_with 's/^\( *set -euo pipefail\)$/\1\n/')" = "$base" ] && echo 1 || echo 0)"
assert "editing a line outside the provision script (cpus) does not change the stamp" \
  "$([ "$(stamp_with 's/^cpus: 8$/cpus: 4/')" = "$base" ] && echo 1 || echo 0)"

# --- stamp check --------------------------------------------------------------------------
# Fake limactl: `template yq FILE EXPR` answers the recorded stamp from $TMP/recorded.
cat > "$TMP/bin/limactl" <<EOF
#!/bin/sh
case "\$1 \$2" in
  "template yq") cat "$TMP/recorded" 2>/dev/null ;;
esac
EOF
chmod +x "$TMP/bin/limactl"
export PATH="$TMP/bin:$PATH"
check() { HOME="$TMP/home" lima_assert_pin_stamp "$1" "$LIMA_YAML" 2>"$TMP/err" && echo 0 || echo 1; }

printf '%s\n' "$base" > "$TMP/recorded"
assert "a golden whose stamp equals the current pins passes" "$([ "$(check lima-golden)" = 0 ] && echo 1 || echo 0)"

printf 'old\n' > "$TMP/recorded"
assert "a stale golden fails loud with the exact rebake command" \
  "$([ "$(check lima-golden)" = 1 ] && grep -q 'lima-golden is stale' "$TMP/err" && grep -qF 'scripts/conformance/lima-golden-bake.sh --force' "$TMP/err" && echo 1 || echo 0)"
assert "a stale slot VM fails loud, naming the VM and how to recreate it" \
  "$([ "$(check vm-x)" = 1 ] && grep -q 'vm-x is stale' "$TMP/err" && grep -qF -e '--reset --vm vm-x' "$TMP/err" && echo 1 || echo 0)"

: > "$TMP/recorded"
assert "a VM with no stamp (predates stamping) is refused rather than trusted" \
  "$([ "$(check vm-x)" = 1 ] && grep -q "stamp 'none'" "$TMP/err" && echo 1 || echo 0)"

# --- reset ordering -----------------------------------------------------------------------
# A stale golden must stop a full reset before it deletes the slot VM it could not recreate.
cat > "$TMP/bin/limactl" <<EOF
#!/bin/sh
echo "limactl \$*" >> "$TMP/reset-calls"
case "\$1 \$2" in
  "template yq") echo old ;;
  "list --format") echo "vm-x Running" ;;
esac
EOF
: > "$TMP/reset-calls"
mkdir -p "$REPO/temp"
RESET_WD="$(mktemp -d "$REPO/temp/reset-order.XXXXXX")"
trap 'rm -rf "$TMP" "$RESET_WD"' EXIT
reset_rc=0
HOME="$TMP/home" bash "$DIR/reset.sh" --vm vm-x --workdir "$RESET_WD" >"$TMP/reset-out" 2>&1 || reset_rc=$?
assert "a full reset against a stale golden exits non-zero with the rebake command" \
  "$([ "$reset_rc" != 0 ] && grep -qF 'lima-golden-bake.sh --force' "$TMP/reset-out" && echo 1 || echo 0)"
assert "a full reset against a stale golden deletes nothing (the slot VM would be unrecreatable)" \
  "$(grep -q '^limactl delete' "$TMP/reset-calls" && echo 0 || echo 1)"

# --- clone invocation ---------------------------------------------------------------------
# A source grep cannot tell that the flag reaches limactl; record the real clone call.
cat > "$TMP/bin/limactl" <<EOF
#!/bin/sh
echo "limactl \$*" >> "$TMP/calls"
case "\$1 \$2" in
  "template yq") echo "$base" ;;
  "list --format") echo "lima-golden Stopped" ;;
esac
EOF
: > "$TMP/calls"
HOME="$TMP/home" lima_clone_from_golden vm-x lima-net 6447 "$LIMA_YAML" >/dev/null 2>&1 || true
clone_call="$(grep '^limactl clone ' "$TMP/calls" || true)"
assert "the clone invocation passes --set .provision = [] (booting a clone must not run apt)" \
  "$([[ "$clone_call" == *'--set .provision = []'* ]] && echo 1 || echo 0)"
assert "the clone invocation clones lima-golden into the slot VM" \
  "$([[ "$clone_call" == 'limactl clone lima-golden vm-x '* ]] && echo 1 || echo 0)"
assert "the clone is started only after the clone call (it never boots the golden's provision script)" \
  "$([ "$(grep -n '^limactl clone ' "$TMP/calls" | cut -d: -f1)" -lt "$(grep -n '^limactl start ' "$TMP/calls" | cut -d: -f1)" ] && echo 1 || echo 0)"

# --- structure ----------------------------------------------------------------------------
LIMA_START="$DIR/lima-start.sh"
BRINGUP="$DIR/install-bringup.sh"
BAKE="$DIR/lima-golden-bake.sh"
code_of() { grep -vE '^[[:space:]]*#' "$1"; }
# Capture then match: `grep -q` exiting early SIGPIPEs a still-writing producer, which pipefail turns into a false miss.
has_f() { local c; c="$(code_of "$1")"; grep -qF -e "$2" <<<"$c"; }
has_e() { local c; c="$(code_of "$1")"; grep -qE -e "$2" <<<"$c"; }
for f in "$LIMA_START" "$BRINGUP"; do
  assert "$(basename "$f") checks the pin stamp of a kept VM" \
    "$(has_f "$f" 'lima_assert_pin_stamp "' && echo 1 || echo 0)"
  assert "$(basename "$f") creates a new VM only by cloning the golden (no fresh-provision path)" \
    "$(has_f "$f" 'lima_clone_from_golden' && ! has_e "$f" 'limactl start .*(--name|\.yaml)' && echo 1 || echo 0)"
  assert "$(basename "$f") runs no package manager on a clone (the golden is the only place packages install)" \
    "$(has_e "$f" 'apt-get|apt |dpkg|pip install' && echo 0 || echo 1)"
done
assert "_lib.sh runs no package manager (rig_apply_vm_rig_setup is config only)" \
  "$(has_e "$DIR/_lib.sh" 'apt-get|dpkg' && echo 0 || echo 1)"
assert "the bake records the stamp in the golden's lima.yaml" \
  "$(has_f "$BAKE" 'U7S_PIN_STAMP' && has_f "$BAKE" 'lima_pin_stamp' && echo 1 || echo 0)"
assert "the post-boot repair path is gone (lima_sync_provision / assert_vm_package_pins)" \
  "$([ -n "$(grep -lE 'lima_sync_provision|assert_vm_package_pins' "$DIR"/[a-z_]*.sh | grep -v '/test-' || true)" ] && echo 0 || echo 1)"
assert "the provision script uses the stamp param (lima rejects a param no probe or provision uses)" \
  "$(grep -qF 'PARAM_U7S_PIN_STAMP' "$LIMA_YAML" && echo 1 || echo 0)"

# --- provision script writes no rig kubelet/CNI state -------------------------------------
SCRIPT="$(cat "$LIMA_YAML")"
SCRIPT_CODE="$(grep -v '^ *#' <<<"$SCRIPT")"
no() { grep -qF -- "$1" <<<"$SCRIPT_CODE" && echo 0 || echo 1; }
assert "provision (runs every boot) does not rewrite the kubelet config" "$(no '/etc/kubelet-config.yaml')"
assert "provision (runs every boot) does not write the kubelet drop-in over install.sh's kubelet.service" "$(no 'kubelet.service.d/u7s.conf')"
assert "provision (runs every boot) does not re-enable the CRI-O bridge conflist ahead of flannel's" "$(no '10-crio-bridge.conflist')"
assert "provision does not undo install.sh's enabled kubelet.service on reboot" \
  "$(no 'systemctl disable kubelet')"
assert "provision installs no apt kubelet or kubernetes-cni package (pkgs.k8s.io's signing key expires 2026-12-29)" \
  "$(grep -vE '^ *rm ' <<<"$SCRIPT_CODE" | grep -qE 'pkgs\.k8s\.io|kubernetes-apt-keyring|apt-get install.*(kubelet|kubernetes-cni)' && echo 0 || echo 1)"
assert "no comment claims a golden clone re-runs this file's script" \
  "$(grep -qi 'incl. golden clones' "$LIMA_YAML" && echo 0 || echo 1)"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" -eq 0 ]
