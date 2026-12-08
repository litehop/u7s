#!/usr/bin/env bash
# Release gate: does u7s survive a pod burst on a 1 GiB / 1 vCPU node?
#
# Per run: fresh Lima VM from scripts/release-gate/u7s-vps-1g.yaml (arm64, 1 vCPU,
# 1 GiB, no swap) -> zero-argument install.sh from an arm64 tarball built from this
# checkout -> WordPress+MariaDB -> 20-pod burst -> N-pod burst (--burst-pods, default 20) -> webhook-smoke.sh,
# sampling MemAvailable, per-process PSS/RSS, OOM kills and node Ready throughout.
#
# PASS iff all of (operator-approved criteria; every run must pass):
#   (a) no OOM kill of any control-plane host process or kube-system pod
#   (b) the node stays Ready throughout
#   (c) each burst completes within 5 minutes (hard-killed and recorded as timeout at 10)
#   (d) after the burst settles, the WordPress page still responds and a marker row written to
#       MariaDB before the bursts is still readable (a recreated emptyDir DB must not pass)
#   (e) scripts/e2e-workload/webhook-smoke.sh passes on the shipped-install VM
# Exit codes: see "Release-gate exit codes" in docs/dev-setup.md (3 = not enough valid runs).
#
# INVALID: a run during which the host was not quiet is neither PASS nor FAIL, whatever its
# verdict (validity never depends on the outcome; reasons land in contention.txt). Quiet
# means no other Lima VM running and host CPU idle >= 70% over 30 s (the floor drops by the gate
# VM's own vCPU share once it runs), checked before the VM is created and then every ~60 s, plus
# an in-guest CPU calibration at the idle boundary before the first burst (median > 1.5x the
# pre-install baseline of the same VM; never sampled after a burst, and with fewer than 3
# samples it is unmeasured and judges nothing). A harness error (marker write failing before the
# bursts) is INVALID too. INVALID runs are repeated (up to MAX_INVALID_RUNS, default 3, after
# RG_RETRY_WAIT_SECS, default 300) and never counted.
#
# RG_ALLOW_CONTENDED=1 (lima, used by capacity-benchmark.sh --allow-contended) skips the pre-flight
# refusal; the run is still judged INVALID, so it never counts toward the gate.
#
# A/B runs (comparing builds or mitigations) must use the in-VM sampler (vm-sampler.sh) only. Off-VM
# observers (limactl shell streams) cost ~79 MiB MemAvailable on 1 GiB, die at the first burst,
# and attach unevenly across arms; do not attach any to a measured run.
#
# --backend gcp --release <tag> is the RELEASE-AUTHORITATIVE run: a real dedicated-core (1 dedicated vCPU, 1 GiB; kubelet allocatable cpu=1; more generous than a typical shared 1-vCPU VPS, so a PASS is slightly optimistic for shared hosts)
# Spot custom N1 (n1-custom-1-1024: x86_64, no swap) on GCP (docs/dev-setup.md, "GCP test VPSes"), installing
# <tag> from the mirror https://u7s.dekiru.tech/<tag>/install.sh; nothing is built locally. The
# phases, collectors and verdict are the same as on Lima (lib.sh); the Lima arm64 run is an
# advisory pre-check. Contention mapping: on GCP the guest is the host, so the Lima host-side
# checks (host idle CPU, other VMs) are replaced by in-guest steal time over the idle window
# (> RG_STEAL_MAX_PCT, 10%) plus the same in-guest calibration; either makes the run
# INVALID. A non-pass on an instance Google reclaimed (Spot preemption) is PREEMPTED, counted
# apart from FAIL and INVALID and, like INVALID, never a valid run. Exit 3 covers both.
# A leaked VPS (<out>/leaked-vps.txt) turns a PASS into exit 4.
#
# Usage: burst-gate.sh [--backend lima|gcp] [--boot-disk-type TYPE] [--release TAG | --tarball PATH [--install-only]] [--confirm] [--burst-pods N] [--runs N] [--ramp LIST] [--probe-kill SECS] [--capture] [--keep] [--memory GiB] [--overload-pods N --overload-mib M [--no-workload] [--overload-window-secs SECS]] [--zram-mib N] [--coredns-requests]
#                      [--burst-cap SECS] [--wedge-secs SECS] [--wedge-stall-secs SECS] [--tarball-dir DIR] [--out DIR]
#   --runs N          number of independent fresh-VM runs (default 3)
#   --burst-pods N    size of the large burst (default 20); the verdict names it
#   --confirm         release-gate mode, run on a QUIET host (~1 h): --runs (default 3) full runs at
#                     20 pods. Reports the gated no-swap burst size or FAIL.
#   --all-runs        keep running after a valid FAIL (diagnostics). By default the gate stops at the
#                     first valid FAIL, since every run must pass and the verdict can no longer change
#   --keep            do not delete the VMs afterwards
#   --memory GiB      override the template's VM memory (applies from boot, so it can break the install)
#   --overload-pods N --overload-mib M
#                     overload measurement instead of the bursts: after WordPress is up, scale a
#                     Deployment of N BestEffort pods (oom_score_adj 1000, so killable) that each
#                     hold M MiB of anonymous memory. The metric is recovery: seconds from the scale
#                     to node Ready + API /readyz + WordPress 200/301/302, held 120 s with no gap
#                     above 15 s between probes (a frozen node is not "held"), plus the final pod
#                     state and OOM victims by oom_score_adj; not a PASS criterion (exit 0 iff
#                     recovered within the window)
#                     Pods are BestEffort with restartPolicy Always: an OOM-killed pod restarts
#                     (restartCount grows) and re-allocates, so the overload is sustained, not a
#                     one-shot spike. Resident per pod is at least M MiB; the ash $(head|tr)
#                     allocator may transiently peak above M while building the variable (not
#                     measured), so size N x M with that headroom in mind.
#   --no-workload     overload run without WordPress/MariaDB (headroom dose-response); recovery then
#                     means node Ready + /readyz
#   --overload-window-secs SECS  give up on recovery SECS after the overload starts (default 600:
#                     the 120 s hold must fit inside the window, so recovery must START by
#                     SECS-120 = 480 s; the old 420 left 300 s, too short for the 380 s freezes
#                     seen on Lima)
#   --coredns-requests experiment: set CoreDNS cpu/memory requests after install
#   --zram-mib N      experiment: give the VM an N MiB zram swap device before install
#   --capture         also run vm-capture.sh (PSI/CPU/refault diagnostics; its kubectl probes
#                     cost memory, so off by default)
#   --ramp LIST       one install, then bursts of each size in LIST (e.g. 30,40,50,60,70),
#                     scaling down and settling between sizes, stopping at the first failure.
#                     Prints the largest passing size as an approximate candidate N (single VM,
#                     state carryover). Criteria (a)-(d) per size; implies --runs 1.
#   --probe-kill SECS ramp-mode hard-kill per burst (default 180; deliberately
#                     tighter than the 300 s criterion (c) cap so probes fail fast)
#   --burst-cap SECS  criterion (c) cap (default 300)
#   --wedge-secs SECS abort a burst, collect evidence and end the attempt as FAIL when, during a burst,
#                     the node has been not Ready / the API unreachable for SECS, or the Ready-pod
#                     count is unchanged (default 60; 0 disables all wedge signals)
#   --wedge-stall-secs SECS  Ready-pod count unchanged for SECS, counted only once the burst has run
#                     --burst-cap seconds (a burst that stalls and still finishes inside the cap
#                     passes (c), so it is never aborted); default 120, 0 disables
#   --tarball-dir DIR reuse the output of build-arm64-tarball.sh instead of rebuilding
#   --out DIR         results directory (default: ./temp/release-gate/<timestamp>)
#   --backend B       lima (default; local arm64 VM) or gcp (needs --release; rejects --memory and
#                     --tarball-dir)
#   --boot-disk-type T gcp only: VM boot disk type (default pd-balanced, SSD-class; pd-standard
#                     is HDD-class and wedges under the burst). Recorded in backend.txt and the verdict.
#   --release TAG     gcp only: mirror release to install, e.g. v0.4.1-snapshot.1
#   --tarball PATH    gcp only, EXPERIMENT mode, exclusive with --release and --confirm: install an
#                     unpublished x86_64 tarball built by build-experiment-tarball.sh (its
#                     install.sh and .source file must sit beside it) with install.sh --tarball.
#                     The output dir, run dirs, verdicts, summaries and backend.txt all say
#                     EXPERIMENT plus the source ref/sha, and the run is never release-authoritative.
#   --install-only    experiment only: stop after install + node Ready (no WordPress, no bursts)
# Requires: lima: limactl (vz), cargo-zigbuild + zig (unless --tarball-dir); gcp: the u7s-gcp
# gcloud configuration and scripts/gcp/setup.sh run once. Both: network access.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
COREDNS_REQ=0; ZRAM_MIB=0; CAPTURE=0; RAMP=""; PROBE_KILL_SECS=180
BURST_PODS=20; CONFIRM=0; CONFIRM_SIZES="20"
RUNS=3; KEEP=0; MEMORY=""; TARBALL_DIR=""; OUT=""
OVERLOAD_PODS=0; OVERLOAD_MIB=0; NO_WORKLOAD=0; OVERLOAD_WINDOW_SECS=600
BURST_CAP_SECS=300; WEDGE_SECS=60; WEDGE_STALL_SECS=120; ALL_RUNS=0
BACKEND=lima; RELEASE=""; EXP_TARBALL=""; INSTALL_ONLY=0; EXP_TAG=""; BOOT_DISK_TYPE=""
RUN_WALL_SECS="${RG_RUN_WALL_SECS:-3300}"
MAX_INVALID_RUNS="${MAX_INVALID_RUNS:-3}"
RG_RETRY_WAIT_SECS="${RG_RETRY_WAIT_SECS:-300}"
QUIET_RECHECK_SECS="${QUIET_RECHECK_SECS:-30}"

