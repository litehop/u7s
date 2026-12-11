#!/usr/bin/env bash
# Run sonobuoy conformance tests inside the lima VM.
#
# Reads --focus from SONOBUOY_FOCUS env var or CLI argument. --all-e2e widens
# the run to the full e2e ginkgo set instead of --mode=certified-conformance
# (see run-all.sh for the mutual-exclusivity/precedence rules with --focus).
# --procs overrides ginkgo's --procs=<N> parallelism (default 16) — see
# run-all.sh's own --procs doc comment for why (16 OOMs a 4GiB VM under
# concurrent-load scouting).
# --k8s-version overrides the conformance image tag via `sonobuoy run`'s
# --kube-conformance-image, mirroring the per-matrix-branch override
# .github/workflows/e2e-focus.yaml already does inline — without it, every
# local run is stuck on whatever version scripts/conformance/sonobuoy-plugin-e2e.yaml
# hardcodes, which blocks scouting any other Kubernetes conformance version locally.
#
# Part of the scripts/conformance/ orchestration sequence.
set -euo pipefail

# shellcheck source=scripts/conformance/_lib.sh
source "$(dirname "$0")/_lib.sh"

VM_NAME="${U7S_VM_NAME:-lima-node}"
# "install" (set by install-run.sh): the cluster is a real install.sh install, apiserver and
# all in the VM. Every run archive records which topology produced it.
TOPOLOGY="${U7S_TOPOLOGY:-host-rig}"
FOCUS="${SONOBUOY_FOCUS:-}"
ALL_E2E=0
ALL_E2E_TIMEOUT_SECONDS="${SONOBUOY_ALL_E2E_TIMEOUT_SECONDS:-43200}"
WORKDIR="$PWD/temp/u7s"
UNPACK=1
PORT="${U7S_PORT:-6443}"
EXTRA_NODE=""
# Ginkgo parallelism for E2E_EXTRA_GINKGO_ARGS=--procs=<N> in build_filter_args
# below. 16 was previously hardcoded there with no override — under
# concurrent-load scouting (multiple workers each running their own sonobuoy
# invocation), 16 ginkgo processes per worker OOMs a 4GiB lima VM. run-all.sh
# forwards --procs verbatim; when omitted, default_procs picks 16 (see
# run-all.sh's --all-e2e doc comment on PR #966's --procs=16 baseline) except
# for the autoscaling focus below.
PROCS=""

# [Feature:HPA] specs each run a resource-consumer fleet whose CPU requests sum
# to several cores; 16 of them at once exceed an 8-vCPU node's allocatable CPU,
# so consumer pods sit Pending (NodeResourcesFit) and every spec fails with
# "only 0 pods started". Allocatable is 8000m minus ~740m of system pods, i.e.
# 14 consumer pods of 500m; the largest specs peak at 5 pods, so a single
# 3-proc pass (15 pods only if all three peak together) nearly always fits and
# a single 4-proc pass (20 pods) did not; see HPA_HEAVY_SPECS for the split
# pass layout. The "verify decision stability" specs assert a 10 min
# stasis between two scale stages (upstream: "~20 minutes each"); measured
# worst case 1491 s, so the namespace watchdog is 1800/2100 s. The generic
# 3600 s suite cap already covers the measured 2966 s focus run.
# Only a focus made of [Feature:HPA] alternatives qualifies: a mixed focus
# (e.g. 'ConfigMap|\[Feature:HPA\]') keeps the generic procs and watchdog.
is_hpa_focus() {
  local rest="${1//'\[Feature:HPA\]'/}"
  [ "$rest" != "$1" ] || return 1
  case "$rest" in *[!\|\(\)\ ]*) return 1 ;; esac
  return 0
}

# The specs that start at 5 or 7 pods hold the most consumer pods for the
# longest (5->3->1 specs run 700-1600 s). Alongside other peaking specs they
# overcommit the node (NodeResourcesFit, "only N pods started"), so an HPA
# focus runs them in their own "heavy" pass at 2 procs (at most 5+7 = 12 of the
# 14 slots) and everything else at 3 (4 procs left three 1->3->5 specs with
# "only N pods started" even without the heavy specs). --unsafe-focus cannot
# skip, so it runs a single 3-proc pass.
HPA_HEAVY_SPECS='\[Feature:HPA\].*(Should scale from 5 pods to 3 pods|scale down no more than given percentage of current Pods per minute)'

hpa_split() {
  is_hpa_focus "$1" && [ "${2:-0}" != 1 ]
}

# pass_list <focus> <unsafe-focus-flag> prints the child passes in run order.
pass_list() {
  if hpa_split "$1" "${2:-0}"; then echo "disruptive heavy parallel"; else echo "disruptive parallel"; fi
}

# default_procs <focus> [<pass> [<unsafe-focus-flag>]]
default_procs() {
  if [ "${2:-}" = "heavy" ] && hpa_split "$1" "${3:-0}"; then echo 2
  elif is_hpa_focus "$1"; then echo 3
  else echo 16
  fi
}

# watchdog_thresholds <focus> prints "<active-seconds> <any-phase-seconds>".
watchdog_thresholds() {
  if is_hpa_focus "$1"; then echo "1800 2100"; else echo "600 900"; fi
}
# --unsafe-focus only has an effect inside the --focus branch below (it wipes
# that branch's FeatureGate/[Flaky] filters). Given with --all-e2e or bare
# (certified-conformance), it's a structural no-op: neither of those branches
# ever reads it, so there's nothing to "unsafely" wipe -- a deliberate choice
# over erroring, since --all-e2e/--focus are already mutually exclusive at
# run-all.sh, and erroring here too would just be a second enforcement of the
# same rule.
UNSAFE_FOCUS=0
# Default mirrors scripts/conformance/sonobuoy-plugin-e2e.yaml's own hardcoded
# SONOBUOY_K8S_VERSION/image tag, so an invocation that omits --k8s-version
# behaves exactly as before (same reasoning as PROCS's default above). Keep
# these two in sync.
K8S_VERSION="1.37.3"

# Allow-set for FeatureGate-tagged tests u7s knowingly supports beyond GA.
# Grow item-by-item as new gates surface, always checking the new gate
# against upstream's release-1.36 test/conformance/testdata/conformance.yaml
# for a [Conformance] overlap FIRST -- Go's RE2 has no negative lookahead, so
# "skip every FeatureGate:* except X" cannot be expressed as an --e2e-skip
# regex; a curated ginkgo --label-filter allow-set is the correct shape.
# VolumeAttributesClass is GA-since-1.34 and the ONLY FeatureGate-labeled
# spec that overlaps [Conformance] at release-1.36 -- the label itself is
# stale test metadata upstream hasn't removed yet. Ginkgo's
# isSubsetOf semantics: a spec with no FeatureGate label always matches (the
# empty set), a spec tagged [FeatureGate:VolumeAttributesClass] matches, any
# OTHER [FeatureGate:X] is skipped -- this is what stops a Beta-gated spec
# like HPAConfigurableTolerance (which crashed vendored kcm 14 minutes into a
# 12.6h --all-e2e run, temp/e2e/0805-2202-conformance) from running at all.
# SidecarContainers is GA+LockToDefault=true since 1.33 -- same stale-label
# rationale as VolumeAttributesClass above.
FEATUREGATE_LABEL_FILTER='FeatureGate: isSubsetOf {VolumeAttributesClass, SidecarContainers}'

