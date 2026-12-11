#!/usr/bin/env bash
# Logic tests for the KCM memory harness: the Pss_Anon sampler against a fake /proc, median and
# R/T aggregation, the kcm-mem.json shape, and the R/T mode transform of the installed unit.
# No VM needed.
set -uo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
# shellcheck source=scripts/bench/kcm-mem-lib.sh
. "$REPO/scripts/bench/kcm-mem-lib.sh"
# shellcheck source=scripts/conformance/kcm-mode.sh
. "$REPO/scripts/conformance/kcm-mode.sh"
set +e

PASS=0; FAIL=0
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
check() { # label expected actual
  if [ "$2" = "$3" ]; then PASS=$((PASS + 1)); echo "PASS: $1"
  else FAIL=$((FAIL + 1)); echo "FAIL: $1"; echo "  expected: $2"; echo "  actual:   $3"; fi
}

# Fake /proc: kcm (pid 10), apiserver (pid 20), an unrelated process, and a pid whose
# smaps_rollup is unreadable. Pss and Pss_File must not leak into Pss_Anon.
mkproc() { # pid comm pss_anon_kb
  mkdir -p "$T/proc/$1"; echo "$2" > "$T/proc/$1/comm"
  printf 'Rss:               99999 kB\nPss:               88888 kB\nPss_Anon:          %s kB\nPss_File:          77777 kB\nPss_Shmem:             0 kB\n' "$3" > "$T/proc/$1/smaps_rollup"
}
mkproc 10 kube-controller 40960
mkproc 20 u7s-apiserver 30720
mkproc 30 kubelet 55555
mkdir -p "$T/proc/40"; echo kube-controller > "$T/proc/40/comm"

sample="$(KCM_MEM_PROC_ROOT="$T" kcm_sample_procs)"
check "sampler reads Pss_Anon, not Pss/Rss/Pss_File, so file-backed binary pages cannot mask the KCM saving" \
  $'kcm 10 40960\napiserver 20 30720' "$sample"
check "sampler skips processes outside the KCM/apiserver set and unreadable smaps_rollup" "2" "$(wc -l <<<"$sample" | tr -d ' ')"
check "kB are reported as MiB per process" "40.00 30.00" "$(kcm_parse_sample <<<"$sample")"
check "several pids of one component are summed" "3.00 2.00" "$(printf 'kcm 1 1024\nkcm 2 2048\napiserver 3 2048\n' | kcm_parse_sample)"
printf 'kcm 1 1024\n' | kcm_parse_sample >/dev/null 2>&1
check "a stage without the apiserver is an error, not a zero: a missing process must not read as a saving" "1" "$?"

check "median of an odd count" "7" "$(printf '9\n7\n3\n' | kcm_median)"
check "median of an even count is the mean of the middle two" "6" "$(printf '10\n2\n8\n4\n' | kcm_median)"

run() { # mode idle_kcm wp_kcm idle_api wp_api [burst_kcm, default wp_kcm]
  local st; st="$(jq -n -c --argjson ik "$2" --argjson wk "$3" --argjson ia "$4" --argjson wa "$5" --argjson bk "${6:-$3}" \
    '{idle: {kcm_mib: $ik, apiserver_mib: $ia}, wordpress: {kcm_mib: $wk, apiserver_mib: $wa}, burst: {kcm_mib: $bk, apiserver_mib: $wa}}')"
  kcm_mem_json "$1" "--controllers=x" 0 deadbeef 0 2026-11-25 '{"name":"vm"}' '{"os":"h"}' "$st"
}
mkdir -p "$T/pass" "$T/fail" "$T/passb" "$T/failb"
# R medians 40/42 (runs 40,44,38 / 42,45,41); T medians 33/35 (33,31,36 / 35,34,38). apiserver is not a gate input.
i=0; for v in "R 40 42" "R 44 45" "R 38 41" "T 33 35" "T 31 34" "T 36 41"; do
  set -- $v; i=$((i + 1)); run "$1" "$2" "$3" 28 30 > "$T/pass/$i.json"
