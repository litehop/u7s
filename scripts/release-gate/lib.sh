#!/usr/bin/env bash
# Pure decision logic for the 1 GiB burst release gate (burst-gate.sh). Sourced by the
# harness and by test-burst-gate-logic.sh; no VM access here.
#
# Results file format: one `key=value` per line, written by burst-gate.sh per run.
#   install_ok=1|0           zero-arg install.sh finished and the node went Ready
#   oom_host=N               kernel OOM victims that were control-plane host processes
#   oom_kubesystem=N         kernel OOM victims inside kube-system pods
#   oom_victims=...          free text, informational
#   notready_events=N        node Ready!=True observations during the run
#   node_ready_final=True|False|Unknown
#   burst20_secs=N|timeout   seconds until all 20 pods Ready, or "timeout" (hard cap hit)
#   burst_pods=N             size of the large burst (the gated no-swap ceiling candidate)
#   burst_secs=N|timeout     seconds until all burst_pods Ready
#   wp_ok=1|0                WordPress page answered after the burst settled
#   marker_ok=1|0            the marker row written to MariaDB before the bursts is still readable
#   webhook_ok=1|0           scripts/e2e-workload/webhook-smoke.sh passed
#   cal_ref_ms / cal_ref_n   median / count of in-guest CPU calibration loops before install (baseline)
#   cal_idle_ms / cal_idle_n same, at the idle boundary before the first burst (contention probe)
#   steal_idle_pct=N.N       in-guest steal time over the idle window (a shared-core host's noise)
#   steal_run_pct=N.N        steal over the whole run so far (informational; never judged)
#   watch_t0=EPOCH           when the node-ready watch started (notready_events counts from here)
#   wedge_reason=TEXT        the burst was aborted early because the guest wedged (rg_wedge_reason)
#   tally_note=TEXT         set when the node tally was rebuilt host-side (rg_fill_tally)
#   marker_fail=TEXT        why the marker could not be written (set with marker_ok=0)
#   workload_fail=TEXT       a workload readiness wait stalled or hit a stuck signature (rg_wait_workload): FAIL
#   phase_secs_<name>=N      seconds a phase took (install, coredns, mariadb, pehelypress, warmup)
#   harness_error=TEXT       the harness itself broke before the bursts (not a u7s verdict)
# Ramp mode writes install_ok plus, per burst size N: ramp_N_secs (N|timeout),
# ramp_N_oom_host, ramp_N_oom_kubesystem, ramp_N_notready, ramp_N_ready_final, ramp_N_wp_ok,
# ramp_N_marker_ok.
# A missing key is a FAIL, never a pass: a run that died halfway must not look green.
#
# A run's status is PASS, FAIL or INVALID. INVALID means host contention was observed
# (rg_contention_reasons) or the harness errored, whatever the verdict: validity never depends
# on the outcome, so a contended PASS and a contended FAIL are both repeated and never counted.

BURST_CAP_SECS="${BURST_CAP_SECS:-300}"
RG_IDLE_MIN_PCT=70
RG_CAL_MAX_RATIO_X10=15
RG_CAL_MIN_SAMPLES=3
RG_STEAL_MAX_PCT=10
RG_WEDGE_SECS=60
RG_WEDGE_IOWAIT_PCT=0
RG_WEDGE_STALL_SECS=120
RG_JIFFIES_PER_SEC=100
# Pattern for pkill -f inside the VM: every script the gate runs there is started as
# `bash /var/tmp/rg/<name>.sh`. Anchored so the pkill's own wrapper shell never matches.
RG_VM_KILL_PATTERN='^bash /var/tmp/rg/[a-z-]+\.sh'

# Kills PID and every descendant (the ssh client sits several processes below a backgrounded
# shell function); the walk is parent-first and every PID is collected before any kill, so
# killing a parent cannot reparent a child out of the list.
rg_kill_tree() {
  local queue="$1" all="" p
  while [ -n "${queue// /}" ]; do
    # shellcheck disable=SC2086
    set -- $queue
    p="$1"; shift
    all="$all $p"
    queue="$* $(pgrep -P "$p" 2>/dev/null | tr '\n' ' ')"
  done
  # shellcheck disable=SC2086
  [ -z "${all// /}" ] || kill $all 2>/dev/null
  return 0
}

# Sleeps like `sleep`, but TERM to the calling subshell also kills the sleep. A plain `sleep`
# inside a backgrounded `( ... ) &` is orphaned (and keeps running) when only the subshell is killed.
rg_watchdog_sleep() {
  sleep "$1" & local s=$!
  trap 'kill "$s" 2>/dev/null; exit 143' TERM
  wait "$s"
}

rg_get() {
  local file="$1" key="$2"
  grep -m1 "^${key}=" "$file" 2>/dev/null | cut -d= -f2-
}

# Classifies one kernel OOM victim: host | kube-system | other.
# $1 comm of the killed task, $2 task_memcg cgroup path, $3 space-separated kube-system
# pod UIDs in cgroup spelling (underscores instead of dashes).
rg_classify_oom() {
  local task="$1" memcg="$2" uids="$3" uid
  case "$task" in
    u7s-apiserver|u7s-scheduler|kube-controller|kubelet|crio) echo host; return ;;
    # By comm too: a pod created and killed between two UID snapshots (or during an API
    # outage) is missing from the UID map and would otherwise be classed "other".
    coredns|kube-proxy|flanneld) echo kube-system; return ;;
  esac
  case "$memcg" in
    */system.slice/u7s-*.service*|*/system.slice/kubelet.service*|*/system.slice/crio.service*) echo host; return ;;
  esac
  for uid in $uids; do
    case "$memcg" in *"$uid"*) echo kube-system; return ;; esac
  done
  echo other
}

# Reads kernel log text on stdin, prints "<class> <task>" for every `oom-kill:` line.
rg_oom_victims() {
  local uids="$1" line task memcg
  while IFS= read -r line; do
    case "$line" in *"oom-kill:"*) ;; *) continue ;; esac
    task="${line#*,task=}"; task="${task%%,*}"
    memcg="${line#*task_memcg=}"; memcg="${memcg%%,*}"
    echo "$(rg_classify_oom "$task" "$memcg" "$uids") $task"
  done
}

# Kernel-log "Killed process" lines on stdin -> "<comm> <oom_score_adj> <anon-rss kB>" per victim.
rg_oom_events() {
  local line comm adj rss
  while IFS= read -r line; do
    case "$line" in *"Killed process "*) ;; *) continue ;; esac
    comm="${line#*Killed process * (}"; comm="${comm%%)*}"
    adj="${line##*oom_score_adj:}"; adj="${adj%% *}"
    rss="${line#*anon-rss:}"; rss="${rss%%kB*}"
    echo "$comm $adj $rss"
  done
}

_rg_is_num() { case "$1" in ''|*[!0-9]*) return 1 ;; *) return 0 ;; esac; }

# Reads `kubectl get deployment -w -o jsonpath={.status.readyReplicas}` lines on stdin;
# returns 0 once a line equals $1 (all replicas Ready), 1 if the stream ends first. An
# unset readyReplicas prints an empty line, which never equals a positive target.
rg_wait_ready() {
  local want="$1" prog="${2:-/dev/null}" line last
  last="$(tail -n 1 "$prog" 2>/dev/null | cut -d' ' -f2)" || true
  while IFS= read -r line; do
    [ "${line:-0}" = "$last" ] || printf '%s %s\n' "$(date +%s)" "${line:-0}" >> "$prog"
    last="${line:-0}"
    [ "$line" = "$want" ] && return 0
  done
  return 1
}

# Turns `kubectl get node -w` output ("<status> <lastTransitionTime>" per line) into
# node-ready.log lines ("<epoch> <status>"). The watch replays condition history on
# (re)connect, so the epoch is the condition's own lastTransitionTime (the read time only
# when that is missing/unparseable); rg_notready_since then drops replayed pre-burst flaps.
# Consecutive identical lines are collapsed.
rg_node_watch_stamp() {
  local s tt t last=""
  while read -r s tt; do
    t=""
    if [ -n "$tt" ]; then
      t="$(date -d "$tt" +%s 2>/dev/null || date -u -j -f %Y-%m-%dT%H:%M:%SZ "$tt" +%s 2>/dev/null)" || t=""
    fi
    [ -n "$t" ] || t="$(date +%s)"
    [ "$t $s" = "$last" ] || printf '%s %s\n' "$t" "${s:-Unknown}"
    last="$t $s"
  done
}

# Counts Ready!=True observations with epoch >= $2 in a node-ready.log ("<epoch> <status>").
# An "unreachable" poll (API down: a dead apiserver is the worst not-Ready) counts too.
rg_notready_since() {
  awk -v t0="$2" '$1 >= t0 && ($2 == "False" || $2 == "Unknown" || $2 == "unreachable") {n++} END {print n + 0}' "$1"
}

