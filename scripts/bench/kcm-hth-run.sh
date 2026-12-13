#!/usr/bin/env bash
# One head-to-head KCM run on an install-mode stack that is already up (install-bringup.sh): switches
# to --mode R (the Go KCM as install.sh ships it) or H (the ported controllers in u7s-kcm, the rest in
# the Go KCM), turns THP off in the VM, and measures per process (Go KCM, u7s-kcm, apiserver) Pss_Anon,
# AnonHugePages, Pss_File, fd count and CPU (utime+stime), plus the apiserver requests of the KCM
# identities, in six cells. Every cell starts with a KCM restart and --settle seconds:
#   idle        60 s window
#   dep250      250-replica Deployment created, window ends --settle seconds after 250 pods exist
#   sts250      same with a Parallel StatefulSet
#   restart1/2  KCM restarted with a 100-pod Deployment present; CPU and requests cover start + settle
#   sts2000     2000-pod Parallel StatefulSet
# The node runs ~110 pods; the rest stay Pending, which the KCM side does not care about.
# Writes <out>/hth.json and <out>/run-meta.env. The cluster is left running.
#
# Mode U: the installed u7s-kcm alone (what install.sh ships); no mode switch, one process measured.
# Usage: scripts/bench/kcm-hth-run.sh --vm <name> --mode R|H|U --out <dir> [--workdir <dir>]
#          [--settle <secs>] [--rust-kcm-binary <u7s-kcm>]
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
VM=""; MODE=""; OUT=""; WORKDIR="$PWD/temp/u7s"; SETTLE=60; RUST_KCM_BINARY=""
while [ $# -gt 0 ]; do
  case "$1" in
    --vm) VM="$2"; shift 2 ;;
    --mode) MODE="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --workdir) WORKDIR="$2"; shift 2 ;;
    --settle) SETTLE="$2"; shift 2 ;;
    --rust-kcm-binary) RUST_KCM_BINARY="$2"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ -n "$VM" ] && [ -n "$OUT" ] || { echo "usage: $0 --vm <name> --mode R|H --out <dir>" >&2; exit 2; }
case "$MODE" in
  R) ;;
  U) ;;
  H) [ -x "$RUST_KCM_BINARY" ] || { echo "mode H needs --rust-kcm-binary <executable u7s-kcm>" >&2; exit 2; } ;;
  *) echo "--mode must be R or H, got '$MODE'" >&2; exit 2 ;;
esac

# shellcheck source=scripts/bench/kcm-hth-lib.sh
. "$HERE/kcm-hth-lib.sh"
# shellcheck source=scripts/release-gate/capacity-lib.sh
. "$ROOT/scripts/release-gate/capacity-lib.sh"

KUBECONFIG_PATH="$WORKDIR/kubeconfig"
k() { kubectl --kubeconfig "$KUBECONFIG_PATH" "$@"; }
vsh() { limactl shell "$VM" sudo "$@"; }
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

sha="$(git -C "$ROOT" rev-parse HEAD)"
dirty=0; [ -z "$(git -C "$ROOT" status --porcelain --untracked-files=no)" ] || dirty=1
cap_write_run_meta "$OUT" "$sha" "$dirty" "$(date -u +%Y-%m-%d)" "$(git -C "$ROOT" describe --tags --always)"
if [ "$dirty" = 1 ]; then
  git -C "$ROOT" diff --stat HEAD > "$OUT/git-diff.stat"
  printf 'git_diff_sha256=%s\n' "$(git -C "$ROOT" diff HEAD | shasum -a 256 | cut -d' ' -f1)" >> "$OUT/run-meta.env"
fi

echo "kcm-hth: mode $MODE on $VM"
echo never | limactl shell "$VM" sudo tee /sys/kernel/mm/transparent_hugepage/enabled >/dev/null
thp="$(vsh cat /sys/kernel/mm/transparent_hugepage/enabled | tr -d '\r')"
kcm_thp_is_off "$thp" || { echo "kcm-hth: THP is not off: $thp" >&2; exit 1; }

if [ "$MODE" = U ]; then
  flag="$(vsh systemctl show -p ExecStart --value u7s-kcm.service | grep -oE -- '--controllers=[^ ;]+' | sed -n 1p)"
