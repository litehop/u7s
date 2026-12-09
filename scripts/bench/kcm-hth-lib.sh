#!/usr/bin/env bash
# Pure logic for the Rust-vs-Go KCM head-to-head harness (kcm-hth-run.sh, kcm-hth-ab.sh). Sourced; no
# VM access except kcm_snapshot. Needs jq. Modes are the ones of kcm-mem-run.sh: R = the Go KCM as
# install.sh ships it (the report calls it G), H = the ported controllers in u7s-kcm and the rest in
# the Go KCM (RS).
#
# hth.json (schema_version 1), one per run:
#   kcm_mode R|H, kcm_controllers, rust_controllers, thp, git_sha, git_dirty, date, vm {...}, host {...},
#   cells: {<cell>: {window_s, procs: {go|rust|apiserver: {pss_anon_mib, pss_anon_peak_mib, anon_huge_mib,
#   pss_file_mib, fds, fds_peak, cpu_s}}, requests: {total, per_s, by_user}}}

KCM_HTH_SCHEMA_VERSION=1
KCM_HTH_CLK_TCK=100

# Runs in the VM as root. Prints "<role> <pid> <Pss_Anon kB> <AnonHugePages kB> <Pss_File kB> <fds> <utime+stime ticks>"
# for the Go KCM (go), u7s-kcm (rust) and the apiserver. $KCM_MEM_PROC_ROOT prefixes /proc (tests).
kcm_proc_lines() {
  local d c role s t fds r="${KCM_MEM_PROC_ROOT:-}"
  for d in "$r"/proc/[0-9]*; do
    { read -r c < "$d/comm"; } 2>/dev/null || continue
    case "$c" in
      kube-controller) role=go ;;
      u7s-kcm) role=rust ;;
      u7s-apiserver) role=apiserver ;;
      *) continue ;;
    esac
    s="$(awk '/^Pss_Anon:/ { a = $2 } /^AnonHugePages:/ { h = $2 } /^Pss_File:/ { f = $2 } END { if (a == "") exit 1; print a, h + 0, f + 0 }' "$d/smaps_rollup" 2>/dev/null)" || continue
    t="$(sed -E 's/^.*\) //' "$d/stat" 2>/dev/null | awk '{ print $12 + $13 }')"
    [ -n "$t" ] || continue
    fds="$(ls "$d/fd" 2>/dev/null | wc -l | tr -d ' ')"
    echo "$role ${d##*/} $s $fds $t"
  done
}

# stdin: kcm_proc_lines. $1: the roles that must be present (space-separated). stdout: one JSON object,
# role -> {pids, pss_anon_kb, anon_huge_kb, pss_file_kb, fds, ticks}, summed over the role's pids.
# Fails when a required role is absent: a cell without a process is not a measurement.
kcm_proc_json() {
  jq -R -s -c --arg need "$1" '
    [split("\n")[] | select(length > 0) | split(" ")] as $rows
    | ($rows | group_by(.[0]) | map({key: .[0][0], value: {pids: length,
        pss_anon_kb: (map(.[2] | tonumber) | add), anon_huge_kb: (map(.[3] | tonumber) | add),
        pss_file_kb: (map(.[4] | tonumber) | add), fds: (map(.[5] | tonumber) | add), ticks: (map(.[6] | tonumber) | add)}})
      | from_entries) as $p
    | ($need | split(" ") | map(select(length > 0))) as $req
    | ($req | map(select($p[.] == null))) as $missing
    | if ($missing | length) > 0 then error("missing process: \($missing | join(" "))") else $p end'
}

