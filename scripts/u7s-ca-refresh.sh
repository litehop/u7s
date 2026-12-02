#!/usr/bin/env bash
# u7s-ca-refresh: pick up the cluster's current CA bundle on an already-joined
# worker, so a root succession reaches ca.pem (kubelet's clientCAFile and the
# kubeconfig's certificate-authority). Ships in the signed release tarball and
# is installed beside the binaries; u7s-ca-refresh.timer runs it hourly.
#
# Trust is never re-bootstrapped. kube-public/cluster-info is fetched
# anonymously (it is readable only by system:anonymous, so no client cert is
# sent) over TLS verified against the CURRENT ca.pem. This is weaker than
# kubeadm discovery, which also checks the bootstrap-token JWS and a CA hash
# pin: the token is gone and there is no pin, so integrity rests on the current
# CA alone. The published bundle is accepted only if it overlaps what is
# trusted now (it contains a currently trusted cert, or a CA certificate signed
# by one) and the apiserver's serving cert verifies under it. A worker offline
# for the whole overlap fails here and must re-join.
set -euo pipefail

STATE_DIR="${U7S_STATE_DIR:-/var/lib/u7s}"

# The CA bundle (PEM) embedded in a cluster-info kubeconfig file, empty when absent.
cluster_info_ca_pem() {
  { sed -n 's/^ *certificate-authority-data: *//p' "$1" | head -n1 | base64 -d; } 2>/dev/null || true
}

# Splits the PEM bundle $1 into $2.<n> (one certificate each); prints n.
split_pem_bundle() {
  awk -v dir="$2." '/-----BEGIN CERTIFICATE-----/{n++} n{print > (dir n)} END{print n+0}' "$1"
}

# SHA-256 fingerprints of the PEM bundle $1, sorted, one per line. Splits into
# $2.<n> scratch files; fails if any block is not a certificate.
bundle_fingerprints() {
  local n i
  n="$(split_pem_bundle "$1" "$2")"
  [ "$n" -gt 0 ] || return 1
  for i in $(seq 1 "$n"); do
    openssl x509 -in "$2.$i" -noout -fingerprint -sha256 | cut -d= -f2 || return 1
  done | sort
}

# True when certificate file $1 asserts basicConstraints CA:TRUE. A leaf signed
# by a trusted root must not count as overlap: it would let anyone holding one
# issued certificate choose this worker's trust.
is_ca_cert() {
  local text bc
  text="$(openssl x509 -in "$1" -noout -text 2>/dev/null)" || return 1
  bc="$(printf '%s\n' "$text" | awk '/X509v3 Basic Constraints:/{getline; print; exit}')"
  [[ "$bc" == *"CA:TRUE"* ]]
}

server_url() {
  sed -n 's/^ *server: *//p' "$STATE_DIR/kubeconfig" | head -n1
}

# write_private <dest>: stdin to <dest> as a 0600 file via a same-directory
# rename, so a reader never sees a half-written ca.pem.
write_private() {
  local dest="$1" tmp
  tmp="$(mktemp "$(dirname "$dest")/.$(basename "$dest").XXXXXX")" || return 1
  if cat > "$tmp" && mv -f "$tmp" "$dest"; then return 0; fi
  rm -f "$tmp"
  return 1
}

refresh_worker_ca() {
  local ca="$STATE_DIR/ca.pem" work err n i fp server overlap=0
  if [ -f "$STATE_DIR/ca.key" ] || [ ! -f "$STATE_DIR/kubeconfig" ] || [ ! -s "$ca" ]; then
    echo "error: u7s-ca-refresh runs on a joined worker (a kubeconfig and ca.pem and no local ca.key under $STATE_DIR); a control plane's CA is managed by u7s-apiserver" >&2
    return 1
  fi
  command -v jq >/dev/null 2>&1 || { echo "error: jq is required (installed by the join)" >&2; return 1; }
  server="$(server_url)"

  work="$(mktemp -d /var/tmp/u7s-ca-refresh.XXXXXX)"
  if ! curl --proto '=https' --tlsv1.2 -fsSL --cacert "$ca" "$server/api/v1/namespaces/kube-public/configmaps/cluster-info" > "$work/info.json" 2> "$work/err"; then
    err="$(tr '\n' ' ' < "$work/err")"
    rm -rf "$work"
    echo "error: could not fetch kube-public/cluster-info ($err) with the server verified against the current $ca -- $ca left unchanged" >&2
    return 1
  fi
  jq -j '.data.kubeconfig // empty' "$work/info.json" > "$work/kubeconfig.yaml" 2>/dev/null || true
  cluster_info_ca_pem "$work/kubeconfig.yaml" > "$work/new-raw.pem"
  if ! bundle_fingerprints "$work/new-raw.pem" "$work/new" > "$work/new.fp"; then
    rm -rf "$work"
    echo "error: kube-public/cluster-info carries no valid CA certificate bundle -- $ca left unchanged" >&2
    return 1
  fi
  if ! bundle_fingerprints "$ca" "$work/old" > "$work/old.fp"; then
    rm -rf "$work"
    echo "error: $ca holds no valid certificate -- cannot verify a refreshed bundle against it; re-join this worker" >&2
    return 1
  fi
  if cmp -s "$work/old.fp" "$work/new.fp"; then
    n="$(wc -l < "$work/new.fp" | tr -d ' ')"
    rm -rf "$work"
    echo "CA bundle unchanged ($n certificate(s)); nothing to do."
    return 0
  fi

  n="$(split_pem_bundle "$work/new-raw.pem" "$work/new")"
  for i in $(seq 1 "$n"); do
    fp="$(openssl x509 -in "$work/new.$i" -noout -fingerprint -sha256 | cut -d= -f2)"
    if grep -qxF "$fp" "$work/old.fp" \
      || { is_ca_cert "$work/new.$i" && openssl verify -CAfile "$ca" "$work/new.$i" >/dev/null 2>&1; }; then
      overlap=1
    fi
    openssl x509 -in "$work/new.$i"
  done > "$work/new.pem"
  if [ "$overlap" -ne 1 ]; then
    echo "error: the CA bundle published in cluster-info ($(tr '\n' ' ' < "$work/new.fp")) shares no certificate with, and has no CA certificate signed by, the currently trusted bundle ($(tr '\n' ' ' < "$work/old.fp")) -- refusing to trust it ($ca left unchanged). If the cluster CA was replaced without an overlap this worker must re-join with a fresh token." >&2
    rm -rf "$work"
    return 1
  fi
  # /version is readable anonymously (system:public-info-viewer).
  if ! curl --proto '=https' --tlsv1.2 -fsSL --cacert "$work/new.pem" -o /dev/null "$server/version" 2> "$work/err"; then
    err="$(tr '\n' ' ' < "$work/err")"
    rm -rf "$work"
    echo "error: the apiserver's certificate does not verify under the new CA bundle ($err); installing it would lock this worker out -- $ca left unchanged" >&2
    return 1
  fi

  write_private "$ca" < "$work/new.pem" || { rm -rf "$work"; echo "error: could not write $ca" >&2; return 1; }
  echo "Replaced $ca (kubelet clientCAFile and kubeconfig CA): $(tr '\n' ' ' < "$work/old.fp")-> $(tr '\n' ' ' < "$work/new.fp"); restarting kubelet to reload the kubeconfig CA."
  rm -rf "$work"
  systemctl restart kubelet.service || { echo "error: $ca was replaced but 'systemctl restart kubelet.service' failed -- kubelet may still run on the old CA (journalctl -u kubelet)" >&2; return 1; }
}

refresh_worker_ca