# build_filter_args populates the FILTER_ARGS array with the sonobuoy argv
# elements for this invocation. apply=1 wires in the FeatureGate allow-set
# above plus the existing [Flaky] skip; apply=0 (the --unsafe-focus escape
# hatch) omits both, carrying only --procs=16. --json-report is carried in
# BOTH shapes -- it isn't a filter, so it always applies.
#
# The label-filter value needs an internal space ("FeatureGate: isSubsetOf
# {...}" -- ginkgo's own tokenizer requires it), so it must survive as ONE
# argv element end-to-end (this script -> limactl shell -> sonobuoy's own
# flag parser) -- hence building it into an array (never word-split, unlike
# $SONOBUOY_BASE_ARGS below) instead of appending it to that flat string.
# Separately, go-runner (the conformance image's entrypoint) space-splits
# E2E_EXTRA_GINKGO_ARGS by default before re-assembling ginkgo's own argv,
# which would tear the label-filter value apart at its internal space --
# E2E_EXTRA_ARGS_SEP repoints that split character to '|' instead, so
# --json-report is appended with '|' too in the apply=1 shape (plain space
# would vanish under that repointed split character) and with a plain space
# in the apply=0 shape (which never overrides the default space-splitting).
#
# GINKGO_SUITE_TIMEOUT (e.g. "3600s"), when set, adds ginkgo's own --timeout so a
# total hang is cut off at suite level instead of ginkgo's 24h default.
#
# E2E_EXTRA_ARGS (e2e.test flags) replaces the plugin manifest's own value, so
# it repeats --progress-report-url and adds --num-nodes: under --provider=local
# the framework's node count defaults to -1 and SkipUnlessNodeCountIsAtLeast
# self-skips every multi-node spec. It splits on the same separator as the
# ginkgo args.
build_filter_args() {
  local apply="$1"
  local gt="" gt_pipe=""
  local e2e_sep=" "
  [ "$apply" -eq 1 ] && e2e_sep="|"
  local e2e_args="--progress-report-url=http://localhost:8099/progress${e2e_sep}--num-nodes=${#NODES[@]}"
  if [ -n "${GINKGO_SUITE_TIMEOUT:-}" ]; then
    gt=" --timeout=${GINKGO_SUITE_TIMEOUT}"
    gt_pipe="|--timeout=${GINKGO_SUITE_TIMEOUT}"
  fi
  # The disruptive pass selects by ginkgo label (ANDed with the plugin's focus)
  # because RE2 focus/skip regexes cannot express "focus X and also [Disruptive]".
  # The parallel pass skips by text tag only when apply=1; apply=0 uses labels.
  if [ "$apply" -eq 1 ]; then
    local label="$FEATUREGATE_LABEL_FILTER" skip='\[Flaky\]'
    if [ "$PASS" = "disruptive" ]; then
      label="(${FEATUREGATE_LABEL_FILTER}) && Disruptive"
    else
      skip='\[Flaky\]|\[Disruptive\]'
      [ "$PASS" = "parallel" ] && [ -n "${HEAVY_SKIP:-}" ] && skip="${skip}|${HEAVY_SKIP}"
    fi
    FILTER_ARGS=(
      "--plugin-env=e2e.E2E_EXTRA_GINKGO_ARGS=--procs=${PROCS}|--label-filter=${label}|--json-report=${JSON_REPORT_PATH}${gt_pipe}"
      "--plugin-env=e2e.E2E_EXTRA_ARGS_SEP=|"
      "--plugin-env=e2e.E2E_EXTRA_ARGS=${e2e_args}"
      "--e2e-skip=${skip}"
    )
  else
    # sonobuoy rejects --e2e-skip/--e2e-focus combined with --mode, so both
    # passes split on the ginkgo label instead -- complementary by construction.
    local extra=" --label-filter=!Disruptive"
    [ "$PASS" = "disruptive" ] && extra=" --label-filter=Disruptive"
    FILTER_ARGS=("--plugin-env=e2e.E2E_EXTRA_GINKGO_ARGS=--procs=${PROCS} --json-report=${JSON_REPORT_PATH}${gt}${extra}"
      "--plugin-env=e2e.E2E_EXTRA_ARGS=${e2e_args}")
  fi
}

# Number of [Disruptive] specs this focus selects: the label filter and skip regex are read back
# from the argv build_filter_args gives the disruptive pass, so the check cannot drift from the pass.
disruptive_spec_count() {
  local apply=1 sep='|' args label skip=()
  [ "$UNSAFE_FOCUS" -ne 1 ] || { apply=0; sep=' '; }
  args="$(PASS=disruptive PROCS=1 JSON_REPORT_PATH=/dev/null NODES=(n); build_filter_args "$apply"; printf '%s\n' "${FILTER_ARGS[@]}")"
  label="$(sed -n 's/^--plugin-env=e2e.E2E_EXTRA_GINKGO_ARGS=//p' <<<"$args" | tr "$sep" '\n' | sed -n 's/^--label-filter=//p')"
  [ "$apply" -ne 1 ] || skip=(--skip "$(sed -n 's/^--e2e-skip=//p' <<<"$args")")
  "$(dirname "$0")/disruptive-spec-count.sh" --image "registry.k8s.io/conformance:v${K8S_VERSION}" \
    --focus "$FOCUS" --label-filter "$label" ${skip[@]+"${skip[@]}"}
}

# "all" (default) runs two child passes of this script: "disruptive" (--procs 1,
# only [Disruptive] specs) and "parallel" (everything else). [Disruptive] specs
# restart kubelets and break exec/logs of concurrently running specs, and ginkgo
# only serializes [Serial]-labelled specs, so they cannot share the parallel pool.
PASS="all"
ORIG_ARGS=("$@")

while [[ $# -gt 0 ]]; do
  case "$1" in
    --pass) PASS="$2"; shift 2 ;;
    --focus) FOCUS="$2"; shift 2 ;;
    --all-e2e) ALL_E2E=1; shift ;;
    --unsafe-focus) UNSAFE_FOCUS=1; shift ;;
    --no-unpack) UNPACK=0; shift ;;
    --vm) VM_NAME="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --workdir) WORKDIR="$2"; shift 2 ;;
    --extra-node) EXTRA_NODE="$2"; shift 2 ;;
    --procs) PROCS="$2"; shift 2 ;;
    --k8s-version) K8S_VERSION="$2"; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 1 ;;
  esac
done

case "$PASS" in
  all|parallel|heavy|disruptive) ;;
  *) echo "error: --pass must be all, parallel, heavy or disruptive (got '$PASS')" >&2; exit 1 ;;