# Wedge detection during a burst. $1 now (epoch), $2 node-ready.log, $3 attrib.tsv (STAT rows,
# jiffies; see vm-sampler.sh), $4 burst-progress.log ("<epoch> <ready pods>" per change, first
# line at burst start). Prints a reason when the node has been not Ready / the API unreachable
# for >= RG_WEDGE_SECS, or the Ready-pod count has not changed for RG_WEDGE_STALL_SECS once the
# burst has run BURST_CAP_SECS (catches reclaim thrash: node Ready, iowait ~0, sys CPU ~100%, without
# waiting for the 600 s kill; a burst that stalls early but finishes inside the cap passes criterion
# (c), so the signal is held back until the cap and never FAILs a would-be pass), or the CPU spent >= RG_WEDGE_IOWAIT_PCT
# of the last RG_WEDGE_SECS in iowait (RG_JIFFIES_PER_SEC = vCPUs x USER_HZ). Prints nothing
# otherwise. A threshold of 0 disables that signal; RG_WEDGE_SECS=0 disables all. Memory PSI
# "full" is deliberately not a signal: healthy bursts that pass criterion (c) reach 40-68% over
# 60 s windows (wedge-calibrate.sh), so no threshold separates them from a thrash; a stalled
# ready count does.
rg_wedge_reason() {
  local now="$1" w="${RG_WEDGE_SECS:-60}" r
  [ "$w" -gt 0 ] 2>/dev/null || return 0
  r="$(awk -v now="$now" -v w="$w" '
    $2 == "True" {run = 0; next}
    NF >= 2 {if (!run) {run = 1; start = $1}; st = $2}
    END {
      if (run && now - start >= w) {
        if (st == "unreachable") printf "API unreachable for %ds\n", now - start
        else printf "node Ready=%s for %ds\n", st, now - start
      }
    }' "$2" 2>/dev/null)"
  if [ -n "$r" ]; then echo "$r"; return 0; fi
  r="$(awk -F'\t' -v now="$now" -v w="$w" -v thr="${RG_WEDGE_IOWAIT_PCT:-0}" -v jps="${RG_JIFFIES_PER_SEC:-100}" '
    $3 == "STAT" {n++; ts[n] = $1; io[n] = $6}
    END {
      if (thr <= 0 || !n || now - ts[n] > w) exit
      for (i = 1; i < n && ts[i] < ts[n] - w; i++) ;
      span = ts[n] - ts[i]
      if (span < w * 0.8) exit
      pct = 100 * (io[n] - io[i]) / (span * jps)
      if (pct >= thr) printf "iowait %.0f%% over the last %ds\n", pct, span
    }' "$3" 2>/dev/null)"
  if [ -n "$r" ]; then echo "$r"; return 0; fi
  awk -v now="$now" -v s="${RG_WEDGE_STALL_SECS:-0}" -v cap="${BURST_CAP_SECS:-300}" '
    NF >= 2 {if (!b) b = $1; t = $1; n = $2}
    END { if (s > 0 && t && now - b >= cap && now - t >= s) printf "no burst progress for %ds (%d pods Ready)\n", now - t, n }' "${4:-/dev/null}" 2>/dev/null
  return 0
}

# Prints the PID in pidfile $1 only if it is still the burst watch (cmdline under proc root $2,
# default /proc): a watch that exited leaves its PID free for an unrelated process, and the
# wedge monitor must never kill that.
rg_burst_watch_pid() {
  local pid cmd
  pid="$(cat "$1" 2>/dev/null)" || return 0
  case "$pid" in ''|*[!0-9]*) return 0 ;; esac
  [ -r "${2:-/proc}/$pid/cmdline" ] || return 0
  cmd="$(tr '\0' ' ' < "${2:-/proc}/$pid/cmdline")" || return 0
  case "$cmd" in *"get deployment rg-burst"*) echo "$pid" ;; esac
}

# Reads `kubectl get pods -A` lines "<ns> <name> <phase> <Ready status>" on stdin and prints
# "<ns> <name>" of pods that are not Ready (finished pods and the burst workload excluded), max 20.
rg_notready_pods() {
  awk '{r = (NF >= 4 ? $4 : "")} $3 != "Succeeded" && r != "True" && $2 !~ /^rg-burst-/ {print $1, $2}' | head -n 20
}

# Fills the node tally into results file $1 from node-ready.log $2 when the run died before the
# final tally was written (no notready_events key). A dead guest's last Ready=True is stale, so
# node_ready_final stays "unconfirmed" unless the last observation was itself not Ready.
rg_fill_tally() {
  local f="$1" log="$2" last t0
  [ -z "$(rg_get "$f" notready_events)" ] && [ -s "$log" ] || return 0
  last="$(tail -n 1 "$log" | cut -d' ' -f2)" || true
  t0="$(rg_get "$f" watch_t0)" || true
  {
    echo "notready_events=$(rg_notready_since "$log" "${t0:-0}")"
    echo "api_unreachable_polls=$(grep -c ' unreachable$' "$log")"
    echo "node_ready_final=$([ "$last" = True ] && echo unconfirmed || echo "$last")"
    echo "tally_note=run died before the final tally; node figures rebuilt from node-ready.log, OOM counts unknown"
  } >> "$f"
}

# --- collectors (pure: take kernel-log / kubectl text on stdin) ---

# Reads "<namespace> <uid>" lines, prints the UIDs of kube-system / kube-flannel pods.
rg_kubesystem_uids() {
  awk '$1 == "kube-system" || $1 == "kube-flannel" {print $2}'
}

# UID file (one per line, dashes) -> cgroup spelling (underscores), space separated, unique.
rg_uids_cgroup() {
  sort -u "$1" | tr - _ | tr '\n' ' '
}

# Reads rg_oom_victims output on stdin, prints "<host count> <kube-system count>".
rg_oom_counts() {
  local v
  v="$(cat)"
  echo "$(echo "$v" | grep -c '^host ') $(echo "$v" | grep -c '^kube-system ')"
}

# Marker check for criterion (d): the row written to the DB before the bursts must read back
# equal. An empty expected value never matches, so a recreated (empty) emptyDir DB, which
# WordPress answers with a 302 to its installer, cannot pass.
rg_marker_ok() {
  [ -n "$1" ] && [ "$1" = "$2" ] && echo 1 || echo 0
}

# Rewrites the MariaDB StatefulSet manifest $1 to $2 with its data volume on emptyDir (the gate
# VM has no csi-hostpath, and the PVC is not what is under test). Fails unless the output has
# an emptyDir volume named data and no PVC left: the volumeMount also says "name: data", so a
# bare grep cannot tell a rewritten manifest from an untouched one.
rg_mariadb_emptydir_rewrite() {
  awk '
    /^  volumeClaimTemplates:/ {skip=1}
    /^  updateStrategy:/ {skip=0}
    /^        - name: temp$/ {print "        - name: data"; print "          emptyDir: {}"}
    !skip {print}
  ' "$1" > "$2" || return 1
  grep -q '^          emptyDir: {}$' < <(grep -A1 '^        - name: data$' "$2") || return 1
  ! grep -q 'volumeClaimTemplates\|PersistentVolumeClaim' "$2"
}

# --- host contention (INVALID verdict) ---

# Reads `limactl list` on stdin, prints names of Running VMs other than $1.
rg_other_vms() {
  awk -v own="$1" '$2 == "Running" && $1 != own {print $1}'
}

# `top -l 2` (macOS) output on stdin -> idle CPU % of the last sample (the first is since boot).
rg_idle_from_top() {
  awk '/^CPU usage:/ {for (i = 1; i <= NF; i++) if ($i == "idle") {x = $(i - 1); sub("%", "", x); v = x}}
       END {if (v != "") printf "%d\n", v}'
}

# `vmstat N 2` (Linux) output on stdin -> idle CPU % of the last sample.
rg_idle_from_vmstat() {
  awk 'NF >= 15 && $15 ~ /^[0-9]+$/ {v = $15} END {if (v != "") print v}'
}

# Idle CPU % of the host over QUIET_SAMPLE_SECS (default 30). RG_IDLE_PROBE overrides the
# measurement with a command printing the percentage. Prints nothing on failure.
rg_host_idle_pct() {
  local s="${QUIET_SAMPLE_SECS:-30}"
  if [ -n "${RG_IDLE_PROBE:-}" ]; then "$RG_IDLE_PROBE"
  elif [ "$(uname)" = Darwin ]; then top -l 2 -s "$s" -n 0 2>/dev/null | rg_idle_from_top
  else vmstat "$((s > 0 ? s : 1))" 2 2>/dev/null | rg_idle_from_vmstat
  fi
}