done
agg="$(kcm_aggregate "$T"/pass/*.json)"
check "idle R median over 3 runs" "40" "$(jq '.stages.idle.R.kcm_mib' <<<"$agg")"
check "wordpress T median over 3 runs" "35" "$(jq '.stages.wordpress.T.kcm_mib' <<<"$agg")"
check "R-T is the difference of medians, not of means" "7" "$(jq '.stages.wordpress.kcm_diff_mib' <<<"$agg")"
check "Phase 0 passes when every stage differs by at least 5 MiB" "true" "$(jq '.phase0_pass' <<<"$agg")"
check "run counts are recorded per mode" '{"R":3,"T":3}' "$(jq -c '.runs' <<<"$agg")"

i=0; for v in "R 40 42" "R 44 45" "R 38 41" "T 33 41" "T 31 40" "T 36 41"; do
  set -- $v; i=$((i + 1)); run "$1" "$2" "$3" 28 30 > "$T/fail/$i.json"
done
agg="$(kcm_aggregate "$T"/fail/*.json)"
check "Phase 0 fails when one stage saves under 5 MiB even if the other passes" "false" "$(jq '.phase0_pass' <<<"$agg")"

i=0; for v in "R 40 42 46" "R 44 45 47" "R 38 41 45" "T 33 35 38" "T 31 34 36" "T 36 41 44"; do
  set -- $v; i=$((i + 1)); run "$1" "$2" "$3" 28 30 "$4" > "$T/passb/$i.json"
done
i=0; for v in "R 40 42 46" "R 44 45 47" "R 38 41 45" "T 33 35 44" "T 31 34 43" "T 36 41 45"; do
  set -- $v; i=$((i + 1)); run "$1" "$2" "$3" 28 30 "$4" > "$T/failb/$i.json"
done
agg="$(kcm_aggregate "$T"/passb/*.json)"
check "burst R and T medians are aggregated and gate-passing at 7 MiB" "46 38 true" \
  "$(jq -r '"\(.stages.burst.R.kcm_mib) \(.stages.burst.T.kcm_mib) \(.phase0_pass)"' <<<"$agg")"
agg="$(kcm_aggregate "$T"/failb/*.json)"
check "Phase 0 fails when only the burst stage saves under 5 MiB: the gate needs all three stages" "false" "$(jq '.phase0_pass' <<<"$agg")"
check "the failing burst diff is reported on the burst stage" "true" "$(jq '.stages.burst.kcm_diff_mib < 5 and .stages.idle.kcm_diff_mib >= 5' <<<"$agg")"

check "the gate has exactly idle, wordpress and burst stages" "idle wordpress burst" "$KCM_MEM_STAGES"
for s in $KCM_MEM_STAGES; do
  check "kcm-mem-run.sh writes the $s stage, otherwise the A/B silently passes without it" "1" \
    "$(grep -c -E "$s: \\\$[a-z]" "$REPO/scripts/bench/kcm-mem-run.sh")"
done
check "kcm-mem-run.sh applies the burst manifest, otherwise the burst stage samples WordPress alone" "1" \
  "$(grep -c -E '^kcm_burst_manifest \| k apply -f -' "$REPO/scripts/bench/kcm-mem-run.sh")"
check "kcm-mem-run.sh waits for every burst replica ready: Deployment Available passes at 38/50 and samples mid-start" "1" \
  "$(grep -c -E 'readyReplicas.*\}' "$REPO/scripts/bench/kcm-mem-run.sh")"
check "the burst wait compares against the full replica count, not a Deployment condition" "2" \
  "$(grep -c -E '\-ge "\$KCM_MEM_BURST_REPLICAS"' "$REPO/scripts/bench/kcm-mem-run.sh")"
burst="$(kcm_burst_manifest)"
check "burst deploys the gate's 50 pause pods" "50 registry.k8s.io/pause:3.10" \
  "$(jq -r '"\(.spec.replicas) \(.spec.template.spec.containers[0].image)"' <<<"$burst")"
