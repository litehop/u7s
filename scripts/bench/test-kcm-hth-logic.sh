#!/usr/bin/env bash
# Logic tests for the Rust-vs-Go KCM head-to-head harness: the per-process sampler against a fake
# /proc, the request-count parser, per-cell CPU/request deltas, and the per-mode aggregation. No VM.
set -uo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
# shellcheck source=scripts/bench/kcm-hth-lib.sh
. "$REPO/scripts/bench/kcm-hth-lib.sh"
set +e

PASS=0; FAIL=0
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
check() { # label expected actual
  if [ "$2" = "$3" ]; then PASS=$((PASS + 1)); echo "PASS: $1"
  else FAIL=$((FAIL + 1)); echo "FAIL: $1"; echo "  expected: $2"; echo "  actual:   $3"; fi
}

# Fake /proc. The stat comm field holds spaces and parens on purpose: utime/stime must be found after
# the LAST ") ", or a CPU figure silently comes from the wrong columns.
mkproc() { # pid comm pss_anon_kb anon_huge_kb pss_file_kb nfds utime stime
  mkdir -p "$T/proc/$1/fd"; echo "$2" > "$T/proc/$1/comm"
  local i; for i in $(seq "$6"); do : > "$T/proc/$1/fd/$i"; done
  printf 'Rss: 99999 kB\nPss: 88888 kB\nPss_Anon: %s kB\nPss_File: %s kB\nAnonHugePages: %s kB\n' "$3" "$5" "$4" > "$T/proc/$1/smaps_rollup"
  echo "$1 (a b) c) S 1 1 1 0 -1 4194560 100 0 0 0 $7 $8 0 0 20 0 1 0 5" > "$T/proc/$1/stat"
}
mkproc 10 kube-controller 40960 2048 8192 30 700 300
mkproc 20 u7s-apiserver 30720 0 4096 100 50 25
mkproc 30 u7s-kcm 6144 0 1024 26 40 10
mkproc 40 kubelet 55555 0 0 9 1 1
lines="$(KCM_MEM_PROC_ROOT="$T" kcm_proc_lines | sort)"
check "sampler reports go, rust and apiserver only, with Pss_Anon, AnonHugePages, Pss_File, fds and utime+stime" \
  $'apiserver 20 30720 0 4096 100 75\ngo 10 40960 2048 8192 30 1000\nrust 30 6144 0 1024 26 50' "$lines"

p="$(kcm_proc_json "go apiserver" <<<"$(grep -v "^rust" <<<"$lines")")"
check "a role missing from a required set is an error: a run without the Go KCM must not read as zero memory" "true" \
  "$(kcm_proc_json "go rust apiserver" <<<"$(grep -v "^rust" <<<"$lines")" >/dev/null 2>&1; [ $? -ne 0 ] && echo true)"
check "roles are summed per pid" "2" "$(printf 'go 1 100 0 0 5 10\ngo 2 200 0 0 7 20\napiserver 3 1 0 0 1 1\n' | kcm_proc_json "go apiserver" | jq '.go.pids')"
check "fds and ticks are summed across pids" "12 30" "$(printf 'go 1 100 0 0 5 10\ngo 2 200 0 0 7 20\napiserver 3 1 0 0 1 1\n' | kcm_proc_json "go apiserver" | jq -r '"\(.go.fds) \(.go.ticks)"')"
check "an unrequired absent role (rust in mode R) is simply not in the snapshot" "false" "$(jq 'has("rust")' <<<"$p")"

metrics='# TYPE apiserver_request_total counter
apiserver_request_total{code="201",group="",resource="pods",scope="resource",verb="create",version="v1",user="system:serviceaccount:kube-system:replicaset-controller"} 40
apiserver_request_total{code="200",group="",resource="pods",scope="resource",verb="get",version="v1",user="system:serviceaccount:kube-system:replicaset-controller"} 2
apiserver_request_total{user="system:kube-controller-manager",verb="get",code="200"} 5
apiserver_request_total{user="other",verb="get",code="200"} 900
apiserver_request_total{user="system:kube-scheduler",verb="update",code="200"} 700
apiserver_request_total{user="unauthenticated",code="401"} 3
apiserver_other_total{user="x"} 9'
rc="$(kcm_request_counts <<<"$metrics")"
check "request counts sum verbs per identity and keep other, so a KCM identity outside the allowlist is visible" '{"other":900,"system:kube-controller-manager":5,"system:serviceaccount:kube-system:replicaset-controller":42}' "$(jq -S -c . <<<"$rc")"
check "scheduler and unauthenticated traffic is dropped: it is workload load, not KCM load" "false" \
  "$(jq 'has("system:kube-scheduler") or has("unauthenticated")' <<<"$rc")"