# Share of the host CPU (percentage points) the gate VM itself can take: its vCPUs over the
# host's cores. Its own bursting must not read as foreign contention. $1 vCPUs, $2 host cores.
rg_vm_cpu_allow_pct() {
  _rg_is_num "$1" && _rg_is_num "$2" && [ "$2" -gt 0 ] || { echo 0; return; }
  echo $((100 * $1 / $2))
}

# One quiet.log line: "<epoch> <idle%|?> <other running VMs|?> <gate VM CPU allowance %>".
# "?" = could not be measured. The allowance is 0 before the VM exists.
rg_quiet_line() {
  printf '%s %s %s %s\n' "$1" "${2:-?}" "${3:-?}" "${4:-0}"
}

# Prints a reason for every contended line of a quiet.log; an unmeasurable sample counts
# as contended because quiet cannot be proven. The idle floor is lowered by the gate VM's
# own possible CPU share ($4 of the line). Optional $2 = epoch the gate's own load began
# (results.env load_t0): host idle in samples ending after it is not judged, because the
# thrashing guest makes the hypervisor burn host cores on virtual-disk reads, which is the
# load under test, not a neighbour. Other running VMs are judged throughout.
rg_quiet_log_reasons() {
  [ -f "$1" ] || return 0
  awk -v min="$RG_IDLE_MIN_PCT" -v lt="${2:-}" '
    $2 !~ /^[0-9]+$/ {printf "host idle CPU not measurable at %s\n", $1; next}
    {floor = min - ($4 ~ /^[0-9]+$/ ? $4 : 0)}
    $2 < floor && !(lt ~ /^[0-9]+$/ && $1 > lt) {printf "host idle CPU %d%% < %d%% (gate VM allowance %d%%) at %s\n", $2, floor, min - floor, $1}
    $3 != 0 {printf "other Lima VMs running (%s) at %s\n", $3, $1}' "$1"
}

# Runs `$4 $2` (a sampler appending to quiet.log $2) every $3 seconds until file $1 exists.
# A sample in flight at stop time is finished and appended before this returns, so the
# verdict never reads a half-written log and no probe leaks into the next attempt.
rg_quiet_loop() {
  local stop="$1" log="$2" every="$3" sampler="$4" t
  while :; do
    t=0
    while [ "$t" -lt "$every" ] && [ ! -e "$stop" ]; do sleep 1; t=$((t + 1)); done
    [ -e "$stop" ] && return 0
    "$sampler" "$log"
  done
}

# Reads cal.log ("<epoch> <phase> <ms>") for phase $2, prints "<median ms> <count>" or "- 0".
rg_cal_summary() {
  awk -v ph="$2" '$2 == ph && $3 ~ /^[0-9]+$/ {print $3}' "$1" 2>/dev/null | sort -n \
    | awk '{v[NR] = $1} END {if (NR) print v[int(NR / 2) + 1], NR; else print "- 0"}'
}

# The CPU probe judges only when both the pre-install baseline and the idle-boundary phase
# have at least RG_CAL_MIN_SAMPLES samples. Otherwise it is unmeasured and judges nothing:
# a missing probe must not turn a u7s FAIL into INVALID, and host contention is still
# covered by quiet.log. Prints the unmeasured note (empty when measured).
rg_cal_unmeasured() {
  local ref ref_n idle idle_n
  ref="$(rg_get "$1" cal_ref_ms)"; ref_n="$(rg_get "$1" cal_ref_n)"
  idle="$(rg_get "$1" cal_idle_ms)"; idle_n="$(rg_get "$1" cal_idle_n)"
  if _rg_is_num "$ref" && _rg_is_num "$idle" && _rg_is_num "$ref_n" && _rg_is_num "$idle_n" \
     && [ "$ref" -gt 0 ] && [ "$ref_n" -ge "$RG_CAL_MIN_SAMPLES" ] && [ "$idle_n" -ge "$RG_CAL_MIN_SAMPLES" ]; then
    return 0
  fi
  echo "in-guest CPU calibration unmeasured (baseline n=${ref_n:-0}, idle n=${idle_n:-0}, need ${RG_CAL_MIN_SAMPLES} each): judging on the host checks alone"
}

# Prints a reason when the idle-boundary calibration median exceeds 1.5x the pre-install
# baseline taken in the same VM. Only idle boundaries are sampled: u7s's own teardown load
# after a burst is the thing under test and must never read as contention.
rg_cal_reason() {
  [ -z "$(rg_cal_unmeasured "$1")" ] || return 0
  local ref idle
  ref="$(rg_get "$1" cal_ref_ms)"; idle="$(rg_get "$1" cal_idle_ms)"
  [ $((idle * 10)) -le $((ref * RG_CAL_MAX_RATIO_X10)) ] \
    || echo "in-guest CPU calibration ${idle}ms > 1.5x pre-install baseline ${ref}ms"
}

# Steal time over a window, from two `cpu` lines of /proc/stat ($1 before, $2 after): percent
# of all CPU time with one decimal. Prints nothing when the lines are unusable or no time passed.
rg_steal_pct() {
  printf '%s\n%s\n' "$1" "$2" | awk '
    $1 == "cpu" && NF >= 9 {
      t = 0; for (i = 2; i <= 9; i++) t += $i
      n++; tot[n] = t; st[n] = $9
    }
    END {
      if (n == 2 && tot[2] > tot[1] && st[2] >= st[1]) printf "%.1f\n", 100 * (st[2] - st[1]) / (tot[2] - tot[1])
    }'
}

# Prints a reason when the idle-window steal time (results key steal_idle_pct, recorded in the
# guest) exceeds RG_STEAL_MAX_PCT. Only idle windows are judged: throttling under the burst is
# the shared-core host's behaviour under u7s's own load, which is what the gate measures. A
# missing value judges nothing, like an unmeasured calibration. Only the gcp backend (BACKEND)
# judges steal: on Lima the host-side checks own contention.
rg_steal_reason() {
  local v
  [ "${BACKEND:-}" = gcp ] || return 0
  v="$(rg_get "$1" steal_idle_pct)"
  [ -n "$v" ] || return 0
  awk -v v="$v" -v max="$RG_STEAL_MAX_PCT" 'BEGIN {exit !(v ~ /^[0-9]+(\.[0-9]+)?$/ && v + 0 > max + 0)}' \
    && echo "in-guest steal time ${v}% over the idle window > ${RG_STEAL_MAX_PCT}% (shared-core host contention)"
  return 0
}

# Contention evidence for a run: $1 quiet.log, $2 results file. Empty output = none.
rg_contention_reasons() {
  rg_quiet_log_reasons "$1" "$(rg_get "$2" load_t0)"
  rg_cal_reason "$2"
  rg_steal_reason "$2"
}

# Final status of one run on a Spot backend. $1 status from rg_run_status, $2 1 when the
# instance was preempted. A PASS stays PASS; any other outcome of a reclaimed instance is
# PREEMPTED, never FAIL or INVALID: the run was cut short by the platform, not judged.
rg_apply_preemption() {
  if [ "$1" != PASS ] && [ "$2" = 1 ]; then echo PREEMPTED; else echo "$1"; fi
}

# PASS / FAIL / INVALID for one run. $1 verdict exit code, $2 quiet.log, $3 results file.
# Contention or a harness error makes the run INVALID regardless of the verdict.
rg_run_status() {
  if [ -n "$(rg_get "$3" harness_error)" ]; then echo INVALID
  elif [ -n "$(rg_contention_reasons "$2" "$3")" ]; then echo INVALID
  elif [ "$1" = 0 ]; then echo PASS
  else echo FAIL
  fi
}

# One-line reason a run is INVALID. $1 run dir (verdict.txt, contention.txt), $2 harness error.
rg_invalid_reason() {
  local r
  r="$(grep -m1 '^INFRASTRUCTURE' "$1/verdict.txt" 2>/dev/null | sed 's/^[^:]*: //')"
  [ -n "$r" ] || { [ -z "$2" ] || r="harness error: $2"; }
  [ -n "$r" ] || r="$(head -1 "$1/contention.txt" 2>/dev/null)"
  echo "${r:-reason not recorded}"
}

# Classifies a kubectl probe: $1 exit code, $2 combined output. Echoes
#   ok          the probe ran and succeeded
#   answered    the API answered with an error (non-2xx, NotFound): a u7s answer
#   unreachable refused / timeout / hang: the API is not answering (u7s)
#   error       anything else (bad kubeconfig, missing binary): a harness problem
rg_probe_kind() {
  local rc="$1" out="$2"
  if [ "$rc" = 0 ]; then echo ok
  elif [[ "$out" == *"Error from server"* ]]; then echo answered
  elif [ "$rc" = 124 ] || [[ "$out" == *refused* || "$out" == *"Unable to connect"* || "$out" == *timeout* || "$out" == *EOF* || "$out" == *"no route"* ]]; then echo unreachable
  else echo error
  fi
}

