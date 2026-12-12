#!/usr/bin/env bash
# Regression test: install-rust-kcm.sh must make the Go and Rust KCMs own disjoint controller sets.
# A controller left in both runs twice (competing writes); one left in neither is never reconciled,
# so CI would go green while exercising nothing. Both directions are derived from
# kcm-ported-controllers.txt, never hardcoded.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
# shellcheck source=scripts/conformance/install-rust-kcm.sh
source "$REPO/scripts/conformance/install-rust-kcm.sh"

PASS=0
FAIL=0
ok() { echo "PASS: $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL: $1"; FAIL=$((FAIL + 1)); }

PORTED="$(ported_names < "$REPO/scripts/conformance/kcm-ported-controllers.txt")"
[ -n "$PORTED" ] && ok "ported list is non-empty" || bad "ported list is empty"

GO_UNIT_IN='ExecStart=/opt/u7s/bin/kube-controller-manager --kubeconfig=/k --controllers=*,bootstrap-signer-controller,-service-cidr-controller --leader-elect=false'
GO_OUT="$(exclude_ported_from_go_unit "$PORTED" <<<"$GO_UNIT_IN")"
GO_CONTROLLERS="$(grep -oE -- '--controllers=[^ ]+' <<<"$GO_OUT")"
RUST_CONTROLLERS="$(rust_unit /usr/local/bin/u7s-kcm "$PORTED" | grep -oE -- "--controllers=[^ ]+" | sed "s/--controllers=/,/")"

for n in ${PORTED//,/ }; do
  case ",$GO_CONTROLLERS," in
    *",$n,"*) bad "Go KCM lists $n by name ahead of -$n, and Go enables on the first match" ;;
  esac
  case ",$GO_CONTROLLERS," in
    *",-$n,"*) ok "Go KCM excludes $n" ;;
    *) bad "Go KCM still runs $n, so both KCMs would reconcile it" ;;
  esac
  case ",$RUST_CONTROLLERS," in
    *",$n,"*) ok "Rust KCM owns $n" ;;
    *) bad "Rust KCM does not own $n, so nothing reconciles it" ;;
  esac
done

case "$GO_CONTROLLERS" in
  --controllers=\*,-service-cidr-controller,*) ok "Go KCM keeps its original controller list minus the ported names it listed explicitly" ;;
  *) bad "Go KCM controller list was mangled: $GO_CONTROLLERS" ;;
esac
grep -q -- '--leader-elect=false' <<<"$GO_OUT" && ok "rest of the Go unit line is preserved" || bad "text after --controllers was lost"

if exclude_ported_from_go_unit "$PORTED" <<<'ExecStart=/bin/true' 2>/dev/null; then
  bad "a Go unit without --controllers must fail loud, not silently leave Go owning everything"
else
  ok "Go unit without --controllers is rejected"
fi

IPAM="$(node_ipam_flags <<<"$GO_UNIT_IN --allocate-node-cidrs=true --cluster-cidr=10.244.0.0/16,fd00:244::/56 --service-cluster-ip-range=10.96.0.0/12 --node-cidr-mask-size-ipv4=24 --node-cidr-mask-size-ipv6=64 --leader-elect=false")"
[ "$IPAM" = "--allocate-node-cidrs=true --cluster-cidr=10.244.0.0/16,fd00:244::/56 --service-cluster-ip-range=10.96.0.0/12 --node-cidr-mask-size-ipv4=24 --node-cidr-mask-size-ipv6=64" ] \
  && ok "node-ipam flags are lifted from the Go unit" || bad "node-ipam flags not extracted: $IPAM"
RUST_UNIT="$(rust_unit /usr/local/bin/u7s-kcm "$PORTED" "$IPAM")"
grep -q -- '--allocate-node-cidrs=true --cluster-cidr=10.244.0.0/16,fd00:244::/56' <<<"$RUST_UNIT" \
  && ok "Rust unit carries the node-ipam flags, so podCIDRs are allocated with the cluster's ranges" || bad "Rust unit lacks node-ipam flags"

grep -q -- '--use-service-account-credentials=true' <<<"$RUST_UNIT" \
  && ok "Rust unit runs per-controller ServiceAccounts, so no shared-identity RBAC grant is needed" || bad "Rust unit lacks --use-service-account-credentials=true"

grep -q -- '--secure-port=0' <<<"$RUST_UNIT" \
  && ok "Rust unit disables its secure port, so it cannot collide with the Go KCM on 10257" || bad "Rust unit lacks --secure-port=0"

SIGN="$(cluster_signing_flags <<<"$GO_UNIT_IN --cluster-signing-cert-file=/v/i.pem --cluster-signing-key-file=/v/i.key --cluster-signing-duration=8760h --leader-elect=false")"
[ "$SIGN" = "--cluster-signing-cert-file=/v/i.pem --cluster-signing-key-file=/v/i.key --cluster-signing-duration=8760h" ] \
  && ok "cluster-signing flags are lifted from the Go unit, so the Rust signer uses the same CA" || bad "cluster-signing flags not extracted: $SIGN"
[ -z "$(cluster_signing_flags <<<"$GO_UNIT_IN")" ] && ok "a Go unit without signing flags yields none" || bad "invented signing flags"

restart_count_clean u7s-kcm 0 2>/dev/null && ok "zero restarts passes" || bad "a clean run was rejected"
for v in 1 7 ""; do
  if restart_count_clean u7s-kcm-rust "$v" 2>/dev/null; then
    bad "NRestarts='$v' accepted, so a crash-looping KCM would pass the gate"
  else
    ok "NRestarts='$v' is rejected"
  fi
done

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
