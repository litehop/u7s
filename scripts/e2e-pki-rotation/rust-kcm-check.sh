#!/usr/bin/env bash
# Sourced by leaf-rotation.sh and intermediate-rotation.sh. When the stack runs the Rust KCM
# (run-all.sh --rust-kcm) the rotation must also reach u7s-kcm over its pooled connections:
# same process, new work still reconciled, no TLS errors since the snapshot. Without
# --rust-kcm (no u7s-kcm-rust process in the VM) every function is a no-op.
#
# Needs from the caller: VM, NS, NAME, k, poll, fail.

# count_tls_errors: ERROR/WARN lines on stdin that mention a TLS or certificate failure. The
# WARN politeia logs when it ends a watch so the reconnect uses rotated material is the
# mechanism working, not a failure.
count_tls_errors() {
  { grep -iE "(ERROR|WARN).*(tls|certificate|handshake|x509|unknown ?ca)" || true; } |
    { grep -v "TLS material was replaced" || true; } | wc -l | tr -d ' '
}

rust_kcm_pid() { limactl shell "$VM" pgrep -x u7s-kcm-rust 2>/dev/null | sed -n 1p || true; }
rust_kcm_tls_errors() { limactl shell "$VM" cat /tmp/u7s-kcm.log 2>/dev/null | count_tls_errors; }

rust_kcm_snapshot() {
  RKCM_PID="$(rust_kcm_pid)"
  [ -n "$RKCM_PID" ] || return 0
  RKCM_ERRS="$(rust_kcm_tls_errors)"
  echo "u7s-kcm pid $RKCM_PID ($RKCM_ERRS TLS error lines in its log so far)"
}

# rust_kcm_check <tag>: a namespace made now must get kube-root-ca.crt and the default
# ServiceAccount from u7s-kcm, and the process must be the one snapshotted.
rust_kcm_check() {
  [ -n "${RKCM_PID:-}" ] || return 0
  local tag="$1" ns="$NAME-rkcm-$SECONDS"
  [ "$(rust_kcm_pid)" = "$RKCM_PID" ] || fail "$tag: u7s-kcm was restarted (pid $RKCM_PID)"
  k create namespace "$ns" >/dev/null
  have_root_ca() { k -n "$ns" get configmap kube-root-ca.crt >/dev/null 2>&1; }
  have_default_sa() { k -n "$ns" get serviceaccount default >/dev/null 2>&1; }
  poll 90 have_root_ca || fail "$tag: u7s-kcm never published kube-root-ca.crt into $ns"
  poll 90 have_default_sa || fail "$tag: u7s-kcm never created the default ServiceAccount in $ns"
  local errs
  errs="$(rust_kcm_tls_errors)"
  [ "$errs" -le "$RKCM_ERRS" ] || fail "$tag: u7s-kcm logged $((errs - RKCM_ERRS)) new TLS/certificate errors"
  k delete namespace "$ns" --wait=false >/dev/null 2>&1 || true
  echo "PASS: $tag: u7s-kcm (pid $RKCM_PID, not restarted) still reconciles new namespaces; no new TLS errors"
}
