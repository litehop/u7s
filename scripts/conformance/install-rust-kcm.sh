#!/usr/bin/env bash
# Hand the ported controllers (kcm-ported-controllers.txt) from the Go KCM that scripts/install.sh
# set up to u7s-kcm, on the install topology (systemd units, one node). Run as root after install.sh.
#
#   install-rust-kcm.sh --binary <u7s-kcm> --admin-kubeconfig <path>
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
  sed -E "s|(--controllers=[^ ]+)|\\1$excl|" <<<"$unit"
}

# $1 binary path, $2 ported names. stdout: the Rust KCM unit.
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
ExecStart=$1 --kubeconfig=$STATE_DIR/kcm-kubeconfig --root-ca-file=$STATE_DIR/ca-bundle.pem --controllers=$2
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF
}

main() {
  local binary="" admin=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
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
  exclude_ported_from_go_unit "$ported" < "$GO_UNIT" > "$GO_UNIT.new"
  mv "$GO_UNIT.new" "$GO_UNIT"
  rust_unit /usr/local/bin/u7s-kcm "$ported" > "$RUST_UNIT"
  systemctl daemon-reload
  systemctl enable u7s-kcm-rust.service
  systemctl restart u7s-kcm.service u7s-kcm-rust.service

  sleep 5
  for u in u7s-kcm u7s-kcm-rust; do
    systemctl is-active --quiet "$u.service" || { echo "error: $u.service is not active" >&2; journalctl -u "$u" --no-pager | tail -30 >&2; exit 1; }
  done
  echo "Go KCM:   $(systemctl show -p ExecStart --value u7s-kcm.service | grep -oE -- '--controllers=[^ ;]+' | sed -n 1p)"
  echo "Rust KCM: $(systemctl show -p ExecStart --value u7s-kcm-rust.service | grep -oE -- '--controllers=[^ ;]+' | sed -n 1p)"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
