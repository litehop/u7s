#!/usr/bin/env bash
# Regression test for scripts/u7s-ca-refresh.sh (shipped in the release tarball as u7s-ca-refresh):
# a joined worker picks up a successor CA bundle from kube-public/cluster-info only when it
# overlaps the bundle it already trusts via a CA certificate, never trusts a foreign bundle or a
# bare leaf, and leaves ca.pem untouched on every failure.
#
# The real script runs as an executable. curl is a PATH stub that does real certificate-chain
# verification (openssl verify) against whatever --cacert the script passes, so the CA-file
# plumbing and the lock-out probe are exercised; systemctl is a stub.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib/drain-grep.sh"

DIR="$(cd "$(dirname "$0")" && pwd)"
INSTALL="$DIR/install.sh"
SCRIPT="$DIR/u7s-ca-refresh.sh"
PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi
}

command -v jq >/dev/null || { echo "FAIL: jq is required to run this test" >&2; exit 1; }
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

mkroot() { # name -> $WORK/name.key, name.pem (self-signed CA)
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 \
    -subj "/CN=$1" -addext basicConstraints=critical,CA:TRUE -keyout "$WORK/$1.key" -out "$WORK/$1.pem" 2>/dev/null
}
mkroot rootA
mkroot rootB
mkroot rootX
# rootB's key cross-signed by rootA: chains to A without containing it
openssl req -new -key "$WORK/rootB.key" -subj "/CN=rootB" -out "$WORK/rootB.csr" 2>/dev/null
printf 'basicConstraints=critical,CA:TRUE\n' > "$WORK/ext"
openssl x509 -req -in "$WORK/rootB.csr" -CA "$WORK/rootA.pem" -CAkey "$WORK/rootA.key" -CAcreateserial \
  -days 30 -extfile "$WORK/ext" -out "$WORK/crossB.pem" 2>/dev/null
mkleaf() { # name issuer -> $WORK/name.pem: a non-CA serving cert issued by $issuer
  openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=$1" \
    -keyout "$WORK/$1.key" -out "$WORK/$1.csr" 2>/dev/null
  printf 'basicConstraints=CA:FALSE\nsubjectAltName=DNS:cp.invalid\n' > "$WORK/$1.ext"
  openssl x509 -req -in "$WORK/$1.csr" -CA "$WORK/$2.pem" -CAkey "$WORK/$2.key" -CAcreateserial \
    -days 30 -extfile "$WORK/$1.ext" -out "$WORK/$1.pem" 2>/dev/null
}
mkleaf leafA rootA
mkleaf srvB rootB
mkleaf srvX rootX
# a non-CA leaf whose subject merely spells CA:TRUE, signed by the trusted root
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=CA:TRUE" \
  -keyout "$WORK/cnleaf.key" -out "$WORK/cnleaf.csr" 2>/dev/null
printf 'basicConstraints=CA:FALSE\n' > "$WORK/cnleaf.ext"
openssl x509 -req -in "$WORK/cnleaf.csr" -CA "$WORK/rootA.pem" -CAkey "$WORK/rootA.key" -CAcreateserial \
  -days 30 -extfile "$WORK/cnleaf.ext" -out "$WORK/cnleaf.pem" 2>/dev/null
# The apiserver mid-rotation: serving cert from the new root, chain carrying the cross-signed
# intermediate, so it verifies under the old root (fetch) and under the new one (probe).
cat "$WORK/srvB.pem" "$WORK/crossB.pem" > "$WORK/chainB.pem"

SD="$WORK/state"
mkdir -p "$SD" "$WORK/stubbin"
printf 'server: https://cp.invalid:6443\n' > "$SD/kubeconfig"

cat > "$WORK/stubbin/curl" <<'STUB'
#!/usr/bin/env bash
cacert="" url=""
while [ $# -gt 0 ]; do
  case "$1" in
    --cacert) cacert="$2"; shift 2 ;;
    --proto|-o) shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
echo "cacert=$cacert url=$url" >> "$CURL_LOG"
chain="$FETCH_CHAIN"
case "$url" in */version) chain="${PROBE_CHAIN:-$FETCH_CHAIN}" ;; esac
[ -z "${FETCH_FAIL:-}" ] || { echo "connection refused" >&2; exit 7; }
# Same-subject cross-signed anchors make some openssl builds pick the wrong issuer; the
# cross-signed case tests the overlap decision, not chain building.
if [ -n "${PROBE_SKIP_VERIFY:-}" ]; then case "$url" in */version) echo '{}'; exit 0 ;; esac; fi
if ! openssl verify -CAfile "$cacert" -untrusted "$chain" "$chain" >/dev/null 2>&1; then
  echo "SSL certificate problem: unable to get local issuer certificate" >&2
  exit 60