while [ $# -gt 0 ]; do
  case "$1" in
    --runs) RUNS="$2"; shift 2 ;;
    --keep) KEEP=1; shift ;;
    --all-runs) ALL_RUNS=1; shift ;;
    --coredns-requests) COREDNS_REQ=1; shift ;;
    --zram-mib) ZRAM_MIB="$2"; shift 2 ;;
    --capture) CAPTURE=1; shift ;;
    --ramp) RAMP="$2"; shift 2 ;;
    --burst-pods) BURST_PODS="$2"; shift 2 ;;
    --confirm) CONFIRM=1; shift ;;
    --probe-kill) PROBE_KILL_SECS="$2"; shift 2 ;;
    --memory) MEMORY="$2"; shift 2 ;;
    --overload-pods) OVERLOAD_PODS="$2"; shift 2 ;;
    --overload-mib) OVERLOAD_MIB="$2"; shift 2 ;;
    --no-workload) NO_WORKLOAD=1; shift ;;
    --overload-window-secs) OVERLOAD_WINDOW_SECS="$2"; shift 2 ;;
    --burst-cap) BURST_CAP_SECS="$2"; shift 2 ;;
    --wedge-secs) WEDGE_SECS="$2"; shift 2 ;;
    --wedge-stall-secs) WEDGE_STALL_SECS="$2"; shift 2 ;;
    --tarball-dir) TARBALL_DIR="$2"; shift 2 ;;
    --backend) BACKEND="$2"; shift 2 ;;
    --boot-disk-type) BOOT_DISK_TYPE="$2"; shift 2 ;;
    --release) RELEASE="$2"; shift 2 ;;
    --tarball) EXP_TARBALL="$2"; shift 2 ;;
    --install-only) INSTALL_ONLY=1; shift ;;
    --out) OUT="$2"; shift 2 ;;
    -h|--help) sed -n '2,/^set -uo/p' "${BASH_SOURCE[0]}" | sed '$d'; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