# Records a failed pre-burst marker write into results file $1. $2 = mariadb-0 state at the
# earlier wait (1 Ready, 0 not Ready, error wait command itself failed). Probes taken now, at failure time: $3/$4 = exit code/output of
# `kubectl get --raw /readyz`, $5/$6 = exit code/output of the mariadb-0 Ready-condition status.
# Mapping: any probe showing u7s misbehaving (API unreachable or answering an error, pod not
# Ready) is marker_ok=0 (FAIL), checked first so ambiguity goes to FAIL. Only when no probe shows
# u7s failing is it harness_error (INVALID): a probe command that itself errored, or everything
# healthy while the write still failed. If the earlier Ready wait already failed (was_ready=0),
# ambiguity also goes to FAIL: a broken release must not be discarded as INVALID.
rg_record_marker_write_failure() {
  local f="$1" was_ready="$2" ak rk pod=ready
  ak="$(rg_probe_kind "$3" "$4")"
  rk="$(rg_probe_kind "$5" "$6")"
  case "$rk" in
    ok) [ "$(echo "$6" | tr -d '[:space:]')" = True ] || pod=notready ;;
    answered | unreachable) pod=notready ;;
    error) pod=error ;;
  esac
  if [ "$ak" = unreachable ]; then
    echo "marker_ok=0" >> "$f"
    echo "marker_fail=API unreachable after the marker write failed (u7s failure)" >> "$f"
  elif [ "$ak" = answered ]; then
    echo "marker_ok=0" >> "$f"
    echo "marker_fail=API answered /readyz with an error after the marker write failed (u7s failure)" >> "$f"
  elif [ "$pod" = notready ] && [ "$was_ready" = 1 ]; then
    echo "marker_ok=0" >> "$f"
    echo "marker_fail=mariadb-0 became not Ready before the marker write, marker not written (u7s failure)" >> "$f"
  elif [ "$pod" = notready ]; then
    echo "marker_ok=0" >> "$f"
    echo "marker_fail=mariadb-0 never became Ready, marker not written (u7s pod-start failure)" >> "$f"
  elif [ "$was_ready" = 0 ]; then
    echo "marker_ok=0" >> "$f"
    echo "marker_fail=mariadb-0 never became Ready and the probes could not say why, marker not written (counted as u7s failure)" >> "$f"
  elif [ "$ak" = error ] || [ "$pod" = error ]; then
    echo "harness_error=marker write failed and a probe command errored (kubectl/kubeconfig), cannot attribute to u7s" >> "$f"
  else
    echo "harness_error=marker write to MariaDB failed although mariadb-0 is Ready and the API answers" >> "$f"
  fi
}

# Call-site decision for a failed marker write: runs the failure-time probes via the caller's
# `k` (timeout-wrapped kubectl) and records the classification into results file $1. $2 = was Ready.
rg_probe_and_record_marker_failure() {
  local f="$1" was_ready="$2" aout arc pout prc
  arc=0 prc=0
  aout="$(k get --raw /readyz 2>&1)" || arc=$?
  pout="$(k -n default get pod mariadb-0 -o 'jsonpath={.status.conditions[?(@.type=="Ready")].status}' 2>&1)" || prc=$?
  rg_record_marker_write_failure "$f" "$was_ready" "$arc" "$aout" "$prc" "$pout"
}

# Recovery probes are bounded so one cycle (node Ready, /readyz, WordPress: three calls, each
# timing out as "not OK") plus its pacing sleep fits inside RG_PROBE_MAX_GAP. rg_recovery_secs
# breaks a streak on a larger gap, so slower cycles could never show a starved node recovering.
RG_PROBE_TIMEOUT=4
RG_PROBE_MAX_GAP=15

# Runs "$@" and appends "<epoch> <name> <rc> <secs>" to probe log $1, so slow probes stay visible
# after the fact. Returns the command's status.
rg_probe_step() {
  local log="$1" name="$2" t0 rc=0
  shift 2
  t0="$(date +%s)"
  "$@" || rc=$?
  echo "$(date +%s) $name $rc $(( $(date +%s) - t0 ))" >> "$log"
  return "$rc"
}

# Each probe bounds its own call (k honours K_TIMEOUT, wp_code honours WP_TIMEOUT) so a hung API
# server or ingress cannot stretch a cycle past RG_PROBE_MAX_GAP. Needs k, wp_code, $NODE.
probe_node_ready() { [ "$(K_TIMEOUT=$RG_PROBE_TIMEOUT k get node "$NODE" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}' 2>/dev/null)" = True ]; }
probe_readyz() { K_TIMEOUT=$RG_PROBE_TIMEOUT k get --raw /readyz >/dev/null 2>&1; }
probe_wordpress() { case "$(WP_TIMEOUT=$RG_PROBE_TIMEOUT wp_code)" in 200|301|302) true ;; *) false ;; esac; }

# One recovery probe cycle: logs each step to probe log $1, returns 0 only when node Ready AND
# /readyz AND (unless $2 = 1, no workload) WordPress all pass.
rg_probe_cycle() {
  rg_probe_step "$1" node probe_node_ready \
    && rg_probe_step "$1" readyz probe_readyz \
    && { [ "$2" = 1 ] || rg_probe_step "$1" wordpress probe_wordpress; }
}

# Recovery probe log: "<epoch> <1|0>" per probe, 1 = node Ready AND API /readyz AND WordPress 200
# (WordPress only when deployed). Prints seconds from $2 (overload start) to the first probe of a
# streak of 1s that lasted at least $3 seconds, or "none". A 0, or a gap above $4 seconds between
# consecutive probes (a hung or frozen node cannot be shown to have held), breaks the streak; the
# next 1 starts a new one. The vm-gate probes every 5 s, so it passes 15 (3 intervals).
rg_recovery_secs() {
  awk -v t0="$2" -v hold="$3" -v gap="$4" '
    $2 == 1 { if (s && $1 - last > gap) s = 0; if (!s) s = $1; last = $1; if ($1 - s >= hold) { print s - t0; found = 1; exit } }
    $2 != 1 { s = 0 }
    END { if (!found) print "none" }' "$1"
}

# Overload verdict from results file $1: a measurement, not a PASS. 0 only when the node recovered.
rg_overload_verdict() {
  local f="$1" rec
  [ "$(rg_get "$f" install_ok)" = 1 ] || { echo "RESULT: FAIL (install or node Ready; no overload ran)"; return 1; }
  rec="$(rg_get "$f" recovery_secs)"
  if _rg_is_num "$rec"; then
    echo "RESULT: RECOVERED ${rec}s after overload start ($(rg_get "$f" overload_pods) pods x $(rg_get "$f" overload_mib) MiB), held $(rg_get "$f" recovery_hold_secs)s; final: $(rg_get "$f" overload_final)"
    return 0
  fi
  echo "RESULT: NOT RECOVERED within $(rg_get "$f" overload_window_secs)s of overload start ($(rg_get "$f" overload_pods) pods x $(rg_get "$f" overload_mib) MiB); final: $(rg_get "$f" overload_final)"
  return 1
}

# Minimum MemAvailable (MiB) over samples.tsv rows of phase $2, or "-" when none.
rg_phase_memmin() {
  awk -F'\t' -v ph="$2" '$2 == ph && $3 == "MEM" {v = $4 / 1024; if (!s || v < m) {m = v; s = 1}} END {if (s) printf "%.0f\n", m; else print "-"}' "$1"
}

# Validates a ramp list ("30,40,50": strictly increasing positive integers) and prints it
# space-separated. Non-zero on anything else.
rg_parse_ramp() {
  local list="$1" part prev=0 out=""
  [ -n "$list" ] || return 1
  case "$list" in *,|,*|*,,*) return 1 ;; esac
  local IFS=,
  for part in $list; do
    _rg_is_num "$part" || return 1
    [ "$part" -gt "$prev" ] || return 1
    prev="$part"; out="$out $part"
  done
  echo "${out# }"
}

