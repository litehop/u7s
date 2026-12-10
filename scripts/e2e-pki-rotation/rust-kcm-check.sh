#!/usr/bin/env bash
# Sourced by leaf-rotation.sh and intermediate-rotation.sh. When the stack runs the Rust KCM
# (run-all.sh --rust-kcm --embedded-scheduler false, and the caller passes --rust-kcm) the
# rotation must also reach u7s-kcm over its pooled connections: same single process, its TLS
# material reloaded at least once since the snapshot, new work still reconciled, no TLS or
# connection errors since the snapshot. Without --rust-kcm every function is a no-op; with it,
# a missing, duplicated or silent u7s-kcm fails the run instead of passing vacuously.
#
# Needs from the caller: VM, NS, NAME, k, poll, fail; RUST_KCM=1 when --rust-kcm was given.

# count_tls_errors: ERROR/WARN lines on stdin that mention a TLS, certificate or dropped-connection
# failure (a stale pooled connection typically surfaces as closed/broken pipe/EOF). The WARN
# politeia logs when it ends a watch so the reconnect uses rotated material is the mechanism
# working, not a failure.
count_tls_errors() {
  { grep -iE "(ERROR|WARN).*(tls|certificate|handshake|x509|unknown ?ca|connection closed|broken pipe|(^|[^[:alpha:]])eof($|[^[:alpha:]]))" || true; } |
    { grep -v "TLS material was replaced" || true; } | wc -l | tr -d ' '
}

# count_tls_reloads: lines on stdin that record politeia noticing rotated TLS material.
count_tls_reloads() { { grep -F "TLS material changed on disk generation=" || true; } | wc -l | tr -d ' '; }

rust_kcm_pids() { limactl shell "$VM" pgrep -x u7s-kcm-rust 2>/dev/null || true; }
rust_kcm_log() { limactl shell "$VM" cat /tmp/u7s-kcm.log 2>/dev/null || true; }

rust_kcm_snapshot() {
  local pids log
  pids="$(rust_kcm_pids)"
  if [ -z "$pids" ]; then
    [ -z "${RUST_KCM:-}" ] || fail "--rust-kcm given but no u7s-kcm-rust process in $VM (never started, or already crashed)"
    return 0
  fi
  [ "$(printf '%s\n' "$pids" | wc -l | tr -d ' ')" -eq 1 ] ||
    fail "more than one u7s-kcm-rust process in $VM ($(printf '%s ' $pids)); the check cannot tell which one rotated"
  RKCM_PID="$pids"
  log="$(rust_kcm_log)"
  RKCM_ERRS="$(count_tls_errors <<<"$log")"
  RKCM_GENS="$(count_tls_reloads <<<"$log")"
  echo "u7s-kcm pid $RKCM_PID ($RKCM_ERRS TLS error lines, $RKCM_GENS TLS reloads in its log so far)"
}

# rust_kcm_check <tag>: a namespace made now must get kube-root-ca.crt and the default
# ServiceAccount from u7s-kcm, the process must be the one snapshotted, and its log must show
# it reloaded rotated TLS material.
rust_kcm_check() {
  if [ -z "${RKCM_PID:-}" ]; then
    [ -z "${RUST_KCM:-}" ] || fail "$1: --rust-kcm given but rust_kcm_snapshot found no u7s-kcm, so nothing was checked"
    return 0
  fi
  local tag="$1" ns="$NAME-rkcm-$SECONDS" errs
  [ "$(rust_kcm_pids)" = "$RKCM_PID" ] || fail "$tag: u7s-kcm was restarted, replaced or duplicated (snapshot pid $RKCM_PID)"
  k create namespace "$ns" >/dev/null
  have_root_ca() { k -n "$ns" get configmap kube-root-ca.crt >/dev/null 2>&1; }
  have_default_sa() { k -n "$ns" get serviceaccount default >/dev/null 2>&1; }
  reloaded() { [ "$(rust_kcm_log | count_tls_reloads)" -gt "$RKCM_GENS" ]; }
  poll 90 have_root_ca || fail "$tag: u7s-kcm never published kube-root-ca.crt into $ns"
  poll 90 have_default_sa || fail "$tag: u7s-kcm never created the default ServiceAccount in $ns"
  poll "${RKCM_RELOAD_WAIT:-60}" reloaded ||
    fail "$tag: u7s-kcm logged no 'TLS material changed on disk generation=' line since the snapshot, so the rotation never reached it"
  errs="$(rust_kcm_log | count_tls_errors)"
  [ "$errs" -le "$RKCM_ERRS" ] || fail "$tag: u7s-kcm logged $((errs - RKCM_ERRS)) new TLS/connection errors"
  k delete namespace "$ns" --wait=false >/dev/null 2>&1 || true
  echo "PASS: $tag: u7s-kcm (pid $RKCM_PID, not restarted) reloaded rotated TLS material, still reconciles new namespaces; no new TLS/connection errors"
}
