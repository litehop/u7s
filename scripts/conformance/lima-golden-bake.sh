#!/usr/bin/env bash
# Bakes a stopped "lima-golden" template VM: the single source of VM state. It carries
# everything lima/kubelet.yaml's provision script installs (apt packages, kubelet, CNI
# plugins, crictl image pulls, sonobuoy) and a stamp of the pins that were installed
# (lima.yaml param U7S_PIN_STAMP). Slot VMs are clones of it (scripts/conformance/lima-start.sh,
# APFS copy-on-write) and install nothing; lima-start.sh refuses to clone or start a VM whose
# stamp differs from the current lima/kubelet.yaml pins.
#
# After changing a pin in lima/kubelet.yaml, rebake by hand (~9min), then recreate slot VMs
# (run-all.sh --reset --vm <VM> ...):
#   scripts/conformance/lima-golden-bake.sh --force
#
# Without --force: a Stopped golden whose stamp is current is a no-op; a stale one fails
# loud.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
LIMA_YAML="$DIR/../../lima/kubelet.yaml"
# shellcheck source=scripts/conformance/_lib.sh
source "$DIR/_lib.sh"
GOLDEN_NAME="lima-golden"
GOLDEN_DIR="${HOME}/.lima/${GOLDEN_NAME}"

FORCE=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --force) FORCE=1; shift ;;
    *) echo "Unknown argument: $1" >&2; exit 1 ;;
  esac
done

if ! command -v limactl &>/dev/null; then
  echo "error: limactl not found" >&2
  echo "  install: brew install lima" >&2
  exit 1
fi

if [ "$FORCE" -eq 1 ] && [ -d "$GOLDEN_DIR" ]; then
  echo "Deleting existing ${GOLDEN_NAME} (--force)..."
  limactl delete --force "$GOLDEN_NAME"
fi

# Instance directory, not `limactl list`, is the authoritative existence
# check -- mirrors lima-start.sh's own VM_DIR check (limactl list can
# transiently return empty output while lima is busy).
if [ -d "$GOLDEN_DIR" ]; then
  STATUS=$(limactl list --format '{{.Name}} {{.Status}}' 2>/dev/null | awk "/^${GOLDEN_NAME} / {print \$2}")
  if [ "$STATUS" = "Running" ]; then
    echo "${GOLDEN_NAME} is running; stopping it (golden sits idle between clones)..."
    limactl stop "$GOLDEN_NAME"
    STATUS=Stopped
  fi
  if [ "$STATUS" != "Stopped" ]; then
    echo "error: ${GOLDEN_NAME} exists but its status ('${STATUS:-unknown}') is neither Running nor Stopped." >&2
    echo "  Inspect manually (limactl list), or re-bake from scratch: $0 --force" >&2
    exit 1
  fi
  lima_assert_pin_stamp "$GOLDEN_NAME" "$LIMA_YAML"
  echo "${GOLDEN_NAME} already baked and stopped -- nothing to do."
  exit 0
fi

echo "Provisioning ${GOLDEN_NAME} from lima/kubelet.yaml (one-time, ~9min with the e2e-test-image pre-pull)..."

# kubelet.yaml's default kubelet-hostPort forward (10250) may already be
# bound by a live worker's own VM -- irrelevant once cloned (every clone
# overrides hostPort via `limactl clone --set`, see lima_clone_from_golden), so bake
# onto a dedicated out-of-band port instead of colliding with a live session.
BAKE_YAML=$(mktemp)
trap 'rm -f "$BAKE_YAML"' EXIT
sed 's/hostPort: 10250/hostPort: 19250/' "$LIMA_YAML" > "$BAKE_YAML"
printf '\nparam:\n  U7S_PIN_STAMP: "%s"\n' "$(lima_pin_stamp "$LIMA_YAML")" >> "$BAKE_YAML"

# The provision script's ~25 crictl image pulls can outlast lima's own 10m default
# boot-readiness timeout.
limactl start --tty=false --timeout 30m --name="$GOLDEN_NAME" "$BAKE_YAML"

echo "Stopping ${GOLDEN_NAME} (golden sits idle -- 0 CPU/RAM -- between clones)..."
limactl stop "$GOLDEN_NAME"

echo ""
echo "${GOLDEN_NAME} baked and stopped. scripts/conformance/lima-start.sh will clone it for new VMs."