esac

if [ -n "${U7S_SUITE_TIMEOUT_S:-}" ]; then
  case "$U7S_SUITE_TIMEOUT_S" in
    *[!0-9]*|0*) echo "error: U7S_SUITE_TIMEOUT_S must be a positive integer (got '$U7S_SUITE_TIMEOUT_S')" >&2; exit 1 ;;
  esac
fi

if [ "$PASS" = "all" ]; then
  # Disruptive pass first: run-all.sh resolves "this run's dir" as the newest
  # temp/e2e/ entry, which should be the main parallel pass. A focus that
  # selects no [Disruptive] spec skips that pass: it would only boot sonobuoy
  # to run 0 specs and print a "Passed: 0" summary beside the real one.
  PASSES="$(pass_list "$FOCUS" "$UNSAFE_FOCUS")"
  DISRUPTIVE_SPECS=1
  [ -z "$FOCUS" ] || DISRUPTIVE_SPECS="$(disruptive_spec_count)"
  if [ "$DISRUPTIVE_SPECS" -eq 0 ]; then
    echo "=== [06] pass: disruptive skipped (focus selects no [Disruptive] spec) ==="
    PASSES="${PASSES#disruptive }"
  fi
  PASS_LOG_DIR=$(mktemp -d)
  trap 'rm -rf "$PASS_LOG_DIR"' EXIT
  INFRA_EXIT=0
  for P in $PASSES; do
    echo "=== [06] pass: $P ==="
    P_EXIT=0
    bash "$0" ${ORIG_ARGS[@]+"${ORIG_ARGS[@]}"} --pass "$P" 2>&1 | tee "$PASS_LOG_DIR/$P.log" || P_EXIT=$?
    if [ "$P_EXIT" -ne 0 ] && [ "$P_EXIT" -ne "$SONOBUOY_EXIT_SPEC_FAILURES" ] && [ "$INFRA_EXIT" -eq 0 ]; then
      INFRA_EXIT=$P_EXIT
    fi
  done
  echo ""
  echo "=== Combined results (all passes) ==="
  TOTAL_FAILED=0
  SPEC_FAILED=0
  for P in $PASSES; do
    echo "  [$P] $(grep -E '^  (Ran|Passed|Failed):' "$PASS_LOG_DIR/$P.log" | sed 's/^ *//' | tr -s ' ' | tr '\n' ' ')"
    F=$(sed -n 's/^  Failed: *//p' "$PASS_LOG_DIR/$P.log" | head -1)
    SPEC_FAILED=$(( SPEC_FAILED + ${F:-0} ))
    TOTAL_FAILED=$(( TOTAL_FAILED + ${F:-0} ))
    R=$(sed -n 's/^  Ran: *//p' "$PASS_LOG_DIR/$P.log" | head -1)
    # A pass that printed no summary never produced results; with no
    # --focus/--all-e2e both passes must run specs (certified-conformance has
    # [Disruptive] specs), so 0 there means the filter or sonobuoy invocation broke.
    if [ -z "$R" ]; then
      echo "  [$P] NO RESULTS: pass did not complete (counted as failure)"
      TOTAL_FAILED=$(( TOTAL_FAILED + 1 )); [ "$INFRA_EXIT" -eq 0 ] && INFRA_EXIT=1
    elif [ "$R" -eq 0 ] && [ -z "$FOCUS" ] && [ "$ALL_E2E" -eq 0 ]; then
      echo "  [$P] RAN 0 SPECS: certified-conformance pass selected nothing (counted as failure)"
      TOTAL_FAILED=$(( TOTAL_FAILED + 1 )); [ "$INFRA_EXIT" -eq 0 ] && INFRA_EXIT=1
    fi
  done
  echo "  Total failed across passes: $TOTAL_FAILED"
  # sonobuoy exits 0 even when specs failed, so the failure count is the signal.
  OVERALL_EXIT=$(sonobuoy_exit_code "$INFRA_EXIT" "$SPEC_FAILED")
  exit "$OVERALL_EXIT"
fi

[ -n "$PROCS" ] || PROCS=$(default_procs "$FOCUS" "$PASS" "$UNSAFE_FOCUS")
read -r WATCHDOG_ACTIVE_S WATCHDOG_ANY_S <<< "$(watchdog_thresholds "$FOCUS")"
if [ "$PASS" = "disruptive" ]; then PROCS=1; fi

echo "=== [06] Run sonobuoy ($PASS pass) ==="
RESULTS_DIR_FILE=$(sonobuoy_results_dir_file "$WORKDIR" "$PASS")
rm -f "$RESULTS_DIR_FILE"

if ! command -v limactl &>/dev/null; then
  echo "error: limactl not found — install with: brew install lima" >&2; exit 1
fi
if [ -z "${KUBECONFIG:-}" ] || [ ! -f "$KUBECONFIG" ]; then
  echo "error: KUBECONFIG not set or file not found — start u7s first" >&2; exit 1
fi
if ! grep -Fxq "node/$VM_NAME" < <(kubectl --kubeconfig="$KUBECONFIG" get nodes -o name 2>/dev/null); then
  echo "error: $VM_NAME not registered — run scripts/conformance/lima-start.sh first" >&2; exit 1
fi