export BURST_CAP_SECS
case "$WEDGE_SECS" in
  ''|*[!0-9]*) echo "--wedge-secs must be a non-negative integer (seconds; 0 disables), got '$WEDGE_SECS'" >&2; exit 2 ;;
esac
case "$WEDGE_STALL_SECS" in
  ''|*[!0-9]*) echo "--wedge-stall-secs must be a non-negative integer (seconds; 0 disables), got '$WEDGE_STALL_SECS'" >&2; exit 2 ;;
esac
case "$ZRAM_MIB" in
  ''|*[!0-9]*) echo "--zram-mib must be a non-negative integer (MiB), got '$ZRAM_MIB'" >&2; exit 2 ;;
esac
case "$RUNS" in
  ''|*[!0-9]*) echo "--runs must be a positive integer, got '$RUNS'" >&2; exit 2 ;;
esac
[ "$RUNS" -ge 1 ] || { echo "--runs must be a positive integer, got '$RUNS'" >&2; exit 2; }

# shellcheck source=lib.sh
. "$HERE/lib.sh"
# shellcheck source=backend.sh
. "$HERE/backend.sh"

exp_err="$(rg_experiment_args_error "$BACKEND" "$RELEASE" "$EXP_TARBALL" "$CONFIRM" "$INSTALL_ONLY")"
[ -z "$exp_err" ] || { echo "$exp_err" >&2; exit 2; }
if [ -n "$EXP_TARBALL" ]; then
  [ -f "$EXP_TARBALL" ] && [ -f "$EXP_TARBALL.source" ] && [ -f "$(dirname "$EXP_TARBALL")/install.sh" ] \
    || { echo "--tarball needs the output of build-experiment-tarball.sh (tarball, <tarball>.source and install.sh side by side): $EXP_TARBALL" >&2; exit 2; }
  EXP_TAG="$(rg_experiment_tag "$EXP_TARBALL.source")" \
    || { echo "$EXP_TARBALL.source does not name a ref and a full sha" >&2; exit 2; }
fi

case "$BACKEND" in
  lima)
    [ -z "$RELEASE" ] || { echo "--release is only for --backend gcp (lima builds the tarball from this checkout)" >&2; exit 2; }
    [ -z "$BOOT_DISK_TYPE" ] || { echo "--boot-disk-type is only for --backend gcp (the lima VM disk is fixed)" >&2; exit 2; } ;;
  gcp)
    [ -n "$EXP_TARBALL" ] || [[ "$RELEASE" =~ ^v[0-9][0-9A-Za-z._-]*$ ]] || { echo "--backend gcp needs --release <tag> (e.g. v0.4.1-snapshot.1), got '$RELEASE'" >&2; exit 2; }
    [ -z "$MEMORY" ] || { echo "--memory is not supported with --backend gcp (the gate VM is fixed at 1 GiB)" >&2; exit 2; }
    [ -z "$TARBALL_DIR" ] || { echo "--tarball-dir is not supported with --backend gcp (the release is installed from the mirror)" >&2; exit 2; }
    # shellcheck source=../gcp/lib.sh
    . "$ROOT/scripts/gcp/lib.sh"
    BOOT_DISK_TYPE="${BOOT_DISK_TYPE:-pd-balanced}"
    export U7S_GCP_BOOT_DISK_TYPE="$BOOT_DISK_TYPE"
    gcp_require_config
    GCP_PROJECT="$(gcloud config get-value project 2>/dev/null)" ;;
  *) echo "--backend must be lima or gcp, got '$BACKEND'" >&2; exit 2 ;;
