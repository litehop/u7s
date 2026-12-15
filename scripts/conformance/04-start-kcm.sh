#!/usr/bin/env bash
# Download and start kube-controller-manager inside the lima VM.
#
# Setup (download, cert conversion, kubeconfig rewrite) runs foreground so
# the script only returns after kcm is ready. Only the final launch — now a
# crash supervisor (kcm-supervisor.sh) wrapping the binary — is backgrounded.
#
# Part of the scripts/conformance/ orchestration sequence.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
KCM_LOG="/tmp/kcm.log"

_WORKDIR_OVERRIDE=""
_PORT_OVERRIDE=""
KCM_V=""
KCM_MODE=""
RUST_KCM_BINARY=""
SIGNING_DURATION="8760h"
DUAL_STACK=0
# shellcheck source=scripts/conformance/_lib.sh
source "$REPO/scripts/conformance/_lib.sh"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dual-stack) DUAL_STACK=1; shift ;;
    --vm) U7S_VM_NAME="$2"; shift 2 ;;
    --workdir) _WORKDIR_OVERRIDE="$2"; shift 2 ;;
    --port) _PORT_OVERRIDE="$2"; shift 2 ;;
    --kcm-v) KCM_V="$2"; shift 2 ;;
    --kcm-mode) KCM_MODE="$2"; shift 2 ;;
    --rust-kcm-binary) RUST_KCM_BINARY="$2"; shift 2 ;;
    --signing-duration) SIGNING_DURATION="$2"; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 1 ;;
  esac
done
PORT="${_PORT_OVERRIDE:-6443}"
KCM_CIDR_FLAGS="$(rig_kcm_cidr_flags "$DUAL_STACK")"
KCM_SERVICE_CIDR_FLAG="--service-cluster-ip-range=$(rig_effective_service_cidr "$DUAL_STACK")"

KCM_CONTROLLERS='*,bootstrap-signer-controller,token-cleaner-controller,-clusterrole-aggregation-controller,-service-cidr-controller'
# BEGIN kcm_controllers_for_mode
kcm_controllers_for_mode() {
  case "$1" in
    ""|R) ;;
    T)
      # shellcheck source=scripts/conformance/kcm-mode.sh
      source "$REPO/scripts/conformance/kcm-mode.sh"
      KCM_CONTROLLERS="$KCM_CONTROLLERS,$KCM_TRIM_EXCLUDE" ;;
    *) echo "error: --kcm-mode must be R or T, got '$1'" >&2; exit 1 ;;
  esac
}
# END kcm_controllers_for_mode
kcm_controllers_for_mode "$KCM_MODE"