else
  flag="$("$ROOT/scripts/conformance/kcm-mode.sh" --vm "$VM" --mode R)"
fi
[ -n "$flag" ] || { echo "kcm-hth: could not read the effective --controllers of u7s-kcm" >&2; exit 1; }
rust_flag=""; ROLES="go apiserver"; UNITS="u7s-kcm.service"
if [ "$MODE" = U ]; then
  ROLES="rust apiserver"
elif [ "$MODE" = H ]; then
  vsh "$ROOT/scripts/conformance/install-rust-kcm.sh" --binary "$RUST_KCM_BINARY" --admin-kubeconfig /var/lib/u7s/kubeconfig
  flag="$(vsh systemctl show -p ExecStart --value u7s-kcm.service | grep -oE -- '--controllers=[^ ;]+' | sed -n 1p)"
  rust_flag="$(vsh systemctl show -p ExecStart --value u7s-kcm-rust.service | grep -oE -- '--controllers=[^ ;]+' | sed -n 1p)"
  case "$flag" in *-endpoints-controller*) ;; *) echo "kcm-hth: mode H but the Go KCM still owns the ported controllers: $flag" >&2; exit 1 ;; esac
  vsh systemctl is-active --quiet u7s-kcm-rust.service || { echo "kcm-hth: mode H but u7s-kcm-rust is not active" >&2; exit 1; }
  ROLES="go rust apiserver"; UNITS="u7s-kcm.service u7s-kcm-rust.service"
else
  case "$flag" in *-horizontal-pod-autoscaler-controller*) echo "kcm-hth: mode R but the running KCM excludes HPA: $flag" >&2; exit 1 ;; esac
fi
k wait --for=condition=Ready "node/$VM" --timeout=300s >/dev/null

restart_kcm() {
  local u
  # shellcheck disable=SC2086
  vsh systemctl restart $UNITS
  for u in $UNITS; do
    vsh systemctl is-active --quiet "$u" || { echo "kcm-hth: $u not active after restart" >&2; return 1; }
  done
}

SAMPLES=()
snap() { SAMPLES+=("$(kcm_snapshot "$VM" "$ROLES")"); }
samples_json() { printf '%s\n' "${SAMPLES[@]}" | jq -s -c .; }

# $1 sample count, $2 interval secs: take samples until the count is reached.
sample_n() { local i; for i in $(seq "$1"); do snap; [ "$i" = "$1" ] || sleep "$2"; done; }

CELLS='{}'; CREATED_S=""
# $1 cell name, $2 final sample count, $3 baseline snapshot JSON, $4 requests before, $5 start epoch
finish_cell() {
  local after cell
  after="$(kcm_request_snapshot "$KUBECONFIG_PATH")"
  cell="$(kcm_cell_json "$(samples_json)" "$2" "$3" "$4" "$after" "$(( $(date +%s) - $5 ))")"
  CELLS="$(jq -c --arg n "$1" --argjson c "$cell" --argjson cs "${CREATED_S:-null}" '.[$n] = ($c + {created_s: $cs})' <<<"$CELLS")"
  echo "kcm-hth: cell $1: $(jq -c '{window_s, kcm_anon: ([.procs.go.pss_anon_mib, (.procs.rust.pss_anon_mib // 0)] | add), cpu_s: ([.procs.go.cpu_s, (.procs.rust.cpu_s // 0)] | add), req_per_s: .requests.per_s}' <<<"$cell")"
}

# $1 kind (deployment|statefulset), $2 name, $3 target count: waits until the controller reports that
# many pods created.
wait_created() {
  local n="" i
  for i in $(seq 1 300); do
    n="$(k -n default get "$1" "$2" -o jsonpath='{.status.replicas}' 2>/dev/null || true)"
    [ "${n:-0}" -ge "$3" ] && return 0
    snap
    sleep 2
  done
  echo "kcm-hth: $1/$2 has ${n:-0}/$3 pods after ~600s" >&2
  return 1
}

# $1 label value (app=...): waits until no pod carries it.
wait_no_pods() {
  local n i
  for i in $(seq 1 450); do
    n="$(k -n default get pods -l "app=$1" -o name 2>/dev/null | wc -l | tr -d ' ')"
    [ "$n" = 0 ] && return 0
    sleep 2
  done
  echo "kcm-hth: $n pods with app=$1 left after 900s" >&2
  return 1
}

