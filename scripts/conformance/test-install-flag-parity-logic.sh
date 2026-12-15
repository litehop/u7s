#!/usr/bin/env bash
# The host rig must start the apiserver and KCM with the flags install.sh's units carry, and
# run the scheduler embedded as install.sh does. Without them a conformance PASS describes a
# configuration no user runs: Services with externalIPs are admitted, the cluster config
# ConfigMap is empty, and scheduling runs in a separate process.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
PASS=0
FAIL=0
ok() { echo "PASS: $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL: $1"; FAIL=$((FAIL + 1)); }
assert_has() { case "$2" in *"$3"*) ok "$1" ;; *) bad "$1 — expected '$3' in: $2" ;; esac; }
assert_lacks() { case "$2" in *"$3"*) bad "$1 — unexpected '$3' in: $2" ;; *) ok "$1" ;; esac; }

# shellcheck source=scripts/conformance/_lib.sh
source "$REPO/scripts/conformance/_lib.sh"

# u7s-start.sh: evaluate its install-parity block for both stack types.
block=$(sed -n '/^_POD_CIDR=/,/^INSTALL_PARITY_ARGS=/p' "$REPO/scripts/u7s-start.sh")
[ -n "$block" ] || { echo "FAIL: install-parity block not found in u7s-start.sh"; exit 1; }
parity_args() {
  # shellcheck disable=SC2034 # read by the evaluated block
  ( SERVICE_CIDR="$1" DUAL_STACK="$2" U7S_VM_NAME="${3:-}"; eval "$block"; echo "$INSTALL_PARITY_ARGS" )
}
single=$(parity_args 10.96.0.0/12 0 lima-node-2)
assert_has "apiserver denies Service externalIPs as install does" "$single" "--deny-service-external-ips"
assert_has "apiserver exempts the VM's own node from the CSR SAN rule" "$single" "--local-node-name lima-node-2"
assert_has "apiserver publishes the pod CIDR for joining nodes" "$single" "--cluster-cidr 10.244.0.0/16 "
assert_has "apiserver pins kube-dns to the range's tenth host" "$single" "--kube-dns-cluster-ip 10.96.0.10"
dual=$(parity_args 10.96.0.0/12,fd00:96::/108 1)
assert_has "dual-stack publishes both pod CIDRs" "$dual" "--cluster-cidr 10.244.0.0/16,fd00:244::/56"
assert_has "dual-stack publishes the IPv4 kube-dns VIP first, as install does" "$dual" "--kube-dns-cluster-ip 10.96.0.10"
assert_has "node name defaults to lima-node" "$dual" "--local-node-name lima-node "
custom=$(parity_args 10.200.0.0/16 0)
assert_has "a custom Service CIDR moves the kube-dns VIP with it" "$custom" "--kube-dns-cluster-ip 10.200.0.10"

launches=$(grep -c '^ *\$INSTALL_PARITY_ARGS \\$' "$REPO/scripts/u7s-start.sh")
[ "$launches" -eq 3 ] && ok "all three apiserver launches (foreground, background, post-CA relaunch) pass the flags" \
  || bad "expected 3 apiserver launches passing \$INSTALL_PARITY_ARGS, found $launches; a launch without them runs an undelivered configuration"

grep -q -- '--dual-stack' "$REPO/scripts/conformance/02-start-apiserver.sh" \
  && grep -q '02-start-apiserver.sh.*_DUAL_STACK_ARG' "$REPO/scripts/conformance/run-all.sh" \
  && ok "run-all.sh forwards --dual-stack to the apiserver start" \
  || bad "--dual-stack never reaches u7s-start.sh, so a dual-stack rig publishes a single-stack cluster config"

# run-all.sh: embedded scheduler is the default; an explicit value still wins.
grep -q '^EMBEDDED_SCHEDULER="\${EMBEDDED_SCHEDULER:-true}"$' "$REPO/scripts/conformance/run-all.sh" \
  && ok "run-all.sh defaults to the embedded scheduler" \
  || bad "run-all.sh no longer defaults EMBEDDED_SCHEDULER to true; the rig would schedule in a process install.sh never runs"