check "burst replica count is overridable" "5" "$(kcm_burst_manifest 5 | jq '.spec.replicas')"
check "burst pods are the Deployment's own, so the Deployment and ReplicaSet controllers are exercised" "true" \
  "$(jq '.kind == "Deployment" and (.spec.selector.matchLabels == .spec.template.metadata.labels)' <<<"$burst")"

j="$(cat "$T/pass/1.json")"
check "kcm-mem.json carries the schema version" "1" "$(jq '.schema_version' <<<"$j")"
check "run-meta fields are present: mode, ported list, sha, vm, host" \
  'true' "$(jq '(.kcm_mode == "R") and (.ported_controllers == []) and (.git_sha == "deadbeef") and has("vm") and has("host") and has("kcm_restarts")' <<<"$j")"

jp="$(kcm_mem_json H "--controllers=x" 0 deadbeef 0 2026-11-25 '{"name":"vm"}' '{"os":"h"}' '{}' "endpoints-controller,job-controller")"
check "mode H records the ported list, so a result can be tied to what u7s-kcm owned" "endpoints-controller job-controller" "$(jq -r '.ported_controllers | join(" ")' <<<"$jp")"

golden="$(cat "$REPO/scripts/testdata/install-golden-ipv4/u7s-kcm.allow0.ExecStart")"
check "R writes no drop-in, so the shipped unit is what runs" "" "$(printf '%s\n' "$golden" | kcm_mode_dropin R)"
t_body="$(printf '%s\n' "$golden" | kcm_mode_dropin T)"
check "T drop-in resets ExecStart before redefining it (systemd would otherwise reject two ExecStart)" \
  $'[Service]\nExecStart=' "$(sed -n '1,2p' <<<"$t_body")"
want="${golden/ --allocate-node-cidrs=true/,$KCM_TRIM_EXCLUDE --allocate-node-cidrs=true}"
check "T keeps the shipped ExecStart and only appends exclusions to --controllers" "$want" "$(sed -n '3p' <<<"$t_body")"
check "T excludes all 12 install.sh default-disabled controllers" "12" \
  "$(sed -n '3p' <<<"$t_body" | grep -o -e ',-[a-z-]*-controller' | sort -u | grep -c -v -e clusterrole-aggregation -e service-cidr)"
check "T keeps HPA: README.md documents it as supported, so the trim must not drop it" "0" \
  "$(grep -c -e '-horizontal-pod-autoscaler-controller' <<<"$t_body" || true)"
printf '%s\n' "$golden" | kcm_mode_dropin X >/dev/null 2>&1
check "an unknown mode is rejected" "2" "$?"

# Exit-time revert: a fake VM whose drop-in is a file under $T. The stubbed limactl maps the
# drop-in path into $T and ignores everything else (systemctl).
FAKE_VM="$T/vm"; mkdir -p "$FAKE_VM"
kcm_revert_probe() { # signal|exit
  rm -rf "$FAKE_VM"; mkdir -p "$FAKE_VM"
  (
    limactl() { shift 2; [ "$1" = sudo ] && shift; [ "$1" = rm ] && rm -f "$FAKE_VM/dropin"; return 0; }
    KCM_DROPIN=/x
    kcm_mode_revert_on_exit fakevm
    : > "$FAKE_VM/dropin"
    [ "$1" = signal ] && kill -TERM $BASHPID
    exit 0
  ) 2>/dev/null
  [ -e "$FAKE_VM/dropin" ] && echo present || echo absent
}
check "an A/B run that ends normally leaves no KCM drop-in (mode R), so the next install.sh boots the shipped KCM" \
  absent "$(kcm_revert_probe exit)"
check "an A/B run killed by TERM leaves no KCM drop-in (mode R), so an interrupted run cannot leak the trim" \
  absent "$(kcm_revert_probe signal)"