# One ramp step's criteria (a)-(d) from the results file. Prints "<a> <b> <c> <d>" as
# PASS/FAIL, or "notrun" when the step produced no burst result. Returns 0 iff all PASS.
# Criterion (e) (webhook-smoke) is not per-size and is left to the full-gate confirmation.
rg_ramp_step() {
  local f="$1" n="$2" secs oomh oomk nr rf wp mk a=FAIL b=FAIL c=FAIL d=FAIL
  secs="$(rg_get "$f" "ramp_${n}_secs")"
  [ -n "$secs" ] || { echo notrun; return 1; }
  oomh="$(rg_get "$f" "ramp_${n}_oom_host")"; oomk="$(rg_get "$f" "ramp_${n}_oom_kubesystem")"
  nr="$(rg_get "$f" "ramp_${n}_notready")"; rf="$(rg_get "$f" "ramp_${n}_ready_final")"
  wp="$(rg_get "$f" "ramp_${n}_wp_ok")"
  mk="$(rg_get "$f" "ramp_${n}_marker_ok")"
  if _rg_is_num "$oomh" && _rg_is_num "$oomk" && [ "$oomh" -eq 0 ] && [ "$oomk" -eq 0 ]; then a=PASS; fi
  if _rg_is_num "$nr" && [ "$nr" -eq 0 ] && [ "$rf" = True ]; then b=PASS; fi
  if _rg_is_num "$secs" && [ "$secs" -le "$BURST_CAP_SECS" ]; then c=PASS; fi
  [ "$wp" = 1 ] && [ "$mk" = 1 ] && d=PASS
  echo "$a $b $c $d"
  [ "$a $b $c $d" = "PASS PASS PASS PASS" ]
}

# Ramp summary: $1 results file, $2 space-separated sizes, $3 samples.tsv. Prints the
# per-size table and the candidate N (largest size before the first failure). Returns 0
# iff install succeeded and at least one size passed.
rg_ramp_verdict() {
  local f="$1" sizes="$2" samples="$3" n cand="" stopped="" row secs ok failed="" unreach="" skipped=""
  printf '%-6s %-5s %-5s %-5s %-5s %-9s %s\n' size '(a)' '(b)' '(c)' '(d)' burst_s memavail_min_MiB
  for n in $sizes; do
    row="$(rg_ramp_step "$f" "$n")" && ok=1 || ok=0
    if [ "$row" = notrun ]; then
      printf '%-6s not run\n' "$n"; skipped="$skipped $n"; continue
    fi
    secs="$(rg_get "$f" "ramp_${n}_secs")"
    printf '%-6s %-5s %-5s %-5s %-5s %-9s %s\n' "$n" $row "$secs" "$(rg_phase_memmin "$samples" "burst$n")"
    if [ "$ok" = 1 ] && [ -z "$stopped" ]; then cand="$n"; else stopped=1; fi
    [ "$ok" = 1 ] || failed="${failed:-$n}"
    [ -n "$(rg_get "$f" "ramp_${n}_ready_final")" ] || unreach="${unreach:-$n}"
  done
  echo "RAMP: criterion (e) webhook-smoke is NOT evaluated per size; it runs only in the full-gate confirmation runs"
  [ -z "$(rg_get "$f" wedge_reason)" ] || echo "RAMP: WEDGE, burst aborted early: $(rg_get "$f" wedge_reason)"
  if [ -n "$unreach" ]; then
    echo "RAMP: API unreachable at the end of the $unreach-pod step (VM or control plane died); later sizes were not tested"
  elif [ -n "$failed" ]; then
    echo "RAMP: stopped at the first criterion failure ($failed-pod burst)"
  elif [ -n "$skipped" ]; then
    echo "RAMP: ended early with no criterion failure; sizes not run:$skipped (VM died or run hit its wall-clock cap)"
  fi
  if [ "$(rg_get "$f" install_ok)" != 1 ]; then
    echo "RAMP: install failed (install_ok=$(rg_get "$f" install_ok))"; return 1
  fi
  if [ -n "$cand" ]; then
    echo "RAMP: candidate N=$cand -- approximate (single VM, state carryover); confirm with fresh full-gate runs"
    return 0
  fi
  echo "RAMP: no size passed"; return 1
}

# Largest passing step of one ramp verdict file ($1), or "none".
rg_ramp_knee() {
  local n
  n="$(sed -n 's/^RAMP: candidate N=\([0-9][0-9]*\) .*/\1/p' "$1")"
  echo "${n:-none}"
}

# Final line of a ramp invocation. $1 sizes, $2 knee per valid run (space-separated), $3 verdict,
# $4 out dir. A ramp's knee is not a gate pass at the top step, so no "passed at N pods".
rg_ramp_summary() {
  echo "==== RAMP: steps [$1], knee (largest passing step) per valid run:${2:- none} -> $3 (results in $4) ===="
}

_rg_row() { printf '%-4s %-5s %s\n' "$1" "$2" "$3"; }

# Prints the per-criterion table for one results file; returns 1 if any criterion FAILs.
rg_verdict() {
  local f="$1" cap="$BURST_CAP_SECS" rc=0
  local install oomh oomk notready ready_final b20 bn np wp mk wh

  install="$(rg_get "$f" install_ok)"
  oomh="$(rg_get "$f" oom_host)"
  oomk="$(rg_get "$f" oom_kubesystem)"
  notready="$(rg_get "$f" notready_events)"
  ready_final="$(rg_get "$f" node_ready_final)"
  b20="$(rg_get "$f" burst20_secs)"
  bn="$(rg_get "$f" burst_secs)"; np="$(rg_get "$f" burst_pods)"
  wp="$(rg_get "$f" wp_ok)"
  mk="$(rg_get "$f" marker_ok)"
  wh="$(rg_get "$f" webhook_ok)"

  _check() {
    local id="$1" ok="$2" detail="$3"
    if [ "$ok" = 1 ]; then _rg_row PASS "$id" "$detail"; else _rg_row FAIL "$id" "$detail"; rc=1; fi
  }
  _is_num() { case "$1" in ''|*[!0-9]*) return 1 ;; *) return 0 ;; esac; }
  _burst_ok() { _is_num "$1" && [ "$1" -le "$cap" ] && echo 1 || echo 0; }

  _check install "$([ "$install" = 1 ] && echo 1 || echo 0)" "install.sh + node Ready (install_ok=${install:-missing})"

  local a=0
  if _is_num "$oomh" && _is_num "$oomk" && [ "$oomh" -eq 0 ] && [ "$oomk" -eq 0 ]; then a=1; fi
  _check "(a)" "$a" "no OOM kill of control-plane host process or kube-system pod (host=${oomh:-missing} kube-system=${oomk:-missing} victims: $(rg_get "$f" oom_victims))"

  local b=0
  if _is_num "$notready" && [ "$notready" -eq 0 ] && [ "$ready_final" = True ]; then b=1; fi
  _check "(b)" "$b" "node Ready throughout (not-Ready observations=${notready:-missing}, final=${ready_final:-missing})"

  local c=0
  if [ "$(_burst_ok "$b20")" = 1 ] && [ "$(_burst_ok "$bn")" = 1 ] && _is_num "$np"; then c=1; fi
  _check "(c)" "$c" "each burst within ${cap}s (20-pod=${b20:-missing}$(_is_num "$b20" && echo s), ${np:-?}-pod=${bn:-missing}$(_is_num "$bn" && echo s))"

  _check "(d)" "$([ "$wp" = 1 ] && [ "$mk" = 1 ] && echo 1 || echo 0)" "WordPress responds and the pre-burst DB marker survived (wp_ok=${wp:-missing} marker_ok=${mk:-missing}$(rg_get "$f" marker_fail | sed 's/^./; &/'))"
  _check "(e)" "$([ "$wh" = 1 ] && echo 1 || echo 0)" "webhook-smoke.sh passes (webhook_ok=${wh:-missing})"

  # Not a criterion: kubelet memory-pressure evictions delete pods without an OOM kill.
  _rg_row INFO "" "evicted pods: $(rg_get "$f" evicted_pods) api-unreachable polls: $(rg_get "$f" api_unreachable_polls) steal-run: $(rg_get "$f" steal_run_pct)%"
  [ -z "$(rg_get "$f" wedge_reason)" ] || _rg_row INFO "" "WEDGE: burst aborted early, $(rg_get "$f" wedge_reason)"
  [ -z "$(rg_get "$f" tally_note)" ] || _rg_row INFO "" "$(rg_get "$f" tally_note)"
  [ -z "$(rg_get "$f" workload_fail)" ] || _check workload 0 "$(rg_get "$f" workload_fail)"
  [ -z "$(rg_phase_durations "$f")" ] || _rg_row INFO "" "phase durations: $(rg_phase_durations "$f")"

  if [ "$rc" -eq 0 ]; then echo "RESULT: PASS (${np:-?}-pod burst)"; else echo "RESULT: FAIL (${np:-?}-pod burst)"; fi
  return "$rc"
}