# 04-start-kcm.sh: render the script it ships to the VM against a stubbed limactl.
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
mkdir "$TMP/bin"
cat > "$TMP/bin/limactl" <<'EOF'
#!/usr/bin/env bash
if [ "$1" = shell ] && [[ " $* " == *" bash -s "* ]]; then cat > "$KCM_RENDERED"; fi
exit 0
EOF
chmod +x "$TMP/bin/limactl"
render_kcm() {
  : > "$TMP/kcm.sh"
  KCM_RENDERED="$TMP/kcm.sh" PATH="$TMP/bin:$PATH" bash "$REPO/scripts/conformance/04-start-kcm.sh" --workdir "$TMP/wd" "$@" >/dev/null 2>&1 || true
  cat "$TMP/kcm.sh"
}
kcm=$(render_kcm)
[ -n "$kcm" ] || { echo "FAIL: 04-start-kcm.sh rendered no VM script"; exit 1; }
assert_has "KCM gets the Service CIDR install.sh passes" "$kcm" "--service-cluster-ip-range=10.96.0.0/12"
assert_lacks "KCM drops the rig-only GC concurrency override" "$kcm" "--concurrent-gc-syncs"
kcm_dual=$(render_kcm --dual-stack)
assert_has "dual-stack KCM gets both Service CIDRs" "$kcm_dual" "--service-cluster-ip-range=10.96.0.0/12,fd00:96::/108"

# Expected flags are read from install.sh's own unit text, so a flag added there that the rig
# never passes fails here instead of going unnoticed. Rig-only differences are listed
# by filtering them out of the missing set with a one-line reason; none exist today.
flags_of() { grep -oE -- '--[a-z][a-z0-9-]*' | sort -u; }
assert_install_flags_passed() { # <name> <install flags> <rig flags>
  local missing f
  missing=$(comm -23 <(printf '%s\n' "$2") <(printf '%s\n' "$3"))
  [ -z "$missing" ] && ok "$1: the rig passes every flag install.sh's unit carries" \
    || for f in $missing; do bad "$1: install.sh passes $f but the rig does not, so conformance runs a configuration no installed cluster has"; done
}
INSTALL_SH="$REPO/scripts/install.sh"

# Rig-only difference: the rig's kubeconfigs must dial the loopback listener, and an explicit
# loopback --advertise-address would be refused as the kubernetes endpoint. The rig leaves it
# unset so the apiserver publishes its default-route IP, as upstream does.
install_api=$(grep -E '^ExecStart=\$BIN_DIR/u7s-apiserver ' "$INSTALL_SH" | flags_of | grep -vx -- '--advertise-address')
[ -n "$install_api" ] || { echo "FAIL: no u7s-apiserver ExecStart found in install.sh"; exit 1; }
rig_api=$({
  awk '/^ *"\$BINARY" \\$/ { on = 1; next } on { print } on && !/\\$/ { on = 0 }' "$REPO/scripts/u7s-start.sh"
  grep -E '(INSTALL_PARITY_ARGS|ADVERTISE_ARG|EMBEDDED_SCHEDULER_ARG)=' "$REPO/scripts/u7s-start.sh"
} | flags_of)
assert_install_flags_passed "apiserver" "$install_api" "$rig_api"

# install.sh runs u7s-kcm, so the rig's Rust mode (--rust-kcm-binary) is the one that mirrors it.
install_kcm=$({
  grep -E '^ExecStart=\$BIN_DIR/u7s-kcm ' "$INSTALL_SH"
  sed -n '/^kcm_node_cidr_mask_flags()/,/^}/p' "$INSTALL_SH"
} | flags_of)
[ -n "$install_kcm" ] || { echo "FAIL: no u7s-kcm ExecStart found in install.sh"; exit 1; }
: > "$TMP/fake-u7s-kcm"; chmod +x "$TMP/fake-u7s-kcm"
kcm_rust=$({ render_kcm --rust-kcm-binary "$TMP/fake-u7s-kcm"; render_kcm --rust-kcm-binary "$TMP/fake-u7s-kcm" --dual-stack; })
rig_kcm=$(printf '%s\n' "$kcm_rust" | awk '/setsid bash \/tmp\/kcm-supervisor.sh \/tmp\/u7s-kcm-rust/ { on = 1 } on { print } on && /&$/ { on = 0 }' | flags_of)
[ -n "$rig_kcm" ] || { echo "FAIL: 04-start-kcm.sh --rust-kcm-binary rendered no u7s-kcm launch"; exit 1; }
assert_install_flags_passed "u7s-kcm" "$install_kcm" "$rig_kcm"