# stdin: the apiserver /metrics text. stdout: {<user label>: count} summed over verb/resource/code, for
# every user but the scheduler and unauthenticated (the apiserver bounds the label to the KCM identities,
# the scheduler, "other" and "unauthenticated"). "other" is kept so a KCM identity missing from the allowlist
# is visible, but kcm_cell_json does not count it as KCM load.
kcm_request_counts() {
  awk '
    /^apiserver_request_total\{/ {
      if (match($0, /user="[^"]*"/)) { u = substr($0, RSTART + 6, RLENGTH - 7); n[u] += $NF }
    }
    END { for (u in n) printf "%s %d\n", u, n[u] }' \
  | jq -R -s -c '[split("\n")[] | select(length > 0) | split(" ")
      | select(.[0] != "unauthenticated" and .[0] != "system:kube-scheduler")
      | {key: .[0], value: (.[1] | tonumber)}] | from_entries'
}

# $1 vm, $2 required roles. stdout: one snapshot JSON (kcm_proc_json) of the VM now.
kcm_snapshot() {
  limactl shell "$1" sudo bash -c "$(declare -f kcm_proc_lines); kcm_proc_lines" | kcm_proc_json "$2"
}

# $1 kubeconfig. stdout: kcm_request_counts of the apiserver now.
kcm_request_snapshot() {
  kubectl --kubeconfig "$1" get --raw /metrics | kcm_request_counts
}

# $1 samples (JSON array of snapshots taken during the cell, in time order), $2 final sample count,
# $3 baseline snapshot (JSON object, or {} for a cell that starts with a fresh process: CPU is then the
# process's whole life), $4 request counts before, $5 after, $6 window seconds.
# Pss_Anon/AnonHugePages/Pss_File/fds are medians of the last $2 samples; *_peak are maxima over all
# samples; cpu_s is the tick delta of the last sample against the baseline.
kcm_cell_json() {
  jq -n -c --argjson s "$1" --argjson nf "$2" --argjson b "$3" --argjson rb "$4" --argjson ra "$5" --argjson w "$6" --argjson tck "$KCM_HTH_CLK_TCK" '
    def median: sort | if length == 0 then null elif length % 2 == 1 then .[length / 2 | floor] else (.[length / 2 - 1] + .[length / 2]) / 2 end;
    def mib: . / 1024 * 100 | round / 100;
    ($s | .[-$nf:]) as $f
    | ($s[-1] | keys) as $roles
    | {window_s: $w,
       procs: ($roles | map(. as $r | {key: $r, value: {
         pss_anon_mib: ([$f[][$r].pss_anon_kb] | median | mib),
         pss_anon_peak_mib: ([$s[][$r].pss_anon_kb] | max | mib),
         anon_huge_mib: ([$f[][$r].anon_huge_kb] | median | mib),
         pss_file_mib: ([$f[][$r].pss_file_kb] | median | mib),
         fds: ([$f[][$r].fds] | median),
         fds_peak: ([$s[][$r].fds] | max),
         cpu_s: ((($s[-1][$r].ticks - ($b[$r].ticks // 0)) / $tck) * 100 | round / 100)}}) | from_entries),
       requests: (($ra | to_entries | map({key, value: (.value - ($rb[.key] // 0))}) | from_entries) as $d
         | ([$d | del(.other)[]] | add // 0) as $t
         | {total: $t, per_s: (($t / $w) * 100 | round / 100), by_user: $d})}'
}

KCM_HTH_CELLS="idle dep250 sts250 restart1 restart2 sts2000"

# $1 contents of the THP enabled file. Succeeds only when the active setting is never.
kcm_thp_is_off() {
  case "$1" in *"[never]"*) return 0 ;; *) return 1 ;; esac
}

# $1 cells JSON object. Prints the expected cells it lacks; fails if any are missing.
kcm_missing_cells() {
  local c m=""
  for c in $KCM_HTH_CELLS; do
    jq -e --arg c "$c" 'has($c)' <<<"$1" >/dev/null || m="$m $c"
  done
  [ -z "$m" ] || { echo "${m# }"; return 1; }
}

# $1 replicas. stdout: a Parallel StatefulSet of that many pause pods, app=kcm-hth-sts.
kcm_sts_manifest() {
  jq -n -c --argjson n "$1" \
    '{apiVersion: "apps/v1", kind: "StatefulSet", metadata: {name: "kcm-hth-sts", namespace: "default"},
      spec: {replicas: $n, serviceName: "kcm-hth-sts", podManagementPolicy: "Parallel",
        selector: {matchLabels: {app: "kcm-hth-sts"}},
        template: {metadata: {labels: {app: "kcm-hth-sts"}},
          spec: {containers: [{name: "pause", image: "registry.k8s.io/pause:3.10"}]}}}}'
}

# $1 replicas. stdout: a Deployment of that many pause pods, app=kcm-hth-dep.
kcm_dep_manifest() {
  jq -n -c --argjson n "$1" \
    '{apiVersion: "apps/v1", kind: "Deployment", metadata: {name: "kcm-hth-dep", namespace: "default"},
      spec: {replicas: $n, selector: {matchLabels: {app: "kcm-hth-dep"}},
        template: {metadata: {labels: {app: "kcm-hth-dep"}},
          spec: {containers: [{name: "pause", image: "registry.k8s.io/pause:3.10"}]}}}}'
}

# $@ hth.json files. stdout: per cell and mode, per metric {median, min, max, n}. KCM-side metrics are the
# Go KCM plus u7s-kcm; the min/max are the run-to-run noise.
kcm_hth_aggregate() {
  jq -s '
    def median: sort | if length == 0 then null elif length % 2 == 1 then .[length / 2 | floor] else (.[length / 2 - 1] + .[length / 2]) / 2 end;
    def r2: . * 100 | round / 100;
    def side($c; $f): [($c.procs.go // {})[$f], ($c.procs.rust // {})[$f]] | map(. // 0) | add;
    def metrics($c): {
      kcm_pss_anon_mib: side($c; "pss_anon_mib"), kcm_pss_anon_peak_mib: side($c; "pss_anon_peak_mib"),
      kcm_anon_huge_mib: side($c; "anon_huge_mib"), kcm_pss_file_mib: side($c; "pss_file_mib"),
      kcm_fds: side($c; "fds"), kcm_fds_peak: side($c; "fds_peak"), kcm_cpu_s: side($c; "cpu_s"),
      go_pss_anon_mib: ($c.procs.go.pss_anon_mib // 0), rust_pss_anon_mib: ($c.procs.rust.pss_anon_mib // 0),
      go_cpu_s: ($c.procs.go.cpu_s // 0), rust_cpu_s: ($c.procs.rust.cpu_s // 0),
      api_pss_anon_mib: $c.procs.apiserver.pss_anon_mib, api_cpu_s: $c.procs.apiserver.cpu_s,
      req_total: $c.requests.total, req_per_s: $c.requests.per_s, created_s: ($c.created_s // 0), window_s: $c.window_s};
    . as $all
    | ([.[].cells | keys[]] | unique) as $cells
    | {runs: (group_by(.kcm_mode) | map({key: .[0].kcm_mode, value: length}) | from_entries),
       cells: ($cells | map(. as $cell | {key: $cell, value: (
         [$all[] | select(.cells[$cell] != null) | {mode: .kcm_mode, m: metrics(.cells[$cell])}]
         | group_by(.mode)
         | map(. as $g | {key: $g[0].mode, value: ($g[0].m | keys | map(. as $k | ([$g[].m[$k]]) as $v
             | {key: $k, value: {median: ($v | median | r2), min: ($v | min | r2), max: ($v | max | r2), n: ($v | length)}}) | from_entries)})
         | from_entries)}) | from_entries)}
  ' "$@"
}

# stdin: kcm_hth_aggregate output. stdout: one markdown table per cell, G (mode R) against RS (mode H),
# each as "median (min-max)", plus RS/G of the medians.
kcm_hth_markdown() {
  jq -r '
    def f: if . == null then "-" else tostring end;
    def cellv: "\(.median | f) (\(.min | f)-\(.max | f))";
    def ratio($g; $h): if $g == null or $h == null or $g.median == 0 then "-" else (($h.median / $g.median) * 100 | round / 100 | tostring) end;
    [["kcm_pss_anon_mib", "KCM-side Pss_Anon MiB (Go + Rust)"], ["go_pss_anon_mib", "- Go KCM Pss_Anon MiB"], ["rust_pss_anon_mib", "- u7s-kcm Pss_Anon MiB"],
     ["kcm_pss_anon_peak_mib", "KCM-side Pss_Anon peak MiB"], ["kcm_anon_huge_mib", "KCM-side AnonHugePages MiB"], ["kcm_pss_file_mib", "KCM-side Pss_File MiB"],
     ["kcm_fds", "KCM-side fds (final)"], ["kcm_fds_peak", "KCM-side fds (peak)"], ["kcm_cpu_s", "KCM-side CPU s"], ["go_cpu_s", "- Go KCM CPU s"], ["rust_cpu_s", "- u7s-kcm CPU s"],
     ["req_total", "KCM requests (total)"], ["req_per_s", "KCM requests/s over the window"], ["created_s", "s until all pods exist"], ["window_s", "window s"],
     ["api_pss_anon_mib", "apiserver Pss_Anon MiB"], ["api_cpu_s", "apiserver CPU s"]] as $rows
    | .cells | to_entries[]
    | "### \(.key)\n\n| metric | G | RS | RS/G |\n|---|---|---|---|",
      (.value as $c | $rows[] | "| \(.[1]) | \($c.R[.[0]] | cellv) | \($c.H[.[0]] | cellv) | \(ratio($c.R[.[0]]; $c.H[.[0]])) |"), ""'
}