# ---------------------------------------------------------------------------
# Namespace TTL watchdog — runs host-side via kubectl to force-delete test
# namespaces that get stuck terminating or are simply too old.
#
# Thresholds:
#   10 min — force-delete Active namespaces (namespace leak / stuck creation)
#   15 min — force-delete ANY non-system namespace regardless of phase
#
# The Active threshold must clear the longest-running legitimate [Slow]
# conformance test, not just the common case: "[sig-apps] CronJob should not
# schedule jobs when suspended" keeps its namespace Active for a full 5-minute
# gomega.Consistently check (cronJobTimeout). A 5-minute threshold here raced
# that test's own 5-minute check directly: the watchdog force-deleted the
# namespace out from under the still-running test, which then failed with
# "CronJob \"suspended\" not found" even though nothing was actually wrong
# with the CronJob. 10 min gives a full 5 minutes of buffer beyond that
# test's floor — enough to stop racing it — while staying meaningfully
# tighter than a larger threshold so a genuine future hang still gets reaped
# reasonably promptly. 15 min keeps the any-phase net comfortably above the
# Active threshold without letting a stuck Terminating namespace linger.
#
# System namespaces excluded: default, kube-*, sonobuoy
#
# Driver-namespace exemption: upstream's storageframework provisions the CSI
# driver (e.g. csi-hostpathplugin-0) into a namespace named <parent-test-ns>-
# <random> (test/e2e/storage/drivers/csi.go -> CreateDriverNamespace ->
# framework/util.go's CreateTestingNS), so a namespace matching <slug>-<N>-<M>
# is a CHILD of test namespace <slug>-<N>. Reaping it purely on age while the
# parent test is still running/cleaning up kills the driver out from under
# that test, orphaning its PVs into 20-minute delete-wait timeouts. Age of
# the driver-ns itself says nothing about whether it's still needed, so this
# check gates on the actual causal condition (does the parent test still
# exist) instead of a timer -- the 10m/15m thresholds above are unchanged.
# ---------------------------------------------------------------------------
watchdog_loop() {
  local kubeconfig="$1"
  while true; do
    sleep 30
    local now
    now=$(date -u +%s)

    # Fetch all namespaces as JSON for reliable macOS-host parsing.
    local ns_json
    ns_json=$(kubectl --kubeconfig="$kubeconfig" get ns -o json 2>/dev/null) || continue

    while IFS= read -r line; do
      local ns phase created age_s
      ns=$(     printf '%s' "$line" | jq -r '.name')
      phase=$(  printf '%s' "$line" | jq -r '.phase')
      created=$(printf '%s' "$line" | jq -r '.created')

      # Skip system namespaces.
      case "$ns" in
        default|sonobuoy|kube-*) continue ;;
      esac

      # Driver-namespace exemption (see comment above watchdog_loop): skip the
      # reap entirely while the parent test namespace still exists.
      if [[ "$ns" =~ ^(.+-[0-9]+)-[0-9]+$ ]]; then
        local parent_ns="${BASH_REMATCH[1]}"
        if kubectl --kubeconfig="$kubeconfig" get ns "$parent_ns" >/dev/null 2>&1; then
          continue
        fi
      fi

      # Convert RFC3339 creationTimestamp to epoch seconds on macOS.
      local created_s
      created_s=$(date -j -u -f "%Y-%m-%dT%H:%M:%SZ" "${created}" "+%s" 2>/dev/null) || continue
      age_s=$(( now - created_s ))

      local should_delete=0 reason=""
      if [ "$phase" = "Active" ] && [ "$age_s" -ge "$WATCHDOG_ACTIVE_S" ]; then
        should_delete=1
        reason="Active for ${age_s}s (>= ${WATCHDOG_ACTIVE_S}s threshold)"
      elif [ "$age_s" -ge "$WATCHDOG_ANY_S" ]; then
        should_delete=1
        reason="age=${age_s}s (>= ${WATCHDOG_ANY_S}s threshold, phase=${phase})"
      fi

      if [ "$should_delete" -eq 1 ]; then
        echo "[watchdog] $(date -u +%Y-%m-%dT%H:%M:%SZ) force-deleting namespace '${ns}' (${reason})"
        # Strip finalizers first so the API server will honour the delete. Namespace
        # finalizers live in spec.finalizers, not metadata.finalizers (unlike every other
        # resource type) — patching the wrong field is a silent no-op.
        kubectl --kubeconfig="$kubeconfig" patch ns "$ns" \
          -p '{"spec":{"finalizers":[]}}' --type=merge 2>/dev/null || true
        kubectl --kubeconfig="$kubeconfig" delete ns "$ns" \
          --grace-period=0 --force 2>/dev/null || true
      fi
    done < <(printf '%s' "$ns_json" \
      | jq -c '.items[] | {name: .metadata.name, phase: .status.phase, created: .metadata.creationTimestamp}')
  done
}

# Runs "$@" in its own process group and, after $1 seconds, kills the whole
# group (TERM, 2s grace, KILL): `limactl shell` forks ssh, and killing only the
# direct child leaves ssh holding the caller's stdout. Returns 124 on timeout,
# else the command's status. macOS has neither `timeout` nor `setsid`; job
# control (`set -m`) gives the background job its own group.
run_bounded() {
  local secs="$1" pid killer flag rc=0
  shift
  flag=$(mktemp)
  set -m
  "$@" </dev/null &
  pid=$!
  {
    sleep "$secs"
    echo timeout > "$flag"
    kill -TERM -- "-$pid" 2>/dev/null || { : > "$flag"; exit 0; }
    sleep 2
    kill -KILL -- "-$pid" 2>/dev/null
  } >/dev/null 2>&1 &
  killer=$!
  set +m
  wait "$pid" 2>/dev/null || rc=$?
  kill -TERM -- "-$killer" 2>/dev/null || true
  wait "$killer" 2>/dev/null || true
  [ -s "$flag" ] && rc=124
  rm -f "$flag"
  return "$rc"
}

# `sonobuoy delete` prints nothing useful when no previous run exists, so the
# mayor's cleanup evidence is logged here, only once the namespace is verifiably gone.
log_sonobuoy_namespace_gone() {
  local err
  if err=$(run_bounded $(( ${SONOBUOY_KUBECTL_TIMEOUT_SECONDS:-30} + 5 )) kubectl --kubeconfig="$KUBECONFIG" --request-timeout="${SONOBUOY_KUBECTL_TIMEOUT_SECONDS:-30}s" get namespace sonobuoy 2>&1 >/dev/null); then
    return 0
  fi
  if [[ "$err" == *"Error from server (NotFound)"* ]]; then
    echo 'Namespace "sonobuoy" has been deleted'
  else
    echo "WARN: could not verify sonobuoy namespace deletion: ${err%%$'\n'*}"
  fi
}

# Bounds delete and the drain wait: both also run on the EXIT path, where a hang
# would swallow the script's exit status. Every host-side limactl/kubectl call
# runs under run_bounded, so a wedged ssh transport or kubectl cannot outlive the
# deadline (plus a few seconds of grace). The in-VM timeouts additionally stop
# the sonobuoy process inside the VM. One deadline covers delete and drain; each
# status call gets min(30s, time left), and a timed-out call (124) counts as not
# drained yet. $1 is the mode: "pre" (before a run) fails the script on a drain
# timeout so no run reaches a verdict on an undrained namespace; "post" (EXIT
# trap) logs and continues so the original exit status survives.
SONOBUOY_DRAIN_TIMEOUT_SECONDS="${SONOBUOY_DRAIN_TIMEOUT_SECONDS:-300}"
SONOBUOY_HOST_GRACE_SECONDS="${SONOBUOY_HOST_GRACE_SECONDS:-5}"
teardown_sonobuoy_namespace() {
  local mode="$1"
  echo "$2"
  local deadline=$(( SECONDS + SONOBUOY_DRAIN_TIMEOUT_SECONDS ))
  local bound rc err
  rc=0
  run_bounded $(( SONOBUOY_DRAIN_TIMEOUT_SECONDS + SONOBUOY_HOST_GRACE_SECONDS )) \
    limactl shell "$VM_NAME" sudo timeout "$SONOBUOY_DRAIN_TIMEOUT_SECONDS" \
    sonobuoy delete --all --wait \
    --kubeconfig /tmp/sonobuoy-kubeconfig 2>/dev/null || rc=$?
  [ "$rc" -eq 124 ] && echo "warn: sonobuoy delete timed out after ${SONOBUOY_DRAIN_TIMEOUT_SECONDS}s" >&2

  echo "Waiting for sonobuoy namespace to fully drain..."
  while true; do
    bound=$(( deadline - SECONDS ))
    [ "$bound" -gt 30 ] && bound=30
    [ "$bound" -lt 1 ] && bound=1
    rc=0
    run_bounded $(( bound + SONOBUOY_HOST_GRACE_SECONDS )) \
      limactl shell "$VM_NAME" sudo timeout "$bound" sonobuoy status \
      --kubeconfig /tmp/sonobuoy-kubeconfig &>/dev/null || rc=$?
    if [ "$rc" -ne 0 ] && [ "$rc" -ne 124 ]; then
      [ "$mode" != "pre" ] && break
      # limactl exits 255 on an ssh transport failure, which says nothing about the namespace.
      err=$(run_bounded $(( ${SONOBUOY_KUBECTL_TIMEOUT_SECONDS:-30} + 5 )) kubectl --kubeconfig="$KUBECONFIG" --request-timeout="${SONOBUOY_KUBECTL_TIMEOUT_SECONDS:-30}s" get namespace sonobuoy 2>&1 >/dev/null) || true
      [[ "$err" == *"Error from server (NotFound)"* ]] && break
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
      if [ "$mode" = "pre" ]; then
        echo "error: sonobuoy namespace did not drain within ${SONOBUOY_DRAIN_TIMEOUT_SECONDS}s; refusing to start a run" >&2
        exit 1
      fi
      echo "error: sonobuoy namespace did not drain within ${SONOBUOY_DRAIN_TIMEOUT_SECONDS}s; continuing" >&2
      break
    fi
    sleep 2
  done
  log_sonobuoy_namespace_gone
}