# Confirm-mode decision. Args: one "<pods>:<passed>:<valid>:<total>" per size tried, largest
# first (valid = runs not INVALID). The gated no-swap ceiling is the first size where every
# run passed. A size with a valid FAIL is failed for good and the next smaller size is tried;
# a size that merely ran out of valid runs (host noise) ends the confirmation INVALID (exit 3)
# instead of dropping to a smaller size. Returns 1 when none confirmed.
rg_confirm_verdict() {
  local t pods passed valid total
  for t in "$@"; do
    IFS=: read -r pods passed valid total <<< "$t"
    echo "CONFIRM: ${pods}-pod burst passed ${passed}/${total} runs (${valid} valid)"
    if [ "${total:-0}" -ge 1 ] && [ "$passed" = "$total" ]; then
      echo "CONFIRM: PASS -- gated no-swap burst ceiling = ${pods} pods (${passed}/${total} on a quiet host)"
      return 0
    fi
    if [ "$passed" = "$valid" ]; then
      echo "CONFIRM: INVALID -- only ${valid}/${total} valid runs at ${pods} pods (host contention); re-run on a quiet host"
      return 3
    fi
  done
  echo "CONFIRM: FAIL -- no size passed on every run; no gated no-swap ceiling"
  return 1
}

# Experiment mode (burst-gate.sh --backend gcp --tarball): an unpublished tarball, never a release.
# Echoes why the flag combination is refused, or nothing. $1 backend, $2 --release, $3 --tarball,
# $4 --confirm (0|1), $5 --install-only (0|1).
rg_experiment_args_error() {
  if [ -n "$3" ] && [ -n "$2" ]; then echo "--tarball and --release are mutually exclusive (an experiment installs an unpublished tarball, a release run installs from the mirror)"
  elif [ -n "$3" ] && [ "$1" != gcp ]; then echo "--tarball is only for --backend gcp (lima builds its own tarball; use --tarball-dir)"
  elif [ -n "$3" ] && [ "$4" = 1 ]; then echo "--confirm is the release gate and refuses an EXPERIMENT (unpublished tarball) run"
  elif [ -z "$3" ] && [ "$5" = 1 ]; then echo "--install-only is only for an experiment (--tarball)"
  fi
}

# VPS name for attempt $3 of the run stamped $2 (backend $1). The nonce $4 keeps two runs started
# in the same second apart. The gcp name stays short: the guest hostname is the name plus
# ".c.<project>.internal", and the node cert CN "system:node:<hostname>" must stay under 64 chars.
rg_vm_name() {
  if [ "$1" = gcp ]; then echo "u7s-rg-${2:4:2}${2:6:2}${2:9:6}-$4-$3"; else echo "u7s-rg-$2-$4-$3"; fi
}
rg_nonce() { od -An -N3 -tx1 /dev/urandom | tr -d ' \n'; }

# Echoes why the overload flags are refused, or nothing. $1 --overload-pods, $2 --overload-mib,
# $3 --no-workload (0|1), $4 --ramp, $5 --confirm (0|1), $6 --overload-window-secs.
rg_overload_args_error() {
  local p="$1" m="$2"
  case "$p$m$6" in *[!0-9]*) echo "--overload-pods, --overload-mib and --overload-window-secs must be non-negative integers"; return ;; esac
  if [ "$p" -gt 0 ] && [ "$m" -eq 0 ]; then echo "--overload-pods needs --overload-mib (each pod's anonymous allocation)"
  elif [ "$p" -eq 0 ] && [ "$m" -gt 0 ]; then echo "--overload-mib needs --overload-pods"
  elif [ "$p" -eq 0 ] && [ "$3" = 1 ]; then echo "--no-workload is only for an overload run (--overload-pods)"
  elif [ "$p" -gt 0 ] && { [ -n "$4" ] || [ "$5" = 1 ]; }; then echo "--overload-pods cannot be combined with --ramp or --confirm"
  elif [ "$p" -gt 0 ] && [ "$6" -eq 0 ]; then echo "--overload-window-secs must be positive"
  fi
}

# One-line EXPERIMENT tag from a build-experiment-tarball.sh ".source" file ($1); non-zero if the
# file does not name a ref and sha (an experiment must say what it ran).
rg_experiment_tag() {
  local src ref sha
  src="$(cat "$1" 2>/dev/null)" || return 1
  ref="$(echo "$src" | sed -n 's/^ref=\([^ ]*\) sha=.*/\1/p')"
  sha="$(echo "$src" | sed -n 's/^ref=[^ ]* sha=\([0-9a-f]\{40\}\)$/\1/p')"
  [ -n "$ref" ] && [ -n "$sha" ] || return 1
  echo "EXPERIMENT (unpublished tarball, ref=$ref sha=${sha:0:12}; NOT a release verdict)"
}

# Fills SUB_ARGS with the burst-gate.sh arguments for one --confirm size ($1), forwarding every
# option the parent accepted so the sub-run measures the config that was asked for. Reads the
# parent's option variables (RUNS, BURST_CAP_SECS, WEDGE_SECS, WEDGE_STALL_SECS, OUT, BACKEND,
# RELEASE, TARBALL_DIR, MEMORY, ZRAM_MIB, PROBE_KILL_SECS, CAPTURE, KEEP, COREDNS_REQ).
rg_confirm_sub_args() {
  SUB_ARGS=(--runs "$RUNS" --burst-pods "$1" --burst-cap "$BURST_CAP_SECS" --wedge-secs "$WEDGE_SECS" --wedge-stall-secs "$WEDGE_STALL_SECS" --out "$OUT/burst-$1" --zram-mib "$ZRAM_MIB" --probe-kill "$PROBE_KILL_SECS")
  if [ "$BACKEND" = gcp ]; then SUB_ARGS+=(--backend gcp --release "$RELEASE"); else SUB_ARGS+=(--tarball-dir "$TARBALL_DIR"); fi
  [ -z "$MEMORY" ] || SUB_ARGS+=(--memory "$MEMORY")
  [ "$CAPTURE" != 1 ] || SUB_ARGS+=(--capture)
  [ "$KEEP" != 1 ] || SUB_ARGS+=(--keep)
  [ "$COREDNS_REQ" != 1 ] || SUB_ARGS+=(--coredns-requests)
  [ "${ALL_RUNS:-0}" != 1 ] || SUB_ARGS+=(--all-runs)
  return 0
}

# --- progress watchdog ---
# A wait is governed by a stall window, not only a cap: it fails as soon as nothing observable
# has changed for RG_STALL_SECS (a hung init) or a stuck signature shows (a crash loop); only a
# still-progressing wait runs on to the absolute backstop. Stages plug in their own ready /
# probe / stuck functions; rg_wait_workload is the workload stage.
# Incident signatures that classify a stall: scripts/release-gate/incidents.md.

RG_STALL_SECS="${RG_STALL_SECS:-90}"
RG_STUCK_RESTARTS="${RG_STUCK_RESTARTS:-3}"

# rg_wait_progress READY PROBE STUCK STALL_SECS BACKSTOP_SECS. READY: command, exit 0 when the
# wait is over. PROBE: prints a fingerprint of everything that counts as progress; any change
# resets the stall clock. STUCK: gets the probe output as $1, prints a reason when the state is
# unrecoverable; a reason starting "HARNESS " means the harness broke, not the workload. Returns 0
# ready, 1 stalled, 2 stuck, 3 backstop hit while still progressing, 4 harness error;
# sets RG_WAIT_SECS and RG_WAIT_REASON. Polls every RG_POLL_SECS (default 10).
rg_wait_progress() {
  local ready="$1" probe="$2" stuck="$3" stall="$4" cap="$5" poll="${RG_POLL_SECS:-10}"
  local t0 now changed fp last="" why
  t0="$(date +%s)"; changed="$t0"; RG_WAIT_REASON=""
  while :; do
    now="$(date +%s)"; RG_WAIT_SECS=$((now - t0))
    if "$ready"; then return 0; fi
    fp="$("$probe")"
    why="$("$stuck" "$fp")"
    if [[ "$why" == "HARNESS "* ]]; then RG_WAIT_REASON="harness error: ${why#HARNESS }"; return 4; fi
    if [ -n "$why" ]; then RG_WAIT_REASON="stuck: $why"; return 2; fi
    if [ "$fp" != "$last" ]; then last="$fp"; changed="$now"; fi
    if [ $((now - changed)) -ge "$stall" ]; then
      RG_WAIT_REASON="stalled: no progress for $((now - changed))s"; return 1
    fi
    if [ "$RG_WAIT_SECS" -ge "$cap" ]; then
      RG_WAIT_REASON="not ready within ${cap}s (still progressing)"; return 3
    fi
    sleep "$poll"
  done
}

# Results-file key for a non-zero rg_wait_progress code: a broken harness is harness_error
# (INVALID); stall, stuck and backstop (not Ready when a healthy install would be) are workload_fail.
rg_wait_outcome_key() { if [ "$1" = 4 ]; then echo harness_error; else echo workload_fail; fi; }