# $1 cell name, $2 kind, $3 workload name, $4 replicas, $5 manifest function
burst_cell() {
  local rb b t0
  restart_kcm; sleep "$SETTLE"
  SAMPLES=(); snap; b="${SAMPLES[0]}"
  rb="$(kcm_request_snapshot "$KUBECONFIG_PATH")"; t0="$(date +%s)"
  "$5" "$4" | k apply -f - >/dev/null
  wait_created "$2" "$3" "$4"; CREATED_S=$(( $(date +%s) - t0 ))
  sleep "$SETTLE"
  sample_n 3 10
  finish_cell "$1" 3 "$b" "$rb" "$t0"
  k -n default delete "$2" "$3" --wait=true --timeout=900s >/dev/null
  wait_no_pods "$3"
}

echo "kcm-hth: idle"
restart_kcm; sleep "$SETTLE"
SAMPLES=(); snap; b="${SAMPLES[0]}"
rb="$(kcm_request_snapshot "$KUBECONFIG_PATH")"; t0="$(date +%s)"
sample_n 7 10
CREATED_S=""; finish_cell idle 3 "$b" "$rb" "$t0"

echo "kcm-hth: 250-pod Deployment"
burst_cell dep250 deployment kcm-hth-dep 250 kcm_dep_manifest
echo "kcm-hth: 250-pod StatefulSet"
burst_cell sts250 statefulset kcm-hth-sts 250 kcm_sts_manifest

echo "kcm-hth: restart with 100 pods present"
kcm_dep_manifest 100 | k apply -f - >/dev/null
wait_created deployment kcm-hth-dep 100
for r in 1 2; do
  rb="$(kcm_request_snapshot "$KUBECONFIG_PATH")"; t0="$(date +%s)"
  restart_kcm; sleep "$SETTLE"
  SAMPLES=(); sample_n 3 10
  CREATED_S=""; finish_cell "restart$r" 3 '{}' "$rb" "$t0"
done
k -n default delete deployment kcm-hth-dep --wait=true --timeout=900s >/dev/null
wait_no_pods kcm-hth-dep

echo "kcm-hth: 2000-pod StatefulSet"
burst_cell sts2000 statefulset kcm-hth-sts 2000 kcm_sts_manifest

missing="$(kcm_missing_cells "$CELLS")" || { echo "kcm-hth: cells missing from the run: $missing" >&2; exit 1; }
restarts="$(vsh systemctl show -p NRestarts --value u7s-kcm.service | tr -d '[:space:]')"
vm_json="$(limactl shell "$VM" bash -c 'echo "$(uname -r) $(nproc) $(awk "/^MemTotal:/ {print \$2}" /proc/meminfo) $(uname -m)"' \
  | jq -R -c 'split(" ") | {name: "'"$VM"'", kernel: .[0], vcpus: (.[1] | tonumber), mem_total_kb: (.[2] | tonumber), arch: .[3]}')"
host_json="$(jq -n -c --arg os "$(uname -sr)" --argjson ncpu "$(sysctl -n hw.ncpu 2>/dev/null || nproc)" '{os: $os, ncpu: $ncpu}')"
jq -n --argjson v "$KCM_HTH_SCHEMA_VERSION" --arg mode "$MODE" --arg flag "$flag" --arg rflag "$rust_flag" --arg thp "$thp" \
  --arg sha "$sha" --argjson dirty "$([ "$dirty" = 1 ] && echo true || echo false)" --arg date "$(date -u +%Y-%m-%d)" \
  --argjson restarts "${restarts:-0}" --argjson vm "$vm_json" --argjson host "$host_json" --argjson cells "$CELLS" \
  '{schema_version: $v, kcm_mode: $mode, kcm_controllers: $flag, rust_controllers: $rflag, thp: $thp, kcm_restarts_after_cells: $restarts,
    git_sha: $sha, git_dirty: $dirty, date: $date, vm: $vm, host: $host, cells: $cells}' > "$OUT/hth.json"
echo "kcm-hth: wrote $OUT/hth.json (mode $MODE)"