# Armed only once the results tarball is on the host (pod logs are evacuated
# before that); the EXIT trap then deletes the namespace on success and failure
# alike. Any exit before that point (interrupt, failed retrieve or copy) leaves
# the namespace in place, since it holds the only copy of the results. The trap
# does not call exit, so the exit status is unchanged.
_TEARDOWN_SONOBUOY=0
_exit_cleanup() {
  rm -f "$REWRITTEN"
  [ -n "$_WATCHDOG_PID" ] && kill "$_WATCHDOG_PID" 2>/dev/null || true
  if [ "$_TEARDOWN_SONOBUOY" -eq 1 ]; then
    teardown_sonobuoy_namespace post "Tearing down sonobuoy namespace after run..." || true
  fi
}

# Rewrite kubeconfig server address for in-VM use
REWRITTEN=$(mktemp)
_WATCHDOG_PID=""
trap _exit_cleanup EXIT
sed "s|https://127.0.0.1:${PORT}|https://host.lima.internal:${PORT}|g" "$KUBECONFIG" > "$REWRITTEN"
limactl shell "$VM_NAME" sudo rm -f /tmp/sonobuoy-kubeconfig
if [ "$TOPOLOGY" = "install" ]; then
  # The apiserver lives in the VM: use the kubeconfig install.sh wrote there.
  limactl shell "$VM_NAME" sudo cp "$U7S_SONOBUOY_VM_KUBECONFIG" /tmp/sonobuoy-kubeconfig
else
  limactl copy "$REWRITTEN" "${VM_NAME}:/tmp/sonobuoy-kubeconfig"
fi
limactl shell "$VM_NAME" sudo rm -f /tmp/sonobuoy-plugin-e2e.yaml
limactl copy scripts/conformance/sonobuoy-plugin-e2e.yaml "${VM_NAME}:/tmp/sonobuoy-plugin-e2e.yaml"

teardown_sonobuoy_namespace pre "Cleaning up any previous sonobuoy run..."

# Pre-seed the sonobuoy namespace + a LimitRange (see
# sonobuoy-namespace-limitrange.yaml for the full rationale) so u7s's own
# LimitRange admission promotes the aggregator pod out of BestEffort QoS --
# sonobuoy's own plugin schema has no override point for the aggregator's
# resources. `sonobuoy run`'s manifest-apply step tolerates the namespace
# already existing (cluster-scoped AlreadyExists is explicitly non-fatal in
# sonobuoy's pkg/client/run.go handleCreateError); its separate
# "existingnamespace" PREFLIGHT check does NOT (hard failure -- see the
# --skip-preflight flag added to SONOBUOY_BASE_ARGS below), so creating the
# namespace here ahead of time is only safe combined with that flag. This
# runs against $KUBECONFIG (host-side, port-forwarded), not the in-VM
# /tmp/sonobuoy-kubeconfig -- both reach the same apiserver.
echo "Pre-seeding sonobuoy namespace + aggregator LimitRange..."
kubectl --kubeconfig="$KUBECONFIG" create namespace sonobuoy \
  --dry-run=client -o yaml | kubectl --kubeconfig="$KUBECONFIG" apply -f -
kubectl --kubeconfig="$KUBECONFIG" apply -f scripts/conformance/sonobuoy-namespace-limitrange.yaml

# Rig-only SSH key (generated by lima-start.sh) mounted into the e2e pod so
# [Disruptive] specs can SSH to the nodes and stop/start kubelet. The Secret
# must exist before the plugin pod, and `sonobuoy delete` above removes the
# namespace, so it is (re)created here.
kubectl --kubeconfig="$KUBECONFIG" -n sonobuoy create secret generic e2e-ssh \
  --from-file=id_ed25519="$(e2e_ssh_key_path "$KUBECONFIG")" \
  --dry-run=client -o yaml | kubectl --kubeconfig="$KUBECONFIG" apply -f -
SSH_USER="$(limactl shell "$VM_NAME" id -un)"

# Ginkgo v2's --json-report writes a JSON report containing
# SpecReports[].StartTime/EndTime -- real per-spec wall-clock windows, unlike
# junit_01.xml (durations only) and e2e.txt (a bare progress-dot stream with
# no timestamps at all). Path is inside RESULTS_DIR (see
# sonobuoy-plugin-e2e.yaml's RESULTS_DIR/SONOBUOY_RESULTS_DIR env vars,
# /tmp/sonobuoy/results) so sonobuoy's own results-tarball packaging step
# picks it up alongside e2e.txt/junit_01.xml.
JSON_REPORT_PATH="/tmp/sonobuoy/results/report.json"

# NODES lists every node in the run: its length is the e2e --num-nodes, and
# pod-log evacuation and host-log collection loop over it.
NODES=("$VM_NAME")
[ -n "$EXTRA_NODE" ] && NODES+=("$EXTRA_NODE")

# suite_timeout_seconds <focus> prints the suite-level cap: ~2x the slowest
# passing suite (conformance max 28.3 min, csi-hostpath max 43 min). An outer
# bound on a total hang, independent of the per-namespace watchdog above.
# An empty focus (full certified-conformance) includes storage specs, and a
# focus names specs by free-form regex, so storage/CSI markers get the long cap
# rather than one driver name. U7S_SUITE_TIMEOUT_S overrides both (validated
# at argument parsing).
suite_timeout_seconds() {
  if [ -n "${U7S_SUITE_TIMEOUT_S:-}" ]; then
    echo "$U7S_SUITE_TIMEOUT_S"
    return
  fi
  case "$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]')" in
    ""|*storage*|*csi*|*volume*|*pvc*|*persistent*) echo 5400 ;;
    *) echo 3600 ;;
  esac
}
# Sonobuoy's own --timeout (aggregator wait-for-plugins budget) outlasts the
# ginkgo cap so ginkgo's report is flushed before sonobuoy gives up.
SONOBUOY_TIMEOUT_MARGIN_SECONDS=600