controllers() { grep -oE -- '--controllers=[^ ]+' | head -1 | tr -d "'\\\\"; }
install_controllers="--controllers=$(sed -n 's/^KCM_CONTROLLERS="\(.*\)"$/\1/p' "$INSTALL_SH")"
assert_eq() { [ "$2" = "$3" ] && ok "$1" || bad "$1 — expected '$3', got '$2'"; }
rig_controllers=$(printf '%s\n' "$kcm_rust" | awk '/setsid bash \/tmp\/kcm-supervisor.sh \/tmp\/u7s-kcm-rust/ { on = 1 } on { print } on && /&$/ { on = 0 }' | controllers)
assert_eq "rig u7s-kcm runs the controller set install.sh enables, so controller behaviour is what users get" \
  "$(tr ',' '\n' <<<"$rig_controllers" | sort)" "$(tr ',' '\n' <<<"$install_controllers" | sort)"

# Kubelet feature gates: the rig's kubelet unit is install.sh's, rendered with its own
# kubelet_round2_flags; a hand-written --feature-gates list in lima-start.sh would drift.
if grep -qE -- '--feature-gates' "$REPO/scripts/conformance/lima-start.sh"; then
  bad "lima-start.sh hand-lists kubelet --feature-gates instead of rendering install.sh's unit"
else
  ok "rig kubelet gates come from install.sh's kubelet_round2_flags via the rendered unit, so memory and behaviour match a real install"
fi

# Non-gate kubelet ExecStart flags: the control-plane kubelet unit's ExecStart (plus the flags
# kubelet_round2_flags adds) is the expected set; the rig's is read from the script it ships
# to the VM, drop-in included. A flag only one side carries fails unless listed here as
# "<flag> <run-meta token> <reason>"; the token must be in RIG_ONLY_HOST_SETUP. None exist today.
KUBELET_RIG_ONLY_FLAGS=""
install_kubelet_flags() { # <install.sh>
  {
    grep -E '^ExecStart=\$BIN_DIR/kubelet .*--kubeconfig=\$STATE_DIR/kubelet-kubeconfig' "$1"
    sed -n '/^kubelet_round2_flags()/,/^}/p' "$1"
  } | flags_of
}
rig_kubelet_flags() { # <install.sh>
  { rig_kubelet_unit_script "$1" lima-node 10.0.0.5 | grep -E '^ExecStart='; printf '%s\n' "$RIG_KUBELET_DROPIN" | grep -E '^ExecStart='; sed -n '/^kubelet_round2_flags()/,/^}/p' "$1"; } | flags_of
}
kubelet_flag_drift() { # <install.sh for install side> <install.sh the rig renders from>
  local f allowed
  { comm -23 <(install_kubelet_flags "$1") <(rig_kubelet_flags "$2") | sed 's/^/missing in rig: /'
    comm -13 <(install_kubelet_flags "$1") <(rig_kubelet_flags "$2") | sed 's/^/rig-only: /'
  } | while IFS= read -r f; do
    allowed=$(printf '%s\n' "$KUBELET_RIG_ONLY_FLAGS" | awk -v f="${f##* }" '$1 == f && $2 != "" { print $2 }')
    [ -n "$allowed" ] && [[ ",$RIG_ONLY_HOST_SETUP," == *",$allowed,"* ]] || echo "$f"
  done
}
install_kubelet=$(install_kubelet_flags "$INSTALL_SH")
[ -n "$install_kubelet" ] || { echo "FAIL: no control-plane kubelet ExecStart found in install.sh"; exit 1; }
drift=$(kubelet_flag_drift "$INSTALL_SH" "$INSTALL_SH")
[ -z "$drift" ] && ok "rig kubelet ExecStart carries exactly install.sh's control-plane flags" \
  || bad "rig kubelet flags differ from install.sh's control-plane unit, so conformance runs a kubelet no installed node has: $drift"

while read -r flag token _; do
  [ -z "$flag" ] || { [[ ",$RIG_ONLY_HOST_SETUP," == *",$token,"* ]] && ok "allowlisted $flag is recorded as $token" \
    || bad "allowlisted $flag cites '$token', which run-meta never records"; }
done <<< "$KUBELET_RIG_ONLY_FLAGS"

# The check must fire: a flag appearing in the rig's rendered unit but not install.sh's is reported.
scratch="$TMP/install-dummy-flag.sh"
sed -E 's|^(ExecStart=\$BIN_DIR/kubelet .*--kubeconfig=\$STATE_DIR/kubelet-kubeconfig.*)$|\1 --dummy-rig-flag=1|' "$INSTALL_SH" > "$scratch"
assert_has "a flag added only to the rendered kubelet unit is reported as drift" \
  "$(kubelet_flag_drift "$INSTALL_SH" "$scratch")" "rig-only: --dummy-rig-flag"

echo ""
echo "install-flag-parity logic: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