# BEGIN kcm_ported
# stdin: the ported-controllers file. stdout: its names, comma-joined.
kcm_ported_names() { grep -v '^[[:space:]]*\(#\|$\)' | paste -sd, -; }
# $1 Go --controllers, $2 ported names (comma-joined). stdout: $1 with each ported name excluded.
kcm_controllers_without_ported() {
  local c=",$1," n
  # Go enables a controller on the first of "name" or "-name" it meets, so a ported name the
  # list enables explicitly must be removed, not just followed by "-name".
  for n in ${2//,/ }; do c="${c//,$n,/,}"; done
  c="${c#,}"; c="${c%,}"
  for n in ${2//,/ }; do c="$c,-$n"; done
  printf '%s' "$c"
}
# END kcm_ported
KCM_PORTED=""
if [ -n "$RUST_KCM_BINARY" ]; then
  KCM_PORTED="$(kcm_ported_names < "$REPO/scripts/conformance/kcm-ported-controllers.txt")"
  [ -n "$KCM_PORTED" ] || { echo "error: --rust-kcm-binary given but kcm-ported-controllers.txt names no controller" >&2; exit 1; }
  KCM_CONTROLLERS="$(kcm_controllers_without_ported "$KCM_CONTROLLERS" "$KCM_PORTED")"
fi

_VM="${U7S_VM_NAME:-lima-node}"
VM_NAME="$_VM"
if [ -n "$_WORKDIR_OVERRIDE" ]; then
  WORKDIR="$_WORKDIR_OVERRIDE"
else
  WORKDIR="$PWD/temp/u7s"
fi

echo "=== [04] Start kube-controller-manager (inside $VM_NAME) ==="

if ! command -v limactl &>/dev/null; then
  echo "error: limactl not found — install with: brew install lima" >&2
  exit 1
fi

# Kill any stale kube-controller-manager from a previous run. The real process
# is launched via an absolute cached-binary path (e.g.
# /home/.../kube-controller-manager-1.37.3-linux-arm64), so an anchored
# '^kube-controller-manager' pattern never matches — match the versioned
# binary basename instead (the trailing [0-9] also keeps this guard's own
# quoted pattern text below from matching itself).
limactl shell "$VM_NAME" bash -c \
  "if pgrep -f 'kube-controller-manager-[0-9]' >/dev/null 2>&1; then echo 'WARNING: kube-controller-manager already running — killing and restarting' >&2; pkill -f 'kube-controller-manager-[0-9]' 2>/dev/null || true; sleep 1; fi; pkill -f 'u7s-kcm-signing-syn[c]' 2>/dev/null || true; pkill -f '/tmp/u7s-kcm-rus[t]' 2>/dev/null || true"

# A Rust KCM left by an earlier run would still own its controllers; the kill above
# always runs so the two KCMs never both run a controller.
if [ -n "$RUST_KCM_BINARY" ]; then
  limactl copy "$RUST_KCM_BINARY" "${VM_NAME}:/tmp/u7s-kcm-rust"
fi

# Copy the crash supervisor onto the VM — it wraps the final binary launch
# below so a kcm panic gets restarted (bounded exponential backoff) instead
# of silently blacking out the control plane for the rest of an unattended
# run. See kcm-supervisor.sh for the backoff/circuit-breaker logic.
limactl copy "$REPO/scripts/conformance/kcm-supervisor.sh" "${VM_NAME}:/tmp/kcm-supervisor.sh"
limactl copy "$REPO/scripts/conformance/fetch-cached-binary.sh" "${VM_NAME}:/tmp/fetch-cached-binary.sh"
limactl copy "$REPO/scripts/conformance/kcm-wait-auth-cm.sh" "${VM_NAME}:/tmp/kcm-wait-auth-cm.sh"

# Run setup foreground (download, cert conversion, kubeconfig rewrite),
# then background only the final binary launch.
limactl shell "$VM_NAME" bash -s <<EOF
set -euo pipefail

# Raise the FD limit before launching kube-controller-manager below — see
# u7s-start.sh (host side) for why: sustained load exceeds a low default
# RLIMIT_NOFILE trivially, and KCM holds a long-lived watch per controller.
ulimit -n 65536 2>/dev/null || ulimit -n "\$(ulimit -Hn)" 2>/dev/null || true

WORKDIR="$WORKDIR"
# klog has no --utc flag, so kube-controller-manager renders whatever local time
# it inherits; force UTC here so kcm.log matches apiserver.log/scheduler.log.
export TZ=UTC
# Go runtime tuning for smaller RSS -- same lever class as kubelet's proven
# GOMEMLIMIT/GOGC/GOMAXPROCS fix, measured independently for KCM rather than
# assumed to transfer (see PR description for before/after numbers). Exported
# here rather than via a systemd Environment= drop-in (KCM has none) so
# kcm-supervisor.sh and the kube-controller-manager binary it execs both
# inherit it as ordinary child processes. GOMEMLIMIT is a soft cap: GC works
# harder as it's approached, it never OOM-kills, so this is safe to trial and
# fully reversible.
# Round-2: 200MiB->128MiB. Two tuned full-conformance samples measured
# KCM peak at 109.2MB/112.8MB (transient 115.48MB) -- 128MiB still clears
# that by 19-25MB while giving GC less headroom to coast on.
export GOMEMLIMIT=128MiB
export GOGC=50
export GOMAXPROCS=2
# Verbosity flag: when run-all.sh is invoked with --verbose it passes --kcm-v <N>,
# which becomes "--v=<N>" here to surface controller-decision logs (see run-all.sh
# for the level chosen and why).
KCM_V_FLAG="$([ -n "$KCM_V" ] && echo "--v=$KCM_V" || echo "")"
CACHE_DIR="\${KCM_CACHE_DIR:-\${HOME}/.cache/u7s/kcm}"
KCM_LOG="$KCM_LOG"

# Determine k8s version from kubectl inside the VM; fallback to 1.37.3.
DEFAULT_VERSION="1.37.3"
if command -v kubectl &>/dev/null; then
  DETECTED=\$(kubectl version --client -o json 2>/dev/null \
    | jq -r '.clientVersion.gitVersion' 2>/dev/null \
    | sed 's/^v//' || true)
  if [[ "\$DETECTED" =~ ^[0-9]+\.[0-9]+\.[0-9]+ ]]; then
    DEFAULT_VERSION="\$DETECTED"
  fi
fi
K8S_VERSION="\$DEFAULT_VERSION"

ARCH="\$(uname -m)"
case "\$ARCH" in
  x86_64)  ARCH="amd64" ;;
  aarch64|arm64) ARCH="arm64" ;;
  *) echo "error: unsupported architecture: \$ARCH" >&2; exit 1 ;;