# --skip-preflight=existingnamespace skips ONLY sonobuoy's own
# "existingnamespace" preflight check (cmd/sonobuoy/app/args.go's
# AddSkipPreflightFlag / pkg/client/preflight.go's preflightExistingNamespace)
# -- required because the pre-seed step above deliberately creates the
# `sonobuoy` namespace ahead of `sonobuoy run` so the LimitRange is resident
# before the aggregator pod is. Without this flag that preflight check is a
# HARD failure ("namespace already exists", confirmed live), unlike the
# lenient AlreadyExists tolerance in pkg/client/run.go's handleCreateError
# used for the manifest-apply step itself. dnscheck/versioncheck (the other
# two built-in preflight checks) are left enabled.
#
# --kube-conformance-image overrides just the plugin manifest's own image tag
# (scripts/conformance/sonobuoy-plugin-e2e.yaml hardcodes one, since it's a
# static manifest sonobuoy loads verbatim) with $K8S_VERSION — same override
# .github/workflows/e2e-focus.yaml already applies per matrix branch, now
# available locally via run-all.sh's --k8s-version.
SONOBUOY_BASE_ARGS="run -p /tmp/sonobuoy-plugin-e2e.yaml --wait --skip-preflight=existingnamespace --kubeconfig /tmp/sonobuoy-kubeconfig --kube-conformance-image=registry.k8s.io/conformance:v${K8S_VERSION} --plugin-env=e2e.KUBE_SSH_USER=${SSH_USER}"

echo "Running sonobuoy inside $VM_NAME..."
# Start the namespace TTL watchdog in the background now that sonobuoy is
# creating test namespaces.  The EXIT trap kills it when we leave this script.
watchdog_loop "$KUBECONFIG" &
_WATCHDOG_PID=$!
echo "[watchdog] started (pid=${_WATCHDOG_PID})"

# Run sonobuoy.  Allow non-zero exit so that partial results are retrieved
# even when the run fails.
SONOBUOY_EXIT=0
if [ -n "$FOCUS" ]; then
  # Filters apply by default even to a named --focus test: a test whose
  # FeatureGate label isn't in the allow-set above runs 0 specs rather than
  # silently re-triggering a known-crashing test (e.g. HPAConfigurableTolerance)
  # just because an operator happened to name it. --unsafe-focus is the
  # deliberate, explicit escape hatch for the rare case a filtered test needs
  # to actually run once (e.g. to reproduce a bug on record).
  APPLY_FILTERS=1
  [ "$UNSAFE_FOCUS" -eq 1 ] && APPLY_FILTERS=0
  SUITE_TIMEOUT=$(suite_timeout_seconds "$FOCUS")
  GINKGO_SUITE_TIMEOUT="${SUITE_TIMEOUT}s"
  E2E_FOCUS="$FOCUS"
  HEAVY_SKIP=""
  if hpa_split "$FOCUS" "$UNSAFE_FOCUS"; then
    if [ "$PASS" = "heavy" ]; then E2E_FOCUS="$HPA_HEAVY_SPECS"; else HEAVY_SKIP="$HPA_HEAVY_SPECS"; fi
  fi
  build_filter_args "$APPLY_FILTERS"
  # shellcheck disable=SC2086
  limactl shell "$VM_NAME" sudo sonobuoy $SONOBUOY_BASE_ARGS "${FILTER_ARGS[@]}" "--e2e-focus=$E2E_FOCUS" \
    --timeout "$(( SUITE_TIMEOUT + SONOBUOY_TIMEOUT_MARGIN_SECONDS ))" || SONOBUOY_EXIT=$?
elif [ "$ALL_E2E" -eq 1 ]; then
  # Full ginkgo set (~7500 specs) instead of just the [Conformance]-tagged
  # subset — surfaces plain ginkgo.It cases (e.g. SSA field-manager tests)
  # certified-conformance never runs. [Flaky] is skipped: it's upstream's own
  # known-unreliable set (not signal), and by definition can never overlap
  # with [Conformance] (a certified suite must be deterministic), so skipping
  # it never drops conformance coverage. The FeatureGate allow-set above is
  # ALWAYS applied here too (never gated behind --unsafe-focus, which is only
  # meaningful for a named --focus test): --all-e2e's own ".*" focus is
  # exactly what surfaced the HPAConfigurableTolerance crash in the first
  # place, since certified-conformance never runs Beta+ gated specs at all.
  # [Disruptive] and [Slow] are deliberately NOT skipped (unlike an earlier
  # version of this script) — checked against upstream's release-1.36
  # test/conformance/testdata/conformance.yaml, 2 [Disruptive] and 6 [Slow]
  # specs are ALSO [Conformance]. Skipping them made --all-e2e silently drop
  # conformance-tagged tests that --mode=certified-conformance covers,
  # contradicting run-all.sh's --all-e2e doc comment ("widen sonobuoy beyond
  # certified-conformance" implies a superset, not a smaller, different set).
  # Running the [Disruptive] conformance tests needs real 2-node capability
  # (this script's own --extra-node flag, driven by run-all.sh's
  # --extra-node/--extra-kubelet-port) — this project has had that for weeks,
  # so the old comment claiming lima lacked multi-node infra was stale.
  # Wall-clock for this mode is ~6-12h (see run-all.sh's --all-e2e doc
  # comment); sonobuoy's own --timeout (aggregator wait-for-plugins budget,
  # in seconds) defaults to 21600 (6h), which killed a real overnight run at
  # exactly 6h00m00s. Raise it to match this mode's own documented budget
  # instead of an unrelated default silently truncating it.
  build_filter_args 1
  # shellcheck disable=SC2086
  limactl shell "$VM_NAME" sudo sonobuoy $SONOBUOY_BASE_ARGS "${FILTER_ARGS[@]}" \
    --e2e-focus=".*" \
    --timeout "$ALL_E2E_TIMEOUT_SECONDS" || SONOBUOY_EXIT=$?
else
  SUITE_TIMEOUT=$(suite_timeout_seconds "")
  GINKGO_SUITE_TIMEOUT="${SUITE_TIMEOUT}s"
  build_filter_args 0
  # shellcheck disable=SC2086
  limactl shell "$VM_NAME" sudo sonobuoy $SONOBUOY_BASE_ARGS "${FILTER_ARGS[@]}" --mode=certified-conformance \
    --timeout "$(( SUITE_TIMEOUT + SONOBUOY_TIMEOUT_MARGIN_SECONDS ))" || SONOBUOY_EXIT=$?
