#!/usr/bin/env bash
# A VM cloned from lima-golden boots the golden's frozen copy of lima/kubelet.yaml's provision
# script, so a pin bump never reached clones (the suite then ran a different CRI-O than the
# repo names), and an install-mode VM that rebooted got rig state written over install.sh's.
# Covers: the rig syncs a clone's provision script before first boot, asserts the package pins
# afterwards and fails loud on drift; the provision script writes no kubelet/CNI state.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$DIR/../.." && pwd)"
LIMA_YAML="$REPO/lima/kubelet.yaml"
FETCH="$REPO/scripts/lib/release-fetch.sh"
# shellcheck source=scripts/conformance/_lib.sh
source "$DIR/_lib.sh"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin" "$TMP/home/.lima/vm-x"
PASS=0
FAIL=0
assert() { if [ "$2" = 1 ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi; }

# Fake limactl: `template yq FILE EXPR` prints FILE; `shell VM dpkg-query ... cri-o`,
# `shell VM /usr/bin/kubelet --version` and `shell VM cat <cni marker>` answer from
# $TMP/have.{cri-o,kubelet,cni-plugins}; everything else is logged.
cat > "$TMP/bin/limactl" <<EOF
#!/bin/sh
echo "\$*" >> "$TMP/calls"
case "\$1 \$2" in
  "template yq") cat "\$3" ;;
  "shell vm-x")
    case "\$*" in
      *dpkg-query*) cat "$TMP/have.cri-o" 2>/dev/null ;;
      */usr/bin/kubelet*) v="\$(cat "$TMP/have.kubelet" 2>/dev/null)"; [ -z "\$v" ] || echo "Kubernetes v\$v" ;;
      *u7s-cni-plugins-version*) cat "$TMP/have.cni-plugins" 2>/dev/null ;;
    esac
    exit 0 ;;
esac
EOF
chmod +x "$TMP/bin/limactl"
export PATH="$TMP/bin:$PATH"

crio_pin="$(lima_yaml_pin "$LIMA_YAML" CRIO_VERSION)"
kubelet_pin="$(lima_yaml_pin "$LIMA_YAML" KUBELET_VERSION)"
cni_pin="$(sed -n 's/^CNI_PLUGINS_VERSION="\([^"]*\)"$/\1/p' "$FETCH")"
assert "the cri-o and kubelet pins are read from lima/kubelet.yaml's provision script" \
  "$([ -n "$crio_pin" ] && [ -n "$kubelet_pin" ] && echo 1 || echo 0)"

set_installed() { printf '%s' "$1" > "$TMP/have.cri-o"; printf '%s' "$2" > "$TMP/have.kubelet"; printf '%s' "$3" > "$TMP/have.cni-plugins"; }
check() { assert_vm_package_pins vm-x "$LIMA_YAML" "$FETCH" 2>"$TMP/err" && echo 0 || echo 1; }

set_installed "$crio_pin" "$kubelet_pin" "$cni_pin"
assert "a VM on the pinned cri-o, kubelet and CNI plugins passes" \
  "$([ "$(check)" = 0 ] && echo 1 || echo 0)"

set_installed "1.37.1-3.1" "$kubelet_pin" "$cni_pin"
assert "a clone still on the golden's older cri-o fails loud, naming it (the suite would otherwise silently run another runtime than the repo pins)" \
  "$([ "$(check)" = 1 ] && grep -q "cri-o '1.37.1-3.1' but the rig pins '$crio_pin'" "$TMP/err" && echo 1 || echo 0)"

set_installed "$crio_pin" "9.9.9" "$cni_pin"
assert "a kubelet package that differs from the pin fails loud" \
  "$([ "$(check)" = 1 ] && grep -q "kubelet '9.9.9'" "$TMP/err" && echo 1 || echo 0)"

set_installed "$crio_pin" "$kubelet_pin" "0.0.1"
assert "CNI plugins at another version than install tarballs ship fail loud (rig CNI binaries must be install's)" \
  "$([ "$(check)" = 1 ] && grep -q 'cni-plugins' "$TMP/err" && echo 1 || echo 0)"

rm -f "$TMP/have.cri-o"
assert "a missing package fails loud rather than passing as empty" \
  "$([ "$(check)" = 1 ] && grep -q 'not installed' "$TMP/err" && echo 1 || echo 0)"

# --- provision sync -----------------------------------------------------------------------
printf 'golden-script' > "$TMP/golden.yaml"
printf 'current-script' > "$TMP/current.yaml"
cp "$TMP/golden.yaml" "$TMP/home/.lima/vm-x/lima.yaml"
: > "$TMP/calls"
HOME="$TMP/home" lima_sync_provision vm-x "$TMP/current.yaml" >/dev/null 2>&1 || true
assert "a clone whose provision differs from lima/kubelet.yaml is edited to the current one before it boots" \
  "$(grep -q '^edit vm-x --tty=false --set .provision = ' "$TMP/calls" && echo 1 || echo 0)"
: > "$TMP/calls"
cp "$TMP/current.yaml" "$TMP/home/.lima/vm-x/lima.yaml"
HOME="$TMP/home" lima_sync_provision vm-x "$TMP/current.yaml" >/dev/null 2>&1
assert "an up-to-date VM is not edited (no needless instance rewrite)" \
  "$(grep -q '^edit' "$TMP/calls" && echo 0 || echo 1)"

# --- structure ----------------------------------------------------------------------------
LIMA_START="$DIR/lima-start.sh"
BRINGUP="$DIR/install-bringup.sh"
for f in "$LIMA_START" "$BRINGUP"; do
  assert "$(basename "$f") syncs the clone's provision script before starting it" \
    "$([ "$(grep -c 'lima_sync_provision' "$f")" -ge 2 ] && echo 1 || echo 0)"
  assert "$(basename "$f") asserts the package pins once the VM is up" \
    "$(grep -qF 'assert_vm_package_pins' "$f" && echo 1 || echo 0)"
  assert "$(basename "$f") clones without --start so the sync lands before the first boot" \
    "$(grep -q -e '--start' "$f" && echo 0 || echo 1)"
done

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