kcm_hang_probe() {
  local start=$SECONDS
  (
    limactl() { sleep 60; }
    KCM_REVERT_TIMEOUT_S=2
    kcm_mode_revert_on_exit deadvm
    exit 0
  ) 2>"$T/hang.err"
  echo "$((SECONDS - start))"
}
hang_s="$(kcm_hang_probe)"
[ "$hang_s" -lt 20 ]
check "a dead VM (limactl hangs) cannot hang the exit-trap revert past KCM_REVERT_TIMEOUT_S, so a driver never wedges at exit (took ${hang_s}s)" "0" "$?"
grep -q "revert to R timed out" "$T/hang.err"
check "an expired revert warns, so the operator knows teardown must clear the drop-in" "0" "$?"
grep -q '^kcm_mode_revert_on_exit "\$VM"$' "$REPO/scripts/bench/kcm-mem-ab.sh"
check "kcm-mem-ab.sh installs the revert before its first run" "0" "$?"

# Leave-one-out table: savings are measured against the median of the interleaved baselines, and
# the baseline spread is reported so a "saving" inside the noise is not read as one.
loo="$(printf '%s\n' '{"controller":"R","kcm_mib":40.0}' '{"controller":"a","kcm_mib":37.0}' \
  '{"controller":"R","kcm_mib":42.0}' '{"controller":"b","kcm_mib":41.5}' '{"controller":"R","kcm_mib":41.0}' | kcm_loo_table)"
check "baseline is the median of the R rows" "41" "$(jq -r .baseline_mib <<<"$loo")"
check "the R rows' spread is the noise floor" "2" "$(jq -r .baseline_spread_mib <<<"$loo")"
check "rows are ordered by saving and R rows are not listed" "a b" "$(jq -r '[.rows[].controller] | join(" ")' <<<"$loo")"
check "saving is baseline minus the run (a negative one is kept, not clamped)" "4 -0.5" "$(jq -r '[.rows[].saved_mib | tostring] | join(" ")' <<<"$loo")"
check "KCM_TRIM_EXCLUDE from the environment replaces the default trim, so the sweep excludes exactly one controller" \
  "ExecStart=x --controllers=*,-only-this y" "$(KCM_TRIM_EXCLUDE=-only-this bash -c '. "$1"; echo "ExecStart=x --controllers=* y" | kcm_trim_execstart' _ "$REPO/scripts/conformance/kcm-mode.sh")"

mkproc 50 u7s-kcm 6144
check "u7s-kcm counts as KCM-side anon: H must be gated on Go plus Rust, not Go alone" "46.00 30.00" \
  "$(KCM_MEM_PROC_ROOT="$T" kcm_sample_procs | kcm_parse_sample)"

mkdir -p "$T/gate"
# R 40/42/46, H 38/41/45 (total), T 36/38/42; third R/H run varies so medians differ from means.
i=0; for v in "R 40 42 46" "R 44 45 47" "R 38 41 45" "H 38 41 45" "H 39 40 44" "H 41 44 48" "T 36 38 42" "T 35 37 41" "T 37 39 43"; do
  set -- $v; i=$((i + 1)); run "$1" "$2" "$3" 28 30 "$4" > "$T/gate/$i.json"
done
g="$(kcm_gate "$T"/gate/*.json)"
check "H-R is the difference of medians per stage" "-1 -1 -1" "$(jq -r '[.stages.idle.hr_diff_mib, .stages.wordpress.hr_diff_mib, .stages.burst.hr_diff_mib] | map(tostring) | join(" ")' <<<"$g")"
check "total gate passes when H is not above R at any stage" "PASS" "$(jq -r .total_gate <<<"$g")"
check "cumulative cap fails when H's KCM-side anon exceeds the trimmed Go KCM: Phase 4 would not shrink the KCM" "FAIL" "$(jq -r .cumulative_cap <<<"$g")"
mkdir -p "$T/gate2"
i=0; for v in "R 40 42 46" "R 44 45 47" "R 38 41 45" "H 42 44 48" "H 43 45 49" "H 41 43 47"; do
  set -- $v; i=$((i + 1)); run "$1" "$2" "$3" 28 30 "$4" > "$T/gate2/$i.json"