fi
if [ "$SONOBUOY_EXIT" -ne 0 ]; then
  echo "[06] sonobuoy exited with status ${SONOBUOY_EXIT} — attempting partial result retrieval"
fi

# Evacuate pod logs immediately — before namespace GC removes them.
# sonobuoy --wait returns after the e2e binary exits but before namespace teardown,
# so /var/log/pods/ still has the container logs at this point. Looped over every
# node in NODES, not just $VM_NAME: the sonobuoy e2e-job pod (and therefore
# /var/log/pods/ contents) can land on either node, and a primary-only evacuation
# silently lost every pod log on a 2-node --all-e2e run where the pod scheduled
# onto the extra node (temp/e2e/0805-2202-conformance). tar's own recursive walk
# of /var/log/pods/ already picks up rotated 0.log.YYYYMMDDT... variants
# alongside the live 0.log, so no separate glob is needed for those. stderr is
# no longer suppressed on the tar itself -- a failed evacuation must print a
# warning, not vanish silently (the exact failure mode that lost 0805-2202's logs).
echo "Evacuating pod logs from VM(s): ${NODES[*]}..."
for NODE in "${NODES[@]}"; do
  limactl shell "$NODE" sudo tar -czf /tmp/pod-logs-evacuation.tar.gz /var/log/pods/ \
    || echo "warning: pod log evacuation failed on $NODE" >&2
  limactl copy "${NODE}:/tmp/pod-logs-evacuation.tar.gz" "$WORKDIR/pod-logs-evacuation-${NODE}.tar.gz" 2>/dev/null || true
  limactl shell "$NODE" sudo rm -f /tmp/pod-logs-evacuation.tar.gz 2>/dev/null || true
done

echo "Retrieving results..."
# sonobuoy retrieve runs in-VM against the aggregator (SPDY exec, passed through
# by the u7s apiserver), so it finds the tarball whichever node the aggregator
# pod landed on. A run killed before the aggregator finished leaves nothing to
# retrieve. retrieve is the one unbounded network call here (a stalled SPDY
# stream hung the 2026-08-04 run with no output), so it runs under an in-VM
# timeout; the rest are local file operations.
SONOBUOY_RETRIEVE_TIMEOUT_SECONDS=120
limactl shell "$VM_NAME" sudo rm -rf /tmp/sonobuoy-retrieve /tmp/sonobuoy-results.tar.gz
limactl shell "$VM_NAME" sudo mkdir -p /tmp/sonobuoy-retrieve
RETRIEVE_OK=1
RETRIEVE_RC=0
limactl shell "$VM_NAME" sudo timeout "$SONOBUOY_RETRIEVE_TIMEOUT_SECONDS" \
  sonobuoy retrieve /tmp/sonobuoy-retrieve \
  --kubeconfig /tmp/sonobuoy-kubeconfig || RETRIEVE_RC=$?
if [ "$RETRIEVE_RC" -ne 0 ]; then
  RETRIEVE_OK=0
  if [ "$RETRIEVE_RC" -eq 124 ]; then
    echo "error: 'sonobuoy retrieve' timed out after ${SONOBUOY_RETRIEVE_TIMEOUT_SECONDS}s (aggregator or apiserver exec path stalled)" >&2
  fi
fi
if [ "$RETRIEVE_OK" -eq 1 ]; then
  limactl shell "$VM_NAME" sudo sh -c \
    'mv /tmp/sonobuoy-retrieve/*.tar.gz /tmp/sonobuoy-results.tar.gz' || RETRIEVE_OK=0
fi
if [ "$RETRIEVE_OK" -eq 0 ]; then
  if [ "${SONOBUOY_EXIT:-0}" -ne 0 ]; then
    echo "warning: sonobuoy retrieve produced no results tarball (run was killed before completion)" >&2
    exit "${SONOBUOY_EXIT}"
  fi
  echo "error: sonobuoy retrieve produced no results tarball" >&2; exit 1
fi

TIMESTAMP=$(date -u +%m%d-%H%M)
# --all-e2e with no --focus used to fall through to the "conformance"
# default below, mislabeling the result folder as a --mode=certified-
# conformance run (e.g. temp/e2e/0805-2202-conformance was really a 12.6h
# --all-e2e run). --focus still wins when set -- a focus regex is
# descriptive of what actually ran (--all-e2e/--focus are already mutually
# exclusive by the time this line runs, enforced at run-all.sh:181).
if [ "$ALL_E2E" -eq 1 ] && [ -z "$FOCUS" ]; then
  SLUG_INPUT="all-e2e"
else
  SLUG_INPUT="${FOCUS:-conformance}"
fi
FOCUS_SLUG=$(echo "$SLUG_INPUT" | tr '[:upper:]' '[:lower:]' | tr -cs 'a-z0-9' '-' | sed 's/-*$//')
# Cap before the pass suffix: a long alternation focus otherwise overflows the
# 255-byte filename limit and limactl copy fails.
FOCUS_SLUG="${FOCUS_SLUG:0:100}"
if [ "$PASS" = "disruptive" ]; then FOCUS_SLUG="${FOCUS_SLUG}-disruptive"; fi
if [ "$PASS" = "heavy" ]; then FOCUS_SLUG="${FOCUS_SLUG}-heavy"; fi
OUTFILE="$WORKDIR/../e2e/${TIMESTAMP}-${FOCUS_SLUG}.tar.gz"
mkdir -p "$WORKDIR/../e2e"
if ! limactl copy "${VM_NAME}:/tmp/sonobuoy-results.tar.gz" "$OUTFILE"; then
  echo "error: failed to copy results tarball from $VM_NAME to host" >&2; exit 1
fi
[ -s "$OUTFILE" ] || { echo "error: copied results tarball $OUTFILE is missing or empty" >&2; exit 1; }
_TEARDOWN_SONOBUOY=1
echo "Results: $OUTFILE"

# Collect host-side and VM-side logs into <run>/host-logs/ for post-run diagnosis.
# Kubelet and CRI-O run as systemd units on the Lima VM — their logs
# are in the journal, not a file. Without this, a kubelet crash-loop (as in run
# 0705-1409) or a PLEG-relist-miss needing CRI-O's own timeline is undiagnosable
# post-hoc; kube-proxy (a DaemonSet pod) logs are fetched through the API, and its timeline is the only way to tell whether it saw an
# EndpointSlice event late or reprogrammed slowly (vs. u7s never delivering the event).
# Collected for every node in the run (not just the primary) — KCM/scheduler run once
# for the whole cluster so they stay unlisted here.
RUN_DIR="${OUTFILE%.tar.gz}"
mkdir -p "$WORKDIR"
echo "$RUN_DIR" > "$RESULTS_DIR_FILE"
write_run_meta "$RUN_DIR" "$TOPOLOGY"
HOST_LOGS_DIR="$RUN_DIR/host-logs"
mkdir -p "$HOST_LOGS_DIR"
if [ "$TOPOLOGY" = "install" ]; then
  # The control plane runs as systemd units in the VM; its journal is its only log.
  for UNIT in u7s-apiserver u7s-kcm; do
    limactl shell "$VM_NAME" sudo journalctl -u "$UNIT" --no-pager --utc \
      > "$HOST_LOGS_DIR/${UNIT}.log" 2>/dev/null || true
  done
