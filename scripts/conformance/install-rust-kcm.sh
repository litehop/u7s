#!/usr/bin/env bash
# Hand the ported controllers (kcm-ported-controllers.txt) from the Go KCM that scripts/install.sh
# set up to u7s-kcm, on the install topology (systemd units, one node). Run as root after install.sh.
#
#   install-rust-kcm.sh --binary <u7s-kcm> --admin-kubeconfig <path>
#
#   install-rust-kcm.sh --assert-no-restarts   (after the suite: fails if either KCM unit restarted)
#
# Excludes the ported names from u7s-kcm.service's --controllers, starts u7s-kcm-rust.service
# owning exactly those, and prints both effective command lines so the run proves who owns what.
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
STATE_DIR=/var/lib/u7s
GO_UNIT=/etc/systemd/system/u7s-kcm.service
RUST_UNIT=/etc/systemd/system/u7s-kcm-rust.service

# stdin: the ported-controllers file. stdout: its names, comma-joined.
ported_names() { grep -v '^[[:space:]]*\(#\|$\)' | paste -sd, -; }

# $1 ported names (comma-joined); stdin: the Go unit. stdout: the unit with each name excluded
# from --controllers. Fails when the unit has no --controllers flag to edit.
exclude_ported_from_go_unit() {
  local names="$1" excl="" n unit
  for n in ${names//,/ }; do excl="$excl,-$n"; done
  unit="$(cat)"
  grep -q -- '--controllers=[^ ]*' <<<"$unit" || { echo "error: Go KCM unit has no --controllers flag" >&2; return 1; }
  # Go enables a controller on the first of "name" or "-name" it meets, so an explicit "name"
  # (install.sh enables bootstrap-signer-controller by name) must go, not just be followed by "-name".
  for n in ${names//,/ }; do unit="$(sed -E "s#(--controllers=[^ ]*),$n(,| |\$)#\\1\\2#" <<<"$unit")"; done
  sed -E "s|(--controllers=[^ ]+)|\\1$excl|" <<<"$unit"
}

# stdin: the Go unit. stdout: its node-ipam flags, space-joined (--allocate-node-cidrs, --cluster-cidr,
# --service-cluster-ip-range, --node-cidr-mask-size[-ipv4|-ipv6]), for the Rust unit to share.
node_ipam_flags() {
  grep -oE -- '--(allocate-node-cidrs|cluster-cidr|service-cluster-ip-range|node-cidr-mask-size(-ipv4|-ipv6)?)=[^ ]+' | paste -sd' ' -
}

# stdin: the Go unit. stdout: its --cluster-signing-{cert-file,key-file,duration}, which the Rust CSR signer
# needs; empty when the unit has none.
cluster_signing_flags() {
  { grep -oE -- '--cluster-signing-(cert-file|key-file|duration)=[^ ]+' || true; } | paste -sd' ' -
}

# $1 binary path, $2 ported names, $3 extra flags (node-ipam). stdout: the Rust KCM unit.
rust_unit() {
  cat <<EOF
[Unit]
Description=u7s-kcm (Rust kube-controller-manager port)
After=u7s-apiserver.service
Requires=u7s-apiserver.service
StartLimitIntervalSec=0

[Service]
Type=simple
WorkingDirectory=$STATE_DIR
ExecStart=$1 --kubeconfig=$STATE_DIR/kcm-kubeconfig --root-ca-file=$STATE_DIR/ca-bundle.pem --controllers=$2 ${3:-}
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF
}

# $1 unit, $2 NRestarts value. Anything but exactly 0 fails: a crash-looping unit passes is-active
# between restarts.
restart_count_clean() {
  [[ "$2" == 0 ]] || { echo "error: $1.service restarted ($2; empty = unreadable) during the run" >&2; return 1; }
}

assert_no_restarts() {
  local u rc=0
  for u in u7s-kcm u7s-kcm-rust; do
    restart_count_clean "$u" "$(systemctl show -p NRestarts --value "$u.service")" || { rc=1; journalctl -u "$u" --no-pager | tail -30 >&2; }
  done
  return $rc
}

wait_active() {
  local i
  for i in $(seq 30); do
    systemctl is-active --quiet "$1.service" && return 0
    sleep 1
  done
  return 1
}

# $1 admin kubeconfig. The Go KCM excludes the ported controllers, so only u7s-kcm-rust can create
# these: Endpoints + EndpointSlice (endpoints, endpointslice), the default ServiceAccount
# (serviceaccount), kube-root-ca.crt (root-ca-certificate-publisher) and a mirrored EndpointSlice
# (endpointslice-mirroring). pod-gc and ttl-after-finished leave no cheap trace; a controller that
# exits takes the process down and is caught by the NRestarts gate.
assert_rust_kcm_reconciled() {
  local k=(kubectl --kubeconfig="$1") ns=u7s-kcm-probe i
  "${k[@]}" create namespace "$ns" >/dev/null
  "${k[@]}" -n "$ns" apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Service
metadata: {name: sel}
spec: {selector: {app: probe}, ports: [{port: 80}]}
---
apiVersion: v1
kind: Service
metadata: {name: mirror}
spec: {ports: [{port: 80}]}
---
apiVersion: v1
kind: Endpoints
metadata: {name: mirror}
subsets: [{addresses: [{ip: 10.255.255.1}], ports: [{port: 80}]}]
EOF
  local -a checks=(
    "serviceaccount default"
    "configmap kube-root-ca.crt"
    "endpoints sel"
    "endpointslice -l kubernetes.io/service-name=sel,endpointslice.kubernetes.io/managed-by=endpointslice-controller.k8s.io"
    "endpointslice -l kubernetes.io/service-name=mirror,endpointslice.kubernetes.io/managed-by=endpointslicemirroring-controller.k8s.io"
  )
  local c missing
  for i in $(seq 60); do
    missing=""
    for c in "${checks[@]}"; do
      # shellcheck disable=SC2086
      [ -n "$("${k[@]}" -n "$ns" get $c -o name 2>/dev/null)" ] || missing="$missing; $c"
    done
    [ -z "$missing" ] && break
    sleep 1
  done
  "${k[@]}" delete namespace "$ns" --wait=false >/dev/null || true
  [ -z "$missing" ] || { echo "error: u7s-kcm-rust did not reconcile${missing}" >&2; journalctl -u u7s-kcm-rust --no-pager | tail -30 >&2; return 1; }
  echo "Rust KCM reconciled: default SA, kube-root-ca.crt, Endpoints, EndpointSlice, mirrored EndpointSlice"
}

main() {
  local binary="" admin=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --assert-no-restarts) assert_no_restarts; exit ;;
      --binary) binary="$2"; shift 2 ;;
      --admin-kubeconfig) admin="$2"; shift 2 ;;
      *) echo "Unknown argument: $1" >&2; exit 1 ;;
    esac
  done
  [ -x "$binary" ] || { echo "error: --binary must be an executable file" >&2; exit 1; }
  [ -f "$admin" ] || { echo "error: --admin-kubeconfig must be a file" >&2; exit 1; }

  local ported
  ported="$(ported_names < "$DIR/kcm-ported-controllers.txt")"
  [ -n "$ported" ] || { echo "error: kcm-ported-controllers.txt names no controller" >&2; exit 1; }

  install -m 755 "$binary" /usr/local/bin/u7s-kcm
  kubectl --kubeconfig="$admin" apply -f "$DIR/rust-kcm-rbac.yaml"

  # Stop the Go KCM first so the two never reconcile the same controller.
  systemctl stop u7s-kcm.service
  local ipam_flags
  ipam_flags="$(node_ipam_flags < "$GO_UNIT")"
  [ -n "$ipam_flags" ] || { echo "error: Go KCM unit has no node-ipam flags to hand to the Rust KCM" >&2; exit 1; }
  local signing_flags
  signing_flags="$(cluster_signing_flags < "$GO_UNIT")"
  case "$signing_flags" in
    *--cluster-signing-cert-file=*--cluster-signing-key-file=*|*--cluster-signing-key-file=*--cluster-signing-cert-file=*) ;;
    *) echo "error: Go KCM unit has no --cluster-signing-cert-file/--cluster-signing-key-file to hand to the Rust KCM" >&2; exit 1 ;;
  esac
  exclude_ported_from_go_unit "$ported" < "$GO_UNIT" > "$GO_UNIT.new"
  mv "$GO_UNIT.new" "$GO_UNIT"
  rust_unit /usr/local/bin/u7s-kcm "$ported" "$ipam_flags $signing_flags" > "$RUST_UNIT"
  systemctl daemon-reload
  systemctl enable u7s-kcm-rust.service
  systemctl restart u7s-kcm.service u7s-kcm-rust.service

  for u in u7s-kcm u7s-kcm-rust; do
    wait_active "$u" || { echo "error: $u.service is not active" >&2; journalctl -u "$u" --no-pager | tail -30 >&2; exit 1; }
  done
  assert_rust_kcm_reconciled "$admin"
  echo "Go KCM:   $(systemctl show -p ExecStart --value u7s-kcm.service | grep -oE -- '--controllers=[^ ;]+' | sed -n 1p)"
  echo "Rust KCM: $(systemctl show -p ExecStart --value u7s-kcm-rust.service | grep -oE -- '--controllers=[^ ;]+' | sed -n 1p)"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