done
check "H above R by at most 3 on 3 runs is INCONCLUSIVE, not a pass" "INCONCLUSIVE" "$(jq -r .total_gate <<<"$(kcm_gate "$T"/gate2/*.json)")"
mkdir -p "$T/gate3"
i=0; for v in "R 40 42 46" "R 44 45 47" "R 38 41 45" "H 48 50 54" "H 49 51 55" "H 47 49 53"; do
  set -- $v; i=$((i + 1)); run "$1" "$2" "$3" 28 30 "$4" > "$T/gate3/$i.json"
done
check "H above R by more than 3 on 3 runs fails" "FAIL" "$(jq -r .total_gate <<<"$(kcm_gate "$T"/gate3/*.json)")"

# Threshold boundaries, one case per edge. gate_case builds n R runs at r MiB and n H runs at h MiB
# (all stages), apiserver anon R_api / H_api, and optionally n T runs at t MiB; prints the gate JSON.
gate_case() { # n r h r_api h_api [t]
  local d k; d="$(mktemp -d "$T/gc.XXXXXX")"
  mkdir -p "$d"
  for k in $(seq "$1"); do
    run R "$2" "$2" "$4" "$4" > "$d/r$k.json"
    run H "$3" "$3" "$5" "$5" > "$d/h$k.json"
    [ -n "${6:-}" ] && run T "$6" "$6" "$4" "$4" > "$d/t$k.json"
  done
  kcm_gate "$d"/*.json
}
tg() { jq -r .total_gate <<<"$1"; }
check "5 runs, H-R exactly 0 passes: equal memory is not a regression" "PASS" "$(tg "$(gate_case 5 40 40 28 28)")"
check "5 runs, H-R just above 0 fails: with 5 runs there is no inconclusive band" "FAIL" "$(tg "$(gate_case 5 40 40.5 28 28)")"
check "5 runs, H-R of 3 fails (the 3-run INCONCLUSIVE band does not apply)" "FAIL" "$(tg "$(gate_case 5 40 43 28 28)")"
check "5 runs, H below R passes" "PASS" "$(tg "$(gate_case 5 40 38 28 28)")"
check "3 runs, H-R exactly 0 passes" "PASS" "$(tg "$(gate_case 3 40 40 28 28)")"
check "3 runs, H-R just above 0 is INCONCLUSIVE: extend to 5 runs" "INCONCLUSIVE" "$(tg "$(gate_case 3 40 40.5 28 28)")"
check "3 runs, H-R exactly 3 is still INCONCLUSIVE (FAIL is strictly above 3)" "INCONCLUSIVE" "$(tg "$(gate_case 3 40 43 28 28)")"
check "3 runs, H-R just above 3 fails" "FAIL" "$(tg "$(gate_case 3 40 43.1 28 28)")"
ag() { jq -r .apiserver_growth_ok <<<"$1"; }
check "apiserver growth of exactly 2 MiB passes" "true" "$(ag "$(gate_case 3 40 40 28 30)")"
check "apiserver growth above 2 MiB fails: u7s-kcm must not push cost onto the apiserver" "false" "$(ag "$(gate_case 3 40 40 28 30.01)")"
check "apiserver shrinkage passes" "true" "$(ag "$(gate_case 3 40 40 28 20)")"
cc() { jq -r .cumulative_cap <<<"$1"; }
check "cumulative cap passes when H equals T" "PASS" "$(cc "$(gate_case 3 40 36 28 28 36)")"
check "cumulative cap fails when H is just above T" "FAIL" "$(cc "$(gate_case 3 40 36.5 28 28 36)")"
check "cumulative cap is absent without T runs" "null" "$(cc "$(gate_case 3 40 36 28 28)")"

echo "kcm-mem logic:$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