fi
[ -f "$WORKDIR/apiserver.log" ]              && cp "$WORKDIR/apiserver.log"   "$HOST_LOGS_DIR/apiserver.log"
[ -f "$WORKDIR/scheduler.log" ]              && cp "$WORKDIR/scheduler.log"   "$HOST_LOGS_DIR/scheduler.log"
[ -f "$WORKDIR/konnectivity-server.log" ]    && cp "$WORKDIR/konnectivity-server.log" "$HOST_LOGS_DIR/konnectivity-server.log"
for NODE in "${NODES[@]}"; do
  SUFFIX=""
  [ "$NODE" != "$VM_NAME" ] && SUFFIX="-${NODE}"
  limactl shell "$NODE" sudo journalctl -u kubelet --no-pager --utc \
    > "$HOST_LOGS_DIR/kubelet${SUFFIX}.log" 2>/dev/null || true
  limactl shell "$NODE" sudo journalctl -u crio --no-pager --utc \
    > "$HOST_LOGS_DIR/crio${SUFFIX}.log" 2>/dev/null || true
  # Always node-qualified (unlike kubelet/crio's unsuffixed primary) so a single-node
  # run's file name is unambiguous when compared side-by-side with a multi-node run's.
  KP_POD=$(kubectl --kubeconfig="$KUBECONFIG" get pods -n kube-system -l k8s-app=kube-proxy \
    --field-selector "spec.nodeName=$NODE" -o jsonpath='{.items[0].metadata.name}' 2>/dev/null || true)
  [ -z "$KP_POD" ] || kubectl --kubeconfig="$KUBECONFIG" logs -n kube-system "$KP_POD" --timestamps \
    > "$HOST_LOGS_DIR/kube-proxy-${NODE}.log" 2>/dev/null || true
done
limactl shell "$VM_NAME" sudo cat /tmp/kcm.log \
  > "$HOST_LOGS_DIR/kcm.log" 2>/dev/null || true
echo "Host logs: $HOST_LOGS_DIR"

# Fold the run-metrics sampler's artifacts (started by run-all.sh, still
# running here) into this run's own directory, same idea as host-logs above:
# a run whose operator forgot to babysit it still gets memory data. This is
# the "post-run" /metrics snapshot — taken here, before run-all.sh's own
# --profile branch (if any) stops the apiserver — and a copy
# of the RSS/ring-gauge CSVs as they stand right now (they keep growing after
# this copy since the sampler is still running; a --profile run re-copies the
# final state once it reaps the sampler for real).
bash scripts/conformance/sample-run-metrics.sh snapshot --workdir "$WORKDIR" --label post-run --vm "$VM_NAME"
MONITORING_DIR="$RUN_DIR/monitoring"
mkdir -p "$MONITORING_DIR"
[ -f "$WORKDIR/rss.csv" ]      && cp "$WORKDIR/rss.csv" "$MONITORING_DIR/rss.csv"
[ -f "$WORKDIR/vm-free.csv" ]  && cp "$WORKDIR/vm-free.csv" "$MONITORING_DIR/vm-free.csv"
[ -f "$WORKDIR/ring-age.csv" ] && cp "$WORKDIR/ring-age.csv" "$MONITORING_DIR/ring-age.csv"
cp "$WORKDIR"/metrics-*.prom "$MONITORING_DIR/" 2>/dev/null || true
cp "$WORKDIR"/kcm-metrics-*.prom "$MONITORING_DIR/" 2>/dev/null || true
echo "Monitoring artifacts: $MONITORING_DIR"

if [ "$UNPACK" -eq 1 ]; then
  UNPACK_DIR="$RUN_DIR"
  mkdir -p "$UNPACK_DIR"
  tar xzf "$OUTFILE" -C "$UNPACK_DIR"

  # Extract pod logs unconditionally — timed-out runs have no JUnit but their
  # pod logs are the primary diagnostic surface.
  POD_LOGS_DIR="$UNPACK_DIR/pod-logs"
  HAVE_POD_LOGS=0
  for NODE in "${NODES[@]}"; do
    EVAC_TARBALL="$WORKDIR/pod-logs-evacuation-${NODE}.tar.gz"
    if [ -f "$EVAC_TARBALL" ]; then
      mkdir -p "$POD_LOGS_DIR"
      tar -xzf "$EVAC_TARBALL" -C "$POD_LOGS_DIR" 2>/dev/null || true
      HAVE_POD_LOGS=1
    fi
  done

  JUNIT="$UNPACK_DIR/plugins/e2e/results/global/junit_01.xml"
  if [ -f "$JUNIT" ]; then
    read -r _ FAILURES < <(junit_spec_totals "$JUNIT")
    echo ""
    echo "=== Results summary ==="
    print_results_summary "$JUNIT" "$PASS"
    if [ "${FAILURES:-0}" -gt 0 ]; then
      echo ""
      echo "  Failing tests:"
      grep 'status="failed"' "$JUNIT" \
        | grep -o 'name="[^"]*"' \
        | sed 's/name="//;s/"$//' \
        | grep -v "BeforeSuite\|AfterSuite\|ReportBefore\|ReportAfter\|Synchronized" \
        | sed 's/^/    /'

      # Print container logs from the evacuated tarballs (extracted above, unconditionally).
      E2E_LOG="$UNPACK_DIR/plugins/e2e/results/global/e2e.log"
      if [ -f "$E2E_LOG" ] && [ "$HAVE_POD_LOGS" -eq 1 ]; then
        echo ""
        echo "  Pod logs from failed test namespaces:"
        FAIL_NAMESPACES=$(grep -oE 'namespace "[a-z0-9-]+"' "$E2E_LOG" | \
          awk '{print $2}' | tr -d '"' | sort -u | grep -v "^$\|^default$\|^kube-system$\|^sonobuoy$" | sed -n 1,5p)
        for NS in $FAIL_NAMESPACES; do
          find "$POD_LOGS_DIR/var/log/pods" -maxdepth 1 -type d -name "${NS}_*" 2>/dev/null | head -3 | while read -r POD_DIR; do
            echo "    --- ${POD_DIR##*/} ---"
            find "$POD_DIR" -name "*.log" | sort | while read -r LOG_FILE; do
              CONTAINER=$(basename "$(dirname "$LOG_FILE")")
              echo "      [container: $CONTAINER]"
              tail -30 "$LOG_FILE" | sed 's/^/        /'
            done
          done
        done
      fi
    fi
    echo "  Unpacked: $UNPACK_DIR"
  else
    echo "error: no junit at $JUNIT — the run produced no results" >&2; exit 1
  fi
fi
exit "$(sonobuoy_exit_code "$SONOBUOY_EXIT" "${FAILURES:-0}")"