esac

KCM_BINARY="\$CACHE_DIR/kube-controller-manager-\${K8S_VERSION}-linux-\${ARCH}"

for f in "\$WORKDIR/kcm-kubeconfig" "\$WORKDIR/ca.crt" "\$WORKDIR/intermediate-cert.pem" "\$WORKDIR/intermediate.key" "\$WORKDIR/ca-bundle.pem"; do
  if [ ! -f "\$f" ]; then
    echo "error: missing required file: \$f" >&2
    exit 1
  fi
done

mkdir -p "\$CACHE_DIR"
bash /tmp/fetch-cached-binary.sh "https://dl.k8s.io/release/v\${K8S_VERSION}/bin/linux/\${ARCH}/kube-controller-manager" "\$KCM_BINARY"

TMPDIR_KCM="\$(mktemp -d)"

# KCM reloads --cluster-signing-cert-file/--cluster-signing-key-file on inotify events, which
# a host-mounted workdir never delivers, so it would keep signing with an intermediate the
# apiserver has already replaced. Mirror the two files onto the VM's own filesystem (rename
# into place, as the apiserver does) and point KCM at the mirror.
SIGNING_DIR=/var/tmp/u7s-kcm-signing
mkdir -p "\$SIGNING_DIR"
chmod 700 "\$SIGNING_DIR"
SYNC_SIGNING=': u7s-kcm-signing-sync; for f in intermediate-cert.pem intermediate.key; do cmp -s "\$1/\$f" "\$2/\$f" || { install -m 600 "\$1/\$f" "\$2/\$f.tmp" && mv "\$2/\$f.tmp" "\$2/\$f"; }; done'
bash -c "\$SYNC_SIGNING" _ "\$WORKDIR" "\$SIGNING_DIR"
setsid bash -c "while :; do \$SYNC_SIGNING; sleep 2; done" _ "\$WORKDIR" "\$SIGNING_DIR" >/dev/null 2>&1 &

# The kubeconfig names its cert/key/CA files by absolute path under \$WORKDIR, so the
# address-rewritten copy below still reads the files the apiserver re-issues in place.
KUBECONFIG_FILE="\$WORKDIR/kcm-kubeconfig"
if grep -qE "https://127\." "\$KUBECONFIG_FILE" && grep -q "host.lima.internal" /etc/hosts 2>/dev/null; then
  sed "s|https://127\.[0-9]*\.[0-9]*\.[0-9]*:[0-9]*|https://host.lima.internal:${PORT}|g" "\$KUBECONFIG_FILE" > "\$TMPDIR_KCM/kubeconfig"
  KUBECONFIG_FILE="\$TMPDIR_KCM/kubeconfig"
fi

# Delegated authn/authz is fatal at KCM start until the apiserver has published
# kube-system/extension-apiserver-authentication; the supervisor's crash-burst
# breaker (5 crashes) could give up on that race, so wait here instead.
if command -v kubectl &>/dev/null; then
  source /tmp/kcm-wait-auth-cm.sh
  wait_for_auth_configmap "\$KUBECONFIG_FILE" || exit 1