fi
case "$url" in
  */cluster-info) cat "$INFO" ;;
  */version) echo '{}' ;;
esac
STUB
cat > "$WORK/stubbin/systemctl" <<'STUB'
#!/usr/bin/env bash
echo "SYSTEMCTL $*" >> "$SYSTEMCTL_LOG"
[ -z "${SYSTEMCTL_FAIL:-}" ] || { echo "Job for kubelet.service failed" >&2; exit 1; }
STUB
chmod +x "$WORK/stubbin/curl" "$WORK/stubbin/systemctl"
export INFO="$WORK/info.json" CURL_LOG="$WORK/curl.log" SYSTEMCTL_LOG="$WORK/systemctl.log" FETCH_CHAIN="$WORK/chainB.pem"

info_json() { # bundle files... -> cluster-info ConfigMap JSON on stdout
  local b64
  b64="$(cat "$@" | base64 | tr -d '\n')"
  jq -n --arg kc "$(printf 'clusters:\n- cluster:\n    certificate-authority-data: %s\n    server: https://x\n' "$b64")" '{data:{kubeconfig:$kc}}'
}

run() { # sets OUT, RC
  : > "$CURL_LOG"; : > "$SYSTEMCTL_LOG"
  RC=0
  OUT="$(PATH="$WORK/stubbin:$PATH" U7S_STATE_DIR="$SD" bash "$SCRIPT" 2>&1)" || RC=$?
}
reset_ca() { cp "$WORK/rootA.pem" "$SD/ca.pem"; }
has() { printf '%s\n' "$OUT" | drain_grep -qF -- "$1"; }
restarted() { [ -s "$SYSTEMCTL_LOG" ]; }
mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

# --- unchanged bundle ---------------------------------------------------------
reset_ca
info_json "$WORK/rootA.pem" > "$INFO"
before="$(cksum < "$SD/ca.pem")"
run
assert "an unchanged CA bundle is a no-op that exits 0 without restarting kubelet -- the hourly timer must not bounce kubelet every run" \
  "$([ "$RC" -eq 0 ] && has 'unchanged' && ! restarted && [ "$(cksum < "$SD/ca.pem")" = "$before" ] && echo 1 || echo 0)"

# --- overlapping bundle: old root + fresh root --------------------------------
reset_ca
info_json "$WORK/rootA.pem" "$WORK/rootB.pem" > "$INFO"
run
assert "a bundle that still contains the trusted root plus a successor is accepted, ca.pem now holds both and kubelet restarts once so its kubeconfig CA reloads" \
  "$([ "$RC" -eq 0 ] && [ "$(grep -c 'BEGIN CERTIFICATE' "$SD/ca.pem")" = 2 ] && [ "$(grep -c 'restart kubelet.service' "$SYSTEMCTL_LOG")" = 1 ] && [ "$(mode_of "$SD/ca.pem")" = 600 ] && echo 1 || echo 0)"
assert "the real fetch path verifies cluster-info against the current ca.pem and the lock-out probe against the NEW bundle (a different file) -- plumbing a wrong CA file would trust anything or lock the worker out" \
  "$([ "$(sed -n 1p "$CURL_LOG")" = "cacert=$SD/ca.pem url=https://cp.invalid:6443/api/v1/namespaces/kube-public/configmaps/cluster-info" ] && sed -n 2p "$CURL_LOG" | drain_grep -qE "^cacert=/var/tmp/u7s-ca-refresh\.[^ ]+/new\.pem url=https://cp\.invalid:6443/version\$" && echo 1 || echo 0)"

# --- cross-signed successor without the old root ------------------------------
reset_ca
info_json "$WORK/crossB.pem" "$WORK/rootB.pem" > "$INFO"
export PROBE_SKIP_VERIFY=1
run
assert "a bundle whose certs are CA certificates signed by the trusted root (cross-signed successor) chains to it and is accepted" \
  "$([ "$RC" -eq 0 ] && [ "$(grep -c 'BEGIN CERTIFICATE' "$SD/ca.pem")" = 2 ] && echo 1 || echo 0)"
unset PROBE_SKIP_VERIFY