esac

case "$PROBE_KILL_SECS" in
  ''|*[!0-9]*|0) echo "--probe-kill must be a positive integer (seconds), got '$PROBE_KILL_SECS'" >&2; exit 2 ;;
esac
case "$BURST_PODS" in
  ''|*[!0-9]*|0) echo "--burst-pods must be a positive integer, got '$BURST_PODS'" >&2; exit 2 ;;
esac
if [ "$CONFIRM" = 1 ] && [ -n "$RAMP" ]; then echo "--confirm and --ramp are mutually exclusive" >&2; exit 2; fi
ov_err="$(rg_overload_args_error "$OVERLOAD_PODS" "$OVERLOAD_MIB" "$NO_WORKLOAD" "$RAMP" "$CONFIRM" "$OVERLOAD_WINDOW_SECS")"
[ -z "$ov_err" ] || { echo "$ov_err" >&2; exit 2; }
if [ -n "$RAMP" ]; then
  RAMP_SIZES="$(rg_parse_ramp "$RAMP")" \
    || { echo "--ramp must be strictly increasing positive integers like 30,40,50, got '$RAMP'" >&2; exit 2; }
  RUNS=1
fi

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
OUT_PREFIX=""; RUN_PREFIX=run
[ -z "$EXP_TAG" ] || { OUT_PREFIX="EXPERIMENT-"; RUN_PREFIX=EXPERIMENT-run; }
OUT="${OUT:-$PWD/temp/release-gate/$OUT_PREFIX$STAMP}"
mkdir -p "$OUT"
[ -z "$EXP_TAG" ] || echo "$EXP_TAG" > "$OUT/EXPERIMENT.txt"
VMS=""
EVIDENCE_COPY_SECS="${RG_EVIDENCE_COPY_SECS:-120}"
# A run killed from outside (host cap, ^C, SIGTERM) leaves its results only in the guest; pull
# them before the VM is deleted. Bounded: a wedged guest may never answer the copy.
PENDING_VM=""; PENDING_OUT=""
pull_pending_evidence() {
  local cp wd
  [ -n "$PENDING_VM" ] || return 0
  echo "run interrupted: pulling /var/tmp/rg/out from $PENDING_VM (up to ${EVIDENCE_COPY_SECS}s)" >&2
  vm_copy_from "$PENDING_VM" /var/tmp/rg/out "$PENDING_OUT" 2>/dev/null & cp=$!
  ( rg_watchdog_sleep "$EVIDENCE_COPY_SECS"; rg_kill_tree "$cp" ) & wd=$!
  wait "$cp" 2>/dev/null || echo "warning: evidence copy from $PENDING_VM failed or timed out" >&2
  kill "$wd" 2>/dev/null
  [ ! -d "$PENDING_OUT" ] || rg_fill_tally "$PENDING_OUT/results.env" "$PENDING_OUT/node-ready.log"
  PENDING_VM=""
}
cleanup() {
  pull_pending_evidence
  [ -z "${RUN_OUT:-}" ] || touch "$RUN_OUT/quiet.stop"
  # The ssh/limactl client sits below the backgrounded shell function, so kill whole trees.
  local jobpids; jobpids="$(jobs -p | tr '\n' ' ')"
  [ -z "${jobpids// /}" ] || rg_kill_tree "$jobpids"
  [ "$KEEP" = 1 ] && return
  local vm
  for vm in $VMS; do vm_delete "$vm"; done
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [ "$BACKEND" = lima ] && [ -z "$TARBALL_DIR" ]; then
  TARBALL_DIR="$OUT/dist"
  "$HERE/build-arm64-tarball.sh" "$TARBALL_DIR" || { echo "tarball build failed" >&2; exit 2; }
fi

# --confirm: full gate (--runs, default 3) at each size in CONFIRM_SIZES, largest first, stopping
# at the first size where every run passes. The passing size is the gated no-swap burst ceiling.
if [ "$CONFIRM" = 1 ]; then
  confirm_leak_report() {
    cat "$OUT"/burst-*/leaked-vps.txt > "$OUT/leaked-vps.txt" 2>/dev/null
    [ -s "$OUT/leaked-vps.txt" ] || return 1
    echo "WARNING: VPSes may still be running and billing:"; cat "$OUT/leaked-vps.txt"
  }
  tried=()
  for size in $CONFIRM_SIZES; do
    rg_confirm_sub_args "$size"
    sub_rc=0
    "$0" "${SUB_ARGS[@]}" >&2 || sub_rc=$?
    [ "$sub_rc" != 2 ] || { echo "CONFIRM: sub-run at $size pods hit a setup error (exit 2), aborting: not a verdict" >&2; confirm_leak_report; exit 2; }
    n_passed="$(cat "$OUT/burst-$size/passed" 2>/dev/null || echo 0)"
    n_valid="$(cat "$OUT/burst-$size/valid" 2>/dev/null || echo 0)"
    tried+=("$size:$n_passed:$n_valid:$RUNS")
    [ "$n_passed" = "$RUNS" ] && break
    [ "$n_passed" = "$n_valid" ] && break
  done
  rg_confirm_verdict "${tried[@]}"; rc=$?
  if confirm_leak_report; then
    [ "$rc" != 0 ] || { rc=4; echo "CONFIRM: PASS but LEAKED VPS: exit 4"; }
  fi
  exit "$rc"
fi

STAGE="$OUT/stage"
mkdir -p "$STAGE/wordpress"
if [ "$BACKEND" = lima ]; then
  cp "$TARBALL_DIR"/u7s-gate-*.tar.gz "$TARBALL_DIR"/u7s-gate-*.tar.gz.sha256 "$TARBALL_DIR/install.sh" "$STAGE/"
fi
INSTALL_TARBALL=""
if [ -n "$EXP_TARBALL" ]; then
  cp "$EXP_TARBALL" "$(dirname "$EXP_TARBALL")/install.sh" "$STAGE/"
  INSTALL_TARBALL="/var/tmp/rg/$(basename "$EXP_TARBALL")"
fi
# The locally built arm64 tarball is unsigned, so install.sh's signature check cannot pass.
if [ "$BACKEND" = lima ]; then
  shopt -s nullglob
  staged=("$STAGE"/u7s-gate-*.tar.gz)
  shopt -u nullglob
  [ "${#staged[@]}" = 1 ] || { echo "expected exactly one u7s-gate-*.tar.gz in $STAGE, found ${#staged[@]}" >&2; exit 2; }
  INSTALL_TARBALL="/var/tmp/rg/$(basename "${staged[0]}")"
fi
cp "$HERE/lib.sh" "$HERE/vm-gate.sh" "$HERE/vm-sampler.sh" "$HERE/vm-capture.sh" "$ROOT/scripts/e2e-workload/webhook-smoke.sh" "$STAGE/"
printf 'COREDNS_REQ=%s\nZRAM_MIB=%s\nCAPTURE=%s\nRAMP=%s\nRAMP_KILL_SECS=%s\nBURST_PODS=%s\nOVERLOAD_PODS=%s\nOVERLOAD_MIB=%s\nNO_WORKLOAD=%s\nOVERLOAD_WINDOW_SECS=%s\nINSTALL_TARBALL=%s\nINSTALL_ONLY=%s\nWEDGE_SECS=%s\nWEDGE_STALL_SECS=%s\nBURST_CAP_SECS=%s\n' \
  "$COREDNS_REQ" "$ZRAM_MIB" "$CAPTURE" "$RAMP" "$PROBE_KILL_SECS" "$BURST_PODS" "$OVERLOAD_PODS" "$OVERLOAD_MIB" "$NO_WORKLOAD" "$OVERLOAD_WINDOW_SECS" "$INSTALL_TARBALL" "$INSTALL_ONLY" "$WEDGE_SECS" "$WEDGE_STALL_SECS" "$BURST_CAP_SECS" > "$STAGE/gate.env"
cp "$ROOT/examples/e2e/wordpress/wordpress.yaml" "$STAGE/wordpress/"
rg_mariadb_emptydir_rewrite "$ROOT/examples/e2e/wordpress/mariadb.yaml" "$STAGE/wordpress/mariadb-emptydir.yaml" \
  || { echo "mariadb emptyDir rewrite failed: the gate would run a PVC-backed MariaDB" >&2; exit 2; }

# Appends one "<epoch> <host idle %> <other running VMs>" line to $1 (blocks for the CPU sample).
quiet_sample() {
  local idle others list
  idle="$(rg_host_idle_pct)"
  if list="$(limactl list 2>/dev/null)"; then others="$(echo "$list" | rg_other_vms "$VM" | wc -l | tr -d ' ')"; else others="?"; fi
  rg_quiet_line "$(date +%s)" "$idle" "$others" "$VM_ALLOW_PCT" >> "$1"
}
VM_ALLOW_PCT=0
VM_VCPUS="$(awk '/^cpus:/ {print $2}' "$HERE/u7s-vps-1g.yaml")"
HOST_CORES="$(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || echo 0)"
# On gcp the guest is the host: its contention shows up as in-guest steal and calibration
# (lib.sh), so the Lima host-side idle / other-VM checks do not apply.
host_state() {
  if [ "$BACKEND" = gcp ]; then echo "$(date -u +%H:%M:%SZ) $1 vm-status=$(vm_running "$VM")"; return; fi
  echo "$(date -u +%H:%M:%SZ) $1 loadavg=$(sysctl -n vm.loadavg 2>/dev/null || cut -d' ' -f1-3 /proc/loadavg) other-running-vms=$(vm_running "$VM")"
}

NONCE="$(rg_nonce)"; PLATFORMS=""
knees=""; overall=0; passed=0; valid=0; invalid=0; preempted=0; attempt=0; invalid_reasons=""; short_circuit=""
while [ "$valid" -lt "$RUNS" ] && [ $((invalid + preempted)) -lt "$MAX_INVALID_RUNS" ]; do
  attempt=$((attempt + 1))
  VM="$(rg_vm_name "$BACKEND" "$STAMP" "$attempt" "$NONCE")"
  RUN_OUT="$OUT/$RUN_PREFIX-$attempt"; mkdir -p "$RUN_OUT"
  [ -z "$EXP_TAG" ] || echo "$EXP_TAG"
  echo "==== attempt $attempt (valid $valid/$RUNS, invalid $invalid, preempted $preempted, cap $MAX_INVALID_RUNS): VM $VM ===="
  host_state start | tee "$RUN_OUT/host.txt"
  status=""; PLATFORM=""
  VM_ALLOW_PCT=0
  : > "$RUN_OUT/quiet.log"
  if [ "$BACKEND" = lima ]; then
    quiet_sample "$RUN_OUT/quiet.log"
    if [ "${RG_ALLOW_CONTENDED:-0}" != 1 ] && [ -n "$(rg_contention_reasons "$RUN_OUT/quiet.log" /dev/null)" ]; then
      status=INVALID
      echo "pre-flight: host not quiet, no VM created:"; rg_contention_reasons "$RUN_OUT/quiet.log" /dev/null
    fi
  fi
  # vm_create runs in the background: a foreground limactl start would defer the TERM trap (and the
  # VM delete) until the start finished.
  if [ -n "$status" ]; then
    :
  elif VMS="$VMS $VM"; vm_create "$VM" "$RUN_OUT" & vc_pid=$!; wait "$vc_pid"; then
    if [ "$BACKEND" = gcp ]; then
      PLATFORM="$(cat "$RUN_OUT/platform.txt")"
      echo "$PLATFORM" | tee -a "$RUN_OUT/host.txt"
      case " $PLATFORMS " in *" ${PLATFORM/ /,} "*) ;; *) PLATFORMS="$PLATFORMS ${PLATFORM/ /,}" ;; esac
    fi
    quiet_pid=""
    if [ "$BACKEND" = lima ]; then
      VM_ALLOW_PCT="$(rg_vm_cpu_allow_pct "$VM_VCPUS" "$HOST_CORES")"
      rm -f "$RUN_OUT/quiet.stop"
      rg_quiet_loop "$RUN_OUT/quiet.stop" "$RUN_OUT/quiet.log" "$QUIET_RECHECK_SECS" quiet_sample &
      quiet_pid=$!
    fi
    PENDING_VM="$VM"; PENDING_OUT="$RUN_OUT/out"
    vm_trim "$VM" >"$RUN_OUT/trim.log" 2>&1 || echo "warning: could not trim $VM (see $RUN_OUT/trim.log)" >&2
    vm_shell "$VM" sudo install -d -m 0777 /var/tmp/rg
    vm_shell "$VM" grep -E 'MemTotal|SwapTotal' /proc/meminfo | tee "$RUN_OUT/meminfo-total.txt"
    stage_files=()
    for f in "$STAGE"/*.tar.gz "$STAGE"/*.sha256 "$STAGE"/*.sh "$STAGE"/*.env "$STAGE/wordpress"; do
      [ -e "$f" ] && stage_files+=("$f")
    done
    vm_copy_to "$VM" /var/tmp/rg "${stage_files[@]}" || echo "warning: could not copy the gate scripts to $VM" >&2
    if [ "$BACKEND" = gcp ] && [ -z "$EXP_TARBALL" ]; then
      vm_shell "$VM" curl -fsSL "https://u7s.dekiru.tech/$RELEASE/install.sh" -o /var/tmp/rg/install.sh \
        || echo "warning: could not fetch install.sh for $RELEASE from the mirror" >&2
    fi
    if [ "$BACKEND" = gcp ]; then
      # The guest hostname embeds the project id.
      # A fifo, not a pipe: $! must be the ssh side so the watchdog can kill it, and the
      # redactor needs its own PID so it can be waited for (a process substitution outlives wait).
      mkfifo "$RUN_OUT/vm-gate.fifo"
      gcp_redact -u <"$RUN_OUT/vm-gate.fifo" >"$RUN_OUT/vm-gate.log" & redact_pid=$!
      vm_shell "$VM" sudo bash /var/tmp/rg/vm-gate.sh >"$RUN_OUT/vm-gate.fifo" 2>&1 &
    else
      redact_pid=""
      vm_shell "$VM" sudo bash /var/tmp/rg/vm-gate.sh >"$RUN_OUT/vm-gate.log" 2>&1 &
    fi
    gate_pid=$!
    tail -n +1 -f "$RUN_OUT/vm-gate.log" & tail_pid=$!
    # The host-side client dying leaves the workload running in the VM, so kill it there first.
    ( rg_watchdog_sleep "$RUN_WALL_SECS"; echo "run wall-clock cap ${RUN_WALL_SECS}s hit; killing" >&2
      vm_shell "$VM" sudo pkill -KILL -f "$RG_VM_KILL_PATTERN" 2>/dev/null
      rg_kill_tree "$gate_pid" ) &
    wd_pid=$!
    wait "$gate_pid" 2>/dev/null
    if [ -n "$redact_pid" ]; then wait "$redact_pid" 2>/dev/null; rm -f "$RUN_OUT/vm-gate.fifo"; sleep 1; fi
    kill "$wd_pid" "$tail_pid" 2>/dev/null
    if [ -n "$quiet_pid" ]; then touch "$RUN_OUT/quiet.stop"; wait "$quiet_pid" 2>/dev/null; fi
    vm_copy_from "$VM" /var/tmp/rg/out "$RUN_OUT/out" 2>/dev/null \
      || echo "warning: could not copy results out of $VM" >&2
    PENDING_VM=""
  else
    create_rc=$?
    echo "VM $VM failed to create/start (see $RUN_OUT/*-create.log)" >&2
    if [ "$BACKEND" = gcp ]; then
      status=INVALID
      if [ "$create_rc" = 2 ]; then
        echo "INFRASTRUCTURE (run is INVALID, not a u7s FAIL): could not record the image name and uname -r of $VM, so a result could not be attributed to a platform (see $RUN_OUT/gcp-create.log)" | tee "$RUN_OUT/verdict.txt"
      else
        echo "INFRASTRUCTURE (run is INVALID, not a u7s FAIL): $VM was never created or never reachable over IAP ssh (stockout, quota, IAP)" | tee "$RUN_OUT/verdict.txt"
      fi
    fi
  fi
  host_state end | tee -a "$RUN_OUT/host.txt"
  mkdir -p "$RUN_OUT/out"; touch "$RUN_OUT/out/results.env"
  rg_fill_tally "$RUN_OUT/out/results.env" "$RUN_OUT/out/node-ready.log"
  if [ -z "$status" ]; then
    echo "---- attempt $attempt verdict ----"
    if [ "$INSTALL_ONLY" = 1 ]; then
      if [ "$(rg_get "$RUN_OUT/out/results.env" install_ok)" = 1 ]; then
        echo "RESULT: PASS (install and node Ready only; no bursts ran)" > "$RUN_OUT/verdict.txt"; rc=0
      else
        echo "RESULT: FAIL (install or node Ready; no bursts ran)" > "$RUN_OUT/verdict.txt"; rc=1
      fi
    elif [ "$OVERLOAD_PODS" -gt 0 ]; then
      rg_overload_verdict "$RUN_OUT/out/results.env" > "$RUN_OUT/verdict.txt"; rc=$?
    elif [ -n "$RAMP" ]; then
      rg_ramp_verdict "$RUN_OUT/out/results.env" "$RAMP_SIZES" "$RUN_OUT/out/samples.tsv" > "$RUN_OUT/verdict.txt"; rc=$?
    else
      rg_verdict "$RUN_OUT/out/results.env" > "$RUN_OUT/verdict.txt"; rc=$?
    fi
    [ -z "$EXP_TAG" ] || { { echo "$EXP_TAG"; cat "$RUN_OUT/verdict.txt"; } > "$RUN_OUT/verdict.tmp"; mv "$RUN_OUT/verdict.tmp" "$RUN_OUT/verdict.txt"; }
    [ -z "$PLATFORM" ] || echo "PLATFORM: $PLATFORM" >> "$RUN_OUT/verdict.txt"
    cat "$RUN_OUT/verdict.txt"
    status="$(rg_run_status "$rc" "$RUN_OUT/quiet.log" "$RUN_OUT/out/results.env")"
  fi
  if [ "$BACKEND" = gcp ] && [ "$status" != PASS ]; then
    pre_rc=0; gcp_vps_was_preempted "$VM" || pre_rc=$?
    case "$pre_rc" in
      0) status="$(rg_apply_preemption "$status" 1)" ;;
      1) ;;
      *) if [ "$status" = FAIL ]; then
           status=INVALID
           echo "INFRASTRUCTURE (run is INVALID, not a u7s FAIL): could not tell whether Google reclaimed $VM" | tee -a "$RUN_OUT/verdict.txt"
         fi ;;
    esac
    [ "$status" != PREEMPTED ] || echo "PREEMPTED: Google reclaimed $VM mid-run; the run is not a verdict" | tee -a "$RUN_OUT/verdict.txt"
  fi
  rg_contention_reasons "$RUN_OUT/quiet.log" "$RUN_OUT/out/results.env" > "$RUN_OUT/contention.txt"
  harness_error="$(rg_get "$RUN_OUT/out/results.env" harness_error)"
  [ -z "$harness_error" ] || echo "HARNESS ERROR (run is INVALID, not a u7s FAIL): $harness_error"
  [ ! -s "$RUN_OUT/out/results.env" ] || rg_cal_unmeasured "$RUN_OUT/out/results.env" | sed 's/^/warning: /'
  echo "run status: $status"
  [ ! -s "$RUN_OUT/contention.txt" ] || { echo "contention observed:"; cat "$RUN_OUT/contention.txt"; }
  case "$status" in
    PASS) passed=$((passed + 1)); valid=$((valid + 1)); [ -z "$RAMP" ] || knees="$knees $(rg_ramp_knee "$RUN_OUT/verdict.txt")" ;;
    FAIL) overall=1; valid=$((valid + 1)); [ -z "$RAMP" ] || knees="$knees $(rg_ramp_knee "$RUN_OUT/verdict.txt")" ;;
    INVALID) invalid=$((invalid + 1)); invalid_reasons="$invalid_reasons; run $attempt: $(rg_invalid_reason "$RUN_OUT" "$harness_error")"; [ $((invalid + preempted)) -lt "$MAX_INVALID_RUNS" ] && { sleep "$RG_RETRY_WAIT_SECS" & wait $!; } ;;
    PREEMPTED) preempted=$((preempted + 1)) ;;
  esac
  [ -s "$RUN_OUT/out/samples.tsv" ] && { [ -z "$EXP_TAG" ] || printf '%s\n\n' "$EXP_TAG"; "$HERE/summarize.sh" "$RUN_OUT/out" "$PLATFORM"; } | tee "$RUN_OUT/summary.md"
  [ "$KEEP" = 1 ] || { vm_delete "$VM" && VMS="${VMS/ $VM/}"; }
  if [ "$ALL_RUNS" != 1 ] && [ "$status" = FAIL ] && [ -z "$RAMP" ] && [ "$valid" -lt "$RUNS" ] && ! rg_pass_reachable "$passed" "$valid"; then
    short_circuit="short-circuit after run $attempt/$RUNS"
    echo "valid FAIL on run $attempt: $passed/$RUNS can no longer pass; stopping ($short_circuit; --all-runs to continue)"
    break
  fi
done

echo "$passed" > "$OUT/passed"
echo "$valid" > "$OUT/valid"
if [ "$overall" != 0 ]; then verdict="FAIL${short_circuit:+ ($short_circuit)}"; rc=1
elif [ "$valid" -lt "$RUNS" ] && [ "$preempted" -gt 0 ]; then verdict="PREEMPTED (only $valid/$RUNS valid runs; $preempted preempted, $invalid invalid)"; rc=3
elif [ "$valid" -lt "$RUNS" ]; then verdict="INVALID (only $valid/$RUNS valid runs$invalid_reasons)"; rc=3
else verdict=PASS; rc=0; fi
PLATFORMS="${PLATFORMS# }"; PLATFORMS="${PLATFORMS:-none-recorded}"
if [ -n "$EXP_TAG" ]; then
  echo "backend=gcp experiment=yes machine=$GCP_GATE_MACHINE_TYPE disk=$BOOT_DISK_TYPE platforms=$PLATFORMS arch=x86_64 release-authoritative=no preempted=$preempted invalid=$invalid $EXP_TAG" > "$OUT/backend.txt"
  verdict="EXPERIMENT $verdict [$EXP_TAG]"
elif [ "$BACKEND" = gcp ]; then
  echo "backend=gcp release=$RELEASE machine=$GCP_GATE_MACHINE_TYPE disk=$BOOT_DISK_TYPE platforms=$PLATFORMS arch=x86_64 release-authoritative=yes preempted=$preempted invalid=$invalid" > "$OUT/backend.txt"
  verdict="$verdict [release-authoritative: x86_64 GCP $GCP_GATE_MACHINE_TYPE $BOOT_DISK_TYPE Spot, platforms $PLATFORMS, mirror release $RELEASE]"
fi
if [ -s "$OUT/leaked-vps.txt" ]; then
  echo "WARNING: VPSes may still be running and billing:"; cat "$OUT/leaked-vps.txt"
  [ "$rc" != 0 ] || { rc=4; verdict="$verdict [LEAKED VPS: exit 4]"; }
fi
if [ -n "$RAMP" ]; then rg_ramp_summary "$RAMP_SIZES" "$knees" "$verdict" "$OUT"
else echo "==== GATE: $passed/$RUNS runs passed at $BURST_PODS pods -> $verdict (results in $OUT) ===="; fi
exit "$rc"