# Probe-text lines "pod|<name>|<phase>|<Ready>|<wait reason>/<restarts>/<last terminated
# reason>;..." on stdin -> reason when a pod is stuck: CrashLoopBackOff, ImagePullBackOff,
# ErrImagePull, OOMKilled, or restarts >= RG_STUCK_RESTARTS. Prints nothing otherwise.
rg_stuck_reason() {
  local kind name cs c wait restarts term
  while IFS='|' read -r kind name _ _ cs; do
    [ "$kind" = pod ] || continue
    for c in ${cs//;/ }; do
      IFS=/ read -r wait restarts term <<< "$c"
      case "$wait" in
        CrashLoopBackOff|ImagePullBackOff|ErrImagePull) echo "$name $wait (restarts=${restarts:-0})"; return 0 ;;
      esac
      if [ "$term" = OOMKilled ]; then echo "$name OOMKilled (restarts=${restarts:-0})"; return 0; fi
      if [ "${restarts:-0}" -ge "$RG_STUCK_RESTARTS" ]; then echo "$name restarted ${restarts}x (limit $RG_STUCK_RESTARTS)"; return 0; fi
    done
  done
}

# Known incident signature (incidents.md) in log text on stdin; prints its id or nothing.
rg_known_signature() {
  local text
  text="$(cat)"
  case "$text" in
    *"Signal handler thread did not exit in a timely manner"*) echo mariadb-apparmor-signal-hang ;;
    *'operation="signal"'*'//&unconfined"'*) echo mariadb-apparmor-signal-hang ;;
  esac
}

# Workload stage. RG_WL_NS / RG_WL_SEL (label selector) name the pods; RG_WL_DEPLOY, when set
# ("deployment/<name>"), makes readiness the deployment's rollout instead of every pod Ready.
rg_wl_ready() {
  local a b c d line
  if [ -n "${RG_WL_DEPLOY:-}" ]; then
    IFS=/ read -r a b c d <<< "$(k -n "$RG_WL_NS" get "$RG_WL_DEPLOY" \
      -o jsonpath='{.spec.replicas}/{.status.updatedReplicas}/{.status.readyReplicas}/{.status.replicas}' 2>/dev/null)"
    [ "${a:-0}" -ge 1 ] && [ "$a" = "$b" ] && [ "$a" = "$c" ] && [ "$a" = "$d" ]
    return
  fi
  c=0
  while read -r line; do
    [ "$line" = True ] || return 1
    c=$((c + 1))
  done < <(k -n "$RG_WL_NS" get pods -l "$RG_WL_SEL" \
    -o jsonpath='{range .items[*]}{.status.conditions[?(@.type=="Ready")].status}{"\n"}{end}' 2>/dev/null)
  [ "$c" -ge 1 ]
}

# Fingerprint: pod phase/condition/container states and restart counts, each pod's events, and a
# checksum of the log tail (log growth). A failed pod listing is classified by rg_probe_kind:
# error (broken kubectl/kubeconfig) prints "kubectl error|..." for rg_wl_stuck; answered or
# unreachable print a constant line, so an API outage stalls out as a u7s failure.
rg_wl_probe() {
  local pods p prc=0 kind
  pods="$(k -n "$RG_WL_NS" get pods -l "$RG_WL_SEL" -o jsonpath='{range .items[*]}pod|{.metadata.name}|{.status.phase}|{.status.conditions[?(@.type=="Ready")].status}|{range .status.containerStatuses[*]}{.state.waiting.reason}/{.restartCount}/{.lastState.terminated.reason};{end}{"\n"}{end}' 2>&1)" || prc=$?
  kind="$(rg_probe_kind "$prc" "$pods")"
  case "$kind" in
    error) echo "kubectl error|rc=$prc: $(printf '%s\n' "$pods" | head -n 1)"; return 0 ;;
    answered | unreachable) echo "kubectl $kind"; return 0 ;;
  esac
  pods="$(printf '%s\n' "$pods" | grep '^pod|' || true)"
  printf '%s\n' "$pods"
  for p in $(printf '%s\n' "$pods" | cut -d'|' -f2); do
    echo "events $p $(k -n "$RG_WL_NS" get events --field-selector "involvedObject.name=$p" \
      -o jsonpath='{range .items[*]}{.reason}{.count}{";"}{end}' 2>/dev/null)"
  done
  echo "log $(k -n "$RG_WL_NS" logs -l "$RG_WL_SEL" --all-containers --tail=20 2>/dev/null | cksum)"
}

rg_wl_stuck() {
  local why
  case "$1" in
    "kubectl error|"*) echo "HARNESS ${1#kubectl error|}"; return 0 ;;
  esac
  why="$(printf '%s\n' "$1" | rg_stuck_reason)"
  if [ -n "$why" ]; then echo "$why"; else rg_kernel_stuck; fi
}

# Kernel-log lines on stdin that are unrecoverable for a workload: AppArmor denials of the
# container profiles (crio-default, u7s-default) or any signal to a stacked "//&unconfined" peer,
# seccomp kills (audit type 1326, action KILL_THREAD/KILL_PROCESS), and OOM kills.
rg_kernel_stuck_lines() {
  grep -E -e 'apparmor="DENIED".*profile="(crio|u7s)-default' \
    -e 'apparmor="DENIED".*operation="signal".*peer="[^"]*//&unconfined"' \
    -e 'type=1326 .*code=0x(0|80000000)( |$)' \
    -e 'oom-kill:|Out of memory: Killed process' || true
}

# Stuck matcher over the kernel log since RG_KLOG_T0 (epoch): prints "kernel: <evidence>" when
# a signature matches, "HARNESS ..." when the log cannot be read, nothing otherwise. Lines are
# filtered by their own timestamp, so older ring-buffer content never counts.
rg_kernel_stuck() {
  local out hits
  out="$(journalctl -k --no-pager -o short-unix --since "@${RG_KLOG_T0:-0}" 2>&1)" \
    || { echo "HARNESS kernel log unreadable: $(printf '%s\n' "$out" | head -n 1)"; return 0; }
  hits="$(printf '%s\n' "$out" | awk -v t0="${RG_KLOG_T0:-0}" '$1 + 0 >= t0' | rg_kernel_stuck_lines | sed -n 1,3p)"
  [ -z "$hits" ] || echo "kernel: ${hits//$'\n'/ | }"
}

# rg_wait_workload NAME NAMESPACE SELECTOR DEPLOYMENT|- BACKSTOP_SECS. Return codes and
# RG_WAIT_* as rg_wait_progress; a non-zero reason carries the last log line and any known
# incident signature. Needs the caller's k() (kubectl against the cluster).
rg_wait_workload() {
  local name="$1" rc=0 last sig
  RG_WL_NS="$2"; RG_WL_SEL="$3"; RG_WL_DEPLOY=""
  [ "$4" = - ] || RG_WL_DEPLOY="$4"
  RG_KLOG_T0="$(date +%s)"
  rg_wait_progress rg_wl_ready rg_wl_probe rg_wl_stuck "$RG_STALL_SECS" "$5" || rc=$?
  if [ "$rc" != 0 ]; then
    last="$(k -n "$RG_WL_NS" logs -l "$RG_WL_SEL" --all-containers --tail=20 2>/dev/null)"
    sig="$(printf '%s\n%s\n' "$last" "$RG_WAIT_REASON" | rg_known_signature)"
    RG_WAIT_REASON="$name $RG_WAIT_REASON; last log line: $(printf '%s\n' "$last" | tail -n 1)${sig:+; known incident: $sig}"
  fi
  return "$rc"
}

# "T+<s>s <msg>" to stdout and file $1; $2 = epoch of run start.
rg_status_line() {
  printf 'T+%ss %s\n' "$(( $(date +%s) - $2 ))" "${*:3}" | tee -a "$1"
}

# Results file $1 -> "<name>=<secs>s ..." for every phase_secs_<name> key.
rg_phase_durations() {
  sed -n 's/^phase_secs_\([^=]*\)=\(.*\)$/\1=\2s/p' "$1" 2>/dev/null | tr '\n' ' ' | sed 's/ $//'
}

# "Every run must pass" stays reachable only while no valid run has failed. $1 passed, $2 valid.
rg_pass_reachable() { [ "$1" = "$2" ]; }