# --- non-overlapping bundle ---------------------------------------------------
reset_ca
info_json "$WORK/rootX.pem" > "$INFO"
before="$(cksum < "$SD/ca.pem")"
run
assert "a bundle sharing nothing with the trusted one is rejected loudly and ca.pem stays byte-identical -- otherwise whoever answers cluster-info chooses this worker's trust (TOFU again)" \
  "$([ "$RC" -ne 0 ] && has 'refusing to trust' && ! restarted && [ "$(cksum < "$SD/ca.pem")" = "$before" ] && echo 1 || echo 0)"

reset_ca
info_json "$WORK/rootX.pem" "$WORK/rootB.pem" > "$INFO"
run
assert "a bundle of two foreign roots is rejected too" \
  "$([ "$RC" -ne 0 ] && has 'refusing to trust' && [ "$(cksum < "$SD/ca.pem")" = "$before" ] && echo 1 || echo 0)"

# --- leaf-only overlap --------------------------------------------------------
reset_ca
info_json "$WORK/leafA.pem" > "$INFO"
run
assert "a bundle whose only link to the trusted root is a non-CA leaf signed by it is rejected at the overlap check, not accepted -- any holder of one issued certificate could otherwise choose this worker's trust" \
  "$([ "$RC" -ne 0 ] && has 'refusing to trust' && ! restarted && [ "$(cksum < "$SD/ca.pem")" = "$before" ] && echo 1 || echo 0)"

reset_ca
info_json "$WORK/leafA.pem" "$WORK/rootX.pem" > "$INFO"
run
assert "a leaf plus a foreign root is rejected too: the leaf must not smuggle the foreign root in" \
  "$([ "$RC" -ne 0 ] && has 'refusing to trust' && [ "$(cksum < "$SD/ca.pem")" = "$before" ] && echo 1 || echo 0)"

reset_ca
info_json "$WORK/cnleaf.pem" > "$INFO"
run
assert "a non-CA leaf whose subject CN is the text CA:TRUE is rejected: only the basicConstraints extension may make a cert a CA, not any substring of its dump" \
  "$([ "$RC" -ne 0 ] && has 'refusing to trust' && ! restarted && [ "$(cksum < "$SD/ca.pem")" = "$before" ] && echo 1 || echo 0)"

# --- fetch failure ------------------------------------------------------------
reset_ca
FETCH_FAIL=1 run
assert "a failed cluster-info fetch exits nonzero, names the failure and writes nothing" \
  "$([ "$RC" -ne 0 ] && has 'could not fetch' && ! restarted && [ "$(cksum < "$SD/ca.pem")" = "$before" ] && [ "$(ls -A "$SD" | wc -l)" -eq 2 ] && echo 1 || echo 0)"

printf '%s' "$(cat "$WORK/rootX.pem")" > "$SD/ca.pem"
info_json "$WORK/rootA.pem" > "$INFO"
run
assert "the cluster-info fetch is verified against the worker's current ca.pem: a server that does not chain to it is refused (no TLS trust is taken from the response)" \
  "$([ "$RC" -ne 0 ] && has 'could not fetch' && has 'local issuer' && echo 1 || echo 0)"

# --- garbage CA data ----------------------------------------------------------
reset_ca
jq -n '{data:{kubeconfig:"clusters: []\n"}}' > "$INFO"
run
assert "a cluster-info with no CA data is rejected without touching ca.pem" \
  "$([ "$RC" -ne 0 ] && has 'no valid CA' && [ "$(cksum < "$SD/ca.pem")" = "$before" ] && echo 1 || echo 0)"

# --- lock-out guard -----------------------------------------------------------
reset_ca
info_json "$WORK/rootA.pem" "$WORK/rootB.pem" > "$INFO"
PROBE_CHAIN="$WORK/srvX.pem" run
assert "an overlapping bundle under which the apiserver's cert does not verify is refused: installing it would lock the worker out" \
  "$([ "$RC" -ne 0 ] && has 'lock this worker out' && ! restarted && [ "$(cksum < "$SD/ca.pem")" = "$before" ] && echo 1 || echo 0)"

# --- kubelet restart failure --------------------------------------------------
reset_ca
info_json "$WORK/rootA.pem" "$WORK/rootB.pem" > "$INFO"
SYSTEMCTL_FAIL=1 run
assert "a failed kubelet restart after the swap fails the unit loudly -- otherwise kubelet silently keeps the old CA and the timer reports success" \
  "$([ "$RC" -ne 0 ] && has "'systemctl restart kubelet.service' failed" && echo 1 || echo 0)"

# --- control plane refused ----------------------------------------------------
reset_ca
: > "$SD/ca.key"
run
assert "u7s-ca-refresh refuses on a control plane (local ca.key): its CA is owned by u7s-apiserver" \
  "$([ "$RC" -ne 0 ] && has 'joined worker' && echo 1 || echo 0)"