s1='{"go":{"pss_anon_kb":10240,"anon_huge_kb":0,"pss_file_kb":2048,"fds":20,"ticks":1000},"apiserver":{"pss_anon_kb":30720,"anon_huge_kb":0,"pss_file_kb":0,"fds":90,"ticks":500}}'
s2='{"go":{"pss_anon_kb":20480,"anon_huge_kb":0,"pss_file_kb":2048,"fds":150,"ticks":1250},"apiserver":{"pss_anon_kb":31744,"anon_huge_kb":0,"pss_file_kb":0,"fds":95,"ticks":600}}'
s3='{"go":{"pss_anon_kb":12288,"anon_huge_kb":0,"pss_file_kb":2048,"fds":22,"ticks":1300},"apiserver":{"pss_anon_kb":31744,"anon_huge_kb":0,"pss_file_kb":0,"fds":95,"ticks":650}}'
cell="$(kcm_cell_json "[$s1,$s2,$s3,$s3]" 2 "$s1" '{"u":10,"other":0}' '{"u":70,"v":5,"other":999}' 50)"
check "CPU is the tick delta of the last sample against the baseline, in seconds" "3 1.5" "$(jq -r '"\(.procs.go.cpu_s) \(.procs.apiserver.cpu_s)"' <<<"$cell")"
check "Pss_Anon is the median of the final samples, not the burst peak, so a transient does not read as retained memory" "12" "$(jq '.procs.go.pss_anon_mib' <<<"$cell")"
check "the peak over all samples is kept separately" "20" "$(jq '.procs.go.pss_anon_peak_mib' <<<"$cell")"
check "fd peak is the maximum over all samples (the connection burst), the final fds the median" "150 22" "$(jq -r '"\(.procs.go.fds_peak) \(.procs.go.fds)"' <<<"$cell")"
check "requests are the per-user count delta (a user first seen after the baseline counts from zero) without other, whose traffic is the kubelet and kubectl" "65 1.3" "$(jq -r '"\(.requests.total) \(.requests.per_s)"' <<<"$cell")"
cell0="$(kcm_cell_json "[$s3]" 1 '{}' '{}' '{}' 10)"
check "a fresh-process cell (empty baseline) reports the process's whole CPU, which is the startup cost of a restart" "13" "$(jq '.procs.go.cpu_s' <<<"$cell0")"

mk() { # mode go_mib rust_mib go_cpu rust_cpu req_total
  local c; c="$(jq -n -c --argjson g "$2" --argjson r "$3" --argjson gc "$4" --argjson rc "$5" --argjson q "$6" \
    '{window_s: 100, procs: ({go: {pss_anon_mib: $g, pss_anon_peak_mib: $g, anon_huge_mib: 0, pss_file_mib: 1, fds: 20, fds_peak: 30, cpu_s: $gc}, apiserver: {pss_anon_mib: 30, pss_anon_peak_mib: 30, anon_huge_mib: 0, pss_file_mib: 0, fds: 90, fds_peak: 90, cpu_s: 5}}
      + (if $r > 0 then {rust: {pss_anon_mib: $r, pss_anon_peak_mib: $r, anon_huge_mib: 0, pss_file_mib: 1, fds: 26, fds_peak: 26, cpu_s: $rc}} else {} end)),
      requests: {total: $q, per_s: ($q / 100), by_user: {}}}')"
  jq -n -c --arg m "$1" --argjson c "$c" '{kcm_mode: $m, cells: {burst: $c}}'
}
mkdir -p "$T/agg"
i=0; for v in "R 40 0 10 0 1000" "R 44 0 12 0 1100" "R 42 0 11 0 900" "H 20 6 4 2 1000" "H 22 8 5 2 1200" "H 21 7 4 3 1100"; do
  set -- $v; i=$((i + 1)); mk "$@" > "$T/agg/$i.json"
done
agg="$(kcm_hth_aggregate "$T"/agg/*.json)"
check "run counts are recorded per mode" '{"H":3,"R":3}' "$(jq -S -c .runs <<<"$agg")"
check "KCM-side Pss_Anon of RS is Go residual plus Rust, medians over runs: the comparison is on the total, not on either process" "42 28" \
  "$(jq -r '"\(.cells.burst.R.kcm_pss_anon_mib.median) \(.cells.burst.H.kcm_pss_anon_mib.median)"' <<<"$agg")"
check "KCM-side CPU adds Go and Rust" "11 7" "$(jq -r '"\(.cells.burst.R.kcm_cpu_s.median) \(.cells.burst.H.kcm_cpu_s.median)"' <<<"$agg")"
check "noise is reported as min and max over runs" "40 44" "$(jq -r '"\(.cells.burst.R.kcm_pss_anon_mib.min) \(.cells.burst.R.kcm_pss_anon_mib.max)"' <<<"$agg")"
md="$(kcm_hth_markdown <<<"$agg")"
check "the table puts G (Go, 42) next to RS (Rust+Go residual, 28) with their ratio, so the answer reads off one row" "| KCM-side Pss_Anon MiB (Go + Rust) | 42 (40-44) | 28 (26-30) | 0.67 |" \
  "$(grep -F 'KCM-side Pss_Anon MiB' <<<"$md")"
check "a mode without the Rust process reports it as 0 rather than failing" "0" "$(jq '.cells.burst.R.rust_pss_anon_mib.median' <<<"$agg")"

check "the sts manifest is Parallel, or 2000 pods are created one at a time and the cell measures something else" "Parallel 2000" \
  "$(kcm_sts_manifest 2000 | jq -r '"\(.spec.podManagementPolicy) \(.spec.replicas)"')"
allcells='{"idle":{},"dep250":{},"sts250":{},"restart1":{},"restart2":{},"sts2000":{}}'
check "a run with all six cells passes the completeness gate" "ok" "$(kcm_missing_cells "$allcells" >/dev/null && echo ok)"
check "a run lacking sts2000 is rejected and names it, or a truncated run would be aggregated as if complete" "sts2000" \
  "$(kcm_missing_cells "$(jq -c 'del(.sts2000)' <<<"$allcells")" 2>/dev/null)"
check "a run lacking a restart cell is rejected" "restart2" "$(kcm_missing_cells "$(jq -c 'del(.restart2)' <<<"$allcells")" 2>/dev/null)"
check "THP never is accepted" "ok" "$(kcm_thp_is_off 'always madvise [never]' && echo ok)"
check "THP madvise is rejected, or the numbers are 2 MiB-quantised" "off-not" "$(kcm_thp_is_off 'always [madvise] never' || echo off-not)"

echo "kcm-hth logic:$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