# --- install stage ---
# Watches an install.sh that runs in the background writing RG_INSTALL_LOG and its exit code to
# RG_INSTALL_RC. Progress: install log growth (apt's own output, incl. the 404 re-update retry
# lines, is part of it), dpkg.log growth, a foreign apt/dpkg lock holder (install.sh's apt waits
# for it silently), each unit's state and journal tail, and once install.sh exited 0 the node
# conditions and kube-system pod phases. Stuck: install.sh exited non-zero or died without an
# exit status, a unit failing/restarting for RG_UNIT_BAD_POLLS consecutive polls. A
# missing/failing systemctl or journalctl is a harness error.
RG_INSTALL_UNITS="${RG_INSTALL_UNITS:-u7s-apiserver u7s-kcm kubelet crio}"
RG_INSTALL_STALL_SECS="${RG_INSTALL_STALL_SECS:-120}"
RG_INSTALL_BACKSTOP_SECS="${RG_INSTALL_BACKSTOP_SECS:-900}"
RG_DPKG_LOG="${RG_DPKG_LOG:-/var/log/dpkg.log}"
RG_DPKG_LOCKS="${RG_DPKG_LOCKS:-/var/lib/dpkg/lock-frontend /var/lib/dpkg/lock /var/lib/apt/lists/lock}"

rg_install_ready() {
  [ "$(cat "$RG_INSTALL_RC" 2>/dev/null)" = 0 ] || return 1
  [ "$(k get nodes -o jsonpath='{.items[0].status.conditions[?(@.type=="Ready")].status}' 2>/dev/null)" = True ]
}

rg_descendants() {
  local pids="$1" p i=1
  while [ "$i" -le "$(wc -w <<<"$pids")" ]; do
    p="$(cut -d' ' -f"$i" <<<"$pids")"
    pids="$pids $(pgrep -P "$p" 2>/dev/null | tr '\n' ' ')"
    i=$((i + 1))
  done
  echo "$pids"
}

# PIDs holding an apt/dpkg lock that are not install.sh's own tree (RG_INSTALL_PID). install.sh's
# apt waits up to 300 s for such a holder (unattended-upgrades on a fresh VM) without printing
# anything; that wait is healthy and counts as progress, bounded by the backstop. Prints nothing
# without fuser or lsof.
rg_foreign_lock_pids() {
  local l p out own=" $(rg_descendants "${RG_INSTALL_PID:-0}") "
  for l in $RG_DPKG_LOCKS; do
    [ -e "$l" ] || continue
    if command -v fuser > /dev/null 2>&1; then out="$(fuser "$l" 2> /dev/null)"
    elif command -v lsof > /dev/null 2>&1; then out="$(lsof -t "$l" 2> /dev/null)"
    else return 0; fi
    for p in $out; do
      case "$own" in *" $p "*) ;; *) echo "$p" ;; esac
    done
  done
}

# Per unit: counted only once install.sh has started it (seen active/activating) or has exited,
# so a stale state from before the install is ignored. A poll is bad when the unit is failed, in
# auto-restart, or NRestarts rose since the last poll; the unit is stuck after
# RG_UNIT_BAD_POLLS consecutive bad polls, so a few quick restarts that settle are not a loop
# (Restart=always, RestartSec=2). Streak state lives in files because the probe runs in a
# subshell.
RG_UNIT_BAD_POLLS="${RG_UNIT_BAD_POLLS:-3}"
rg_install_unit_streak() { # unit ActiveState SubState NRestarts
  local f="$RG_INSTALL_RC.units/$1" started=0 last="" bad=0 isbad=0
  mkdir -p "$RG_INSTALL_RC.units"
  [ ! -f "$f" ] || read -r started last bad < "$f"
  case "$2" in active | activating | reloading) started=1 ;; esac
  if [ "$started" = 1 ] || [ -e "$RG_INSTALL_RC" ]; then
    if [ "$2" = failed ] || [ "$3" = auto-restart ]; then isbad=1
    elif _rg_is_num "$4" && _rg_is_num "$last" && [ "$4" -gt "$last" ]; then isbad=1; fi
  fi
  if [ "$isbad" = 1 ]; then bad=$((bad + 1)); else bad=0; fi
  echo "$started ${4:-} $bad" > "$f"
  echo "$bad"
}

rg_install_probe() {
  local t u out rc kv st sub n
  for t in systemctl journalctl; do
    command -v "$t" > /dev/null 2>&1 || { echo "install error|$t not found"; return 0; }
  done
  echo "log $(cat "$RG_INSTALL_LOG" 2>/dev/null | wc -lc | tr -s ' ')"
  echo "dpkg $(cat "$RG_DPKG_LOG" 2>/dev/null | wc -c | tr -d ' ')"
  [ -z "$(rg_foreign_lock_pids)" ] || echo "lockwait $(date +%s)"
  echo "install rc|$(cat "$RG_INSTALL_RC" 2>/dev/null)"
  if [ ! -e "$RG_INSTALL_RC" ] && [ -n "${RG_INSTALL_PID:-}" ] && ! kill -0 "$RG_INSTALL_PID" 2> /dev/null; then
    echo "install died|"
  fi
  if [ "$(cat "$RG_INSTALL_RC" 2>/dev/null)" = 0 ]; then
    echo "node $(k get nodes -o jsonpath='{range .items[*]}{.metadata.name} {range .status.conditions[*]}{.type}={.status}@{.lastTransitionTime};{end}{end}' 2>/dev/null)"
    echo "kube-system $(k -n kube-system get pods -o jsonpath='{range .items[*]}{.metadata.name}={.status.phase};{end}' 2>/dev/null)"
  fi
  for u in $RG_INSTALL_UNITS; do
    rc=0; out="$(systemctl show -p ActiveState,SubState,NRestarts "$u" 2>&1)" || rc=$?
    [ "$rc" = 0 ] || { echo "install error|systemctl show $u rc=$rc: $(printf '%s\n' "$out" | head -n 1)"; return 0; }
    kv="$(printf '%s\n' "$out" | tr '\n' ' ')"
    st="${kv##*ActiveState=}"; st="${st%% *}"
    sub="${kv##*SubState=}"; sub="${sub%% *}"
    n="${kv##*NRestarts=}"; n="${n%% *}"
    echo "unit|$u|$kv|$(rg_install_unit_streak "$u" "$st" "$sub" "$n")"
    rc=0; out="$(journalctl -u "$u" --no-pager -q -o cat -n 200 2>&1)" || rc=$?
    [ "$rc" = 0 ] || { echo "install error|journalctl -u $u rc=$rc: $(printf '%s\n' "$out" | head -n 1)"; return 0; }
    echo "journal $u $(printf '%s\n' "$out" | cksum)"
  done
}

rg_install_stuck() {
  local line u kv bad
  while IFS= read -r line; do
    case "$line" in
      "install error|"*) echo "HARNESS ${line#install error|}"; return 0 ;;
      "install rc|"[1-9]*)
        echo "install.sh exited ${line#install rc|}: $(tail -n 3 "$RG_INSTALL_LOG" 2>/dev/null | tr '\n' '|')"; return 0 ;;
      "install died|"*)
        echo "install.sh died without an exit status: $(tail -n 3 "$RG_INSTALL_LOG" 2>/dev/null | tr '\n' '|')"; return 0 ;;
      "unit|"*)
        IFS='|' read -r _ u kv bad <<< "$line"
        if [ "${bad:-0}" -ge "$RG_UNIT_BAD_POLLS" ]; then
          echo "unit $u failing or restarting for $bad consecutive polls ($kv)"; return 0
        fi ;;
    esac
  done <<< "$1"
}

# Holder of the apt/dpkg lock, from fuser or lsof; prints nothing when unlocked or when neither
# tool exists.
rg_dpkg_lock_holder() {
  local l out
  for l in $RG_DPKG_LOCKS; do
    [ -e "$l" ] || continue
    if command -v fuser > /dev/null 2>&1; then out="$(fuser -v "$l" 2>&1 | tr -s ' \n' ' ')"
    elif command -v lsof > /dev/null 2>&1; then out="$(lsof -t "$l" 2> /dev/null | tr '\n' ' ')"
    else return 0; fi
    [ -z "${out// /}" ] || { echo "$l held by: $out"; return 0; }
  done
}

# rg_wait_install LOG RCFILE [PID]: PID is the background install.sh subshell; a dead PID with no
# rc file is stuck. Return codes and RG_WAIT_* as rg_wait_progress; a non-zero reason
# carries the last install log line and the apt/dpkg lock holder when the lock is held. Needs
# the caller's k().
rg_wait_install() {
  local rc=0 holder
  RG_INSTALL_LOG="$1"; RG_INSTALL_RC="$2"; RG_INSTALL_PID="${3:-}"
  rg_wait_progress rg_install_ready rg_install_probe rg_install_stuck "$RG_INSTALL_STALL_SECS" "$RG_INSTALL_BACKSTOP_SECS" || rc=$?
  if [ "$rc" != 0 ]; then
    holder="$(rg_dpkg_lock_holder)"
    RG_WAIT_REASON="install $RG_WAIT_REASON; last log line: $(tail -n 1 "$RG_INSTALL_LOG" 2>/dev/null)${holder:+; apt/dpkg lock $holder}"
  fi
  return "$rc"
}