rm -f "$SD/ca.key"

# --- timer units --------------------------------------------------------------
UD="$WORK/units"; BD="$WORK/bin"
mkdir -p "$UD"
TIMER_RUNNER="$WORK/timer.sh"
{
  echo 'set -euo pipefail'
  awk '/^write_private\(\) \{$/,/^}$/' "$INSTALL"
  awk '/^install_ca_refresh_timer\(\) \{$/,/^}$/' "$INSTALL" | sed "s#/etc/systemd/system/#$UD/#"
  echo "BIN_DIR='$BD'"
  echo 'install_ca_refresh_timer'
} > "$TIMER_RUNNER"
RC=0
OUT="$(bash -s < "$TIMER_RUNNER" 2>&1)" || RC=$?
SVC="$UD/u7s-ca-refresh.service"; TMR="$UD/u7s-ca-refresh.timer"
assert "the timer installs even when install.sh is piped (no saved copy needed), as a oneshot running the tarball-shipped u7s-ca-refresh, so a failure shows as a failed unit instead of vanishing" \
  "$([ "$RC" -eq 0 ] && grep -qx 'Type=oneshot' "$SVC" && grep -qx "ExecStart=$BD/u7s-ca-refresh" "$SVC" && ! grep -q 'install.sh' "$SVC" && echo 1 || echo 0)"
assert "the timer fires hourly with jitter, survives reboots (Persistent) and is wanted by timers.target" \
  "$(grep -qx 'OnCalendar=hourly' "$TMR" && grep -qx 'Persistent=true' "$TMR" && grep -q '^RandomizedDelaySec=' "$TMR" && grep -qx 'WantedBy=timers.target' "$TMR" && echo 1 || echo 0)"
if command -v systemd-analyze >/dev/null 2>&1; then
  mkdir -p "$BD"; printf '#!/bin/sh\n' > "$BD/u7s-ca-refresh"; chmod +x "$BD/u7s-ca-refresh"
  VRC=0
  VOUT="$(systemd-analyze verify "$SVC" "$TMR" 2>&1)" || VRC=$?
  [ "$VRC" -eq 0 ] || printf 'systemd-analyze verify (rc=%s):\n%s\n' "$VRC" "$VOUT" >&2
  assert "systemd-analyze accepts the rendered timer and service" \
    "$([ "$VRC" -eq 0 ] && echo 1 || echo 0)"
fi

# --- wiring -------------------------------------------------------------------
SB="$WORK/stage"; mkdir -p "$SB"
{ awk '/^stage_binaries\(\) \{$/,/^}$/' "$INSTALL"; echo 'STAGE_DIR="$1"; BIN_DIR="$2"; stage_binaries u7s-ca-refresh'; } > "$WORK/stage.sh"
RC=0; OUT="$(bash "$WORK/stage.sh" "$SB" "$WORK/sbin" 2>&1)" || RC=$?
assert "a pinned tarball without u7s-ca-refresh fails the worker install loudly, naming the file and the minimum release, instead of leaving a timer that runs nothing" \
  "$([ "$RC" -ne 0 ] && has 'missing required binary: u7s-ca-refresh' && has 'newer than v0.4.7' && echo 1 || echo 0)"

assert "install.sh stages u7s-ca-refresh from the tarball on the worker path and installs the timer; no --refresh-ca mode or self-copy remains" \
  "$(grep -q '^  stage_binaries kubelet u7s-ca-refresh$' "$INSTALL" && grep -q '^  install_ca_refresh_timer || exit 1$' "$INSTALL" && grep -q 'restart u7s-ca-refresh.timer' "$INSTALL" && ! grep -qE 'refresh-ca|REFRESH_CA|u7s-install\.sh|refresh_worker_ca' "$INSTALL" && echo 1 || echo 0)"
for b in scripts/build-release-tarball.sh scripts/release-gate/build-arm64-tarball.sh scripts/release-gate/build-experiment-tarball.sh .github/actions/e2e-focus-run/action.yml; do
  assert "$b ships scripts/u7s-ca-refresh.sh as u7s-ca-refresh: a tarball without it makes a worker join fail at staging" \
    "$(grep -qE 'install -m 0755 .*scripts/u7s-ca-refresh\.sh.* "?[^ ]*/u7s-ca-refresh"$' "$DIR/../$b" && echo 1 || echo 0)"
done
assert "the script is executable in git so the unit can exec it" \
  "$([ -x "$SCRIPT" ] && echo 1 || echo 0)"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" -eq 0 ]