fi

echo "Starting kube-controller-manager v\${K8S_VERSION} (under crash supervisor) ..."
SUPERVISOR_LOG="/tmp/kcm-supervisor.log"
chmod +x /tmp/kcm-supervisor.sh
# -clusterrole-aggregation-controller,
# and the deliberate absence of cloud-node-lifecycle-controller /
# node-route-controller / service-lb-controller from this exclusion list:
# see scripts/install.sh's u7s-kcm.service for why -- mirrored here so the
# conformance run exercises what ships.
# --authentication-kubeconfig/--authorization-kubeconfig delegate authn/authz to the
# apiserver (as install.sh does), so :10257/metrics needs a system:monitoring
# token; /healthz,/readyz,/livez stay open by default.
setsid bash /tmp/kcm-supervisor.sh "\$KCM_BINARY" "\$KCM_LOG" \\
  --kubeconfig="\$KUBECONFIG_FILE" \\
  --cluster-signing-cert-file="\$SIGNING_DIR/intermediate-cert.pem" \\
  --cluster-signing-key-file="\$SIGNING_DIR/intermediate.key" \\
  --cluster-signing-duration="${SIGNING_DURATION}" \\
  --root-ca-file="\$WORKDIR/ca-bundle.pem" \\
  --controllers='${KCM_CONTROLLERS}' \\
  $KCM_CIDR_FLAGS \\
  $KCM_SERVICE_CIDR_FLAG \\
  --allocate-node-cidrs=true \\
  --use-service-account-credentials=true \\
  --leader-elect=false \\
  --bind-address=127.0.0.1 \\
  --kube-api-content-type=application/json \\
  --authentication-kubeconfig="\$KUBECONFIG_FILE" \\
  --authorization-kubeconfig="\$KUBECONFIG_FILE" \\
  \$KCM_V_FLAG \\
  > "\$SUPERVISOR_LOG" 2>&1 &

echo "kube-controller-manager supervisor running (PID \$!, kcm log: \$KCM_LOG, supervisor log: \$SUPERVISOR_LOG)"

# The Rust KCM owns exactly the controllers excluded from the Go --controllers above.
# Own crash/marker files: the Go supervisor truncates the default ones at start.
if [ -n "$RUST_KCM_BINARY" ]; then
  chmod +x /tmp/u7s-kcm-rust
  KCM_CRASH_LOG=/tmp/u7s-kcm-crashes.log KCM_CRASH_MARKER=/tmp/u7s-kcm-crashed.marker \\
    setsid bash /tmp/kcm-supervisor.sh /tmp/u7s-kcm-rust /tmp/u7s-kcm.log \\
    --kubeconfig="\$KUBECONFIG_FILE" \\
    --root-ca-file="\$WORKDIR/ca-bundle.pem" \\
    --controllers='${KCM_PORTED}' \\
    --cluster-signing-cert-file="\$SIGNING_DIR/intermediate-cert.pem" \\
    --cluster-signing-key-file="\$SIGNING_DIR/intermediate.key" \\
    --cluster-signing-duration="${SIGNING_DURATION}" \\
    $KCM_CIDR_FLAGS \\
    $KCM_SERVICE_CIDR_FLAG \\
    --allocate-node-cidrs=true \\
    --use-service-account-credentials=true \\
    --secure-port=0 \\
    --bind-address=127.0.0.1 \\
    --authentication-kubeconfig="\$KUBECONFIG_FILE" \\
    --authorization-kubeconfig="\$KUBECONFIG_FILE" \\
    > /tmp/u7s-kcm-supervisor.log 2>&1 &
  echo "u7s-kcm supervisor running (PID \$!, log: /tmp/u7s-kcm.log) owning: ${KCM_PORTED}"
fi
EOF

echo "To tail: limactl shell $VM_NAME tail -f $KCM_LOG"
echo "Supervisor log (restarts/crashes): limactl shell $VM_NAME tail -f /tmp/kcm-supervisor.log"
