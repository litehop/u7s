#!/usr/bin/env bash
# Worktree hygiene loop body -- see the bootstrap doc's worktree-hygiene
# section for WHEN this runs (60m cron) and WHY it's auto-run instead of
# approval-gated. This file is the WHAT: the mechanical STEP A-F body,
# extracted out of that doc so a routine hygiene tick no longer costs an
# orchestrator model turn parsing `ps`/`git` output by hand.
#
# --live-agents <comma-separated-agent-ids>: the mayor's own ListAgents-
# derived set of currently running worker/agent-* subagents. main() refuses
# to run at all without EITHER this or --no-live-workers below (see main()):
# dir-existence and merge-state checks alone already proved insufficient to
# tell a live worker's branch/worktree apart from a genuinely stale one, and
# STEP A/C/D/F/G are destructive (process kill, branch/worktree delete).
#
# --no-live-workers: an affirmative alternative to --live-agents for the
# idle state -- the caller has confirmed via ListAgents that ZERO
# worker/agent-* subagents are running, so STEP A/C/D/F/G run with an empty
# live-protection set. Mutually exclusive with --live-agents (passing both
# is a usage error). Deliberately distinct from an empty/omitted
# --live-agents value, which still refuses to run (see main()) -- without
# this flag there is no way to tell "forgot the flag" apart from "genuinely
# idle", and the idle state is exactly when orphaned host processes and
# stale branches accumulate, so collapsing the two into one fail-safe would
# defeat this script's only reap opportunity while zero workers are running.
# STEP C's merge-state and open-PR guards (is_unmerged_by_patch_id,
# has_open_pr, has_live_worktree_dir, is_checked_out) already run
# independent of LIVE_AGENTS' contents (STEP D runs has_open_pr and
# is_checked_out), so --no-live-workers only waives the live-agent
# protection dimension there -- it never lowers the staleness bar those
# checks enforce.
#
# gh outage: steps C/D/F load the open-PR set via `gh` and return 1 on
# failure; main() runs them without `|| rc=1`, so under `set -e` the tick
# aborts before E/G/H and STEP H's audit status is not reported. Fail-safe
# (nothing is deleted without the open-PR set) but noisy.
#
# STEP A: kill host-side `u7s-apiserver`/`u7s-scheduler`/`konnectivity-server`/
#   `sample-run-metrics.sh` processes left running after their worktree was
#   removed. `git worktree remove` does not touch these -- all four are plain
#   backgrounded (or disowned) host processes that outlive their worktree.
#   apiserver/scheduler/konnectivity-server keep squatting on that VM slot's
#   ports and serve a stale CA-signed cert that breaks the next dispatch to
#   that slot with a cert-verification error instead of a clean port-bind
#   error; an orphaned sample-run-metrics.sh instead keeps polling that VM's
#   RSS/free-memory metrics indefinitely, invisible resource use on a slot
#   that then looks free to the next dispatch. `kubelet`/`kube-controller-manager`
#   need no host-side handling -- they run guest-side inside the Lima VM and
#   die with it. Binary-path matching doesn't work here: every worker's
#   binary builds into the same shared `target/` path, so processes are
#   matched on the worktree-specific argument instead (the
#   `.../temp/u7s/kubeconfig` path for apiserver/scheduler, the `.../temp/u7s`
#   workdir path for konnectivity-server and sample-run-metrics.sh). A
#   worktree whose embedded agent-id is in --live-agents is protected
#   unconditionally, even if its path otherwise looks orphaned.
#   Also reaped: a konnectivity-server in a LIVE worktree (e.g. the mayor
#   checkout) with no u7s-apiserver of the same workdir, still apiserver-less
#   after a short rescan -- the leftover that squats a worker slot's ports.
#   A mayor checkout one is reaped only on a worker-slot (1-5) konnectivity
#   port; slot 0 is the operator's own stack. Likewise a mayor checkout
#   u7s-apiserver/u7s-scheduler on a worker-slot apiserver port (6444-6448,
#   from its --listen / kubeconfig server URL) with no live worker's
#   apiserver/scheduler on that port. Processes are typed by argv[0] basename.
# STEP B: `git worktree prune -v` -- safe by definition, only removes
#   metadata for worktrees whose directories are already gone.
# STEP C: delete stale `worker/agent-*` branches, guarded so an in-flight
#   worker's branch (its agent-id is in --live-agents; checked out in some
#   worktree; or with a live worktree directory even if currently checked
#   out elsewhere), any branch unmerged by patch-id (catches squash-merges
#   too, which `git branch --merged` would miss), and any branch with an
#   open PR (patch-id alone can't see this: a PR's commits can reach main
#   via a DIFFERENT PR while the original stays open, and force-deleting
#   that branch auto-closes it, destroying review state) are never touched.
#   The --live-agents check fires first and unconditionally -- regardless
#   of dir existence or merge state -- since it's the only signal that
#   isn't itself derivable from stale git/filesystem state.
# STEP D: delete non-worker branches whose tracked upstream is gone, via
#   `-d` (refuses anything unmerged -- an extra safety net on top of D's
#   own scope, which never matches branches with no upstream at all), guarded
#   by the same --live-agents and in-flight checks STEP C uses so a branch
#   still checked out in a live worktree is skipped rather than erroring the
#   whole run when git refuses to delete it.
# STEP E: warn (never delete) about tracked ai/findings/*.md files whose
#   `Bead:` header is closed or absent from LIVE bd state -- the drift
#   backstop for check-findings-closed-bead-refs.sh's CI-side check, which
#   can only see the git-tracked bd export and so misses a bead closed
#   since the export's last commit, or pruned after closing.
# STEP F: delete `origin/worker/agent-<id>` branches that have no local
#   trace at all -- a crashed worker (before ever opening a PR) or a
#   closed-unmerged PR leaves a remote branch that nothing else ever
#   deletes (the merge queue only deletes a head branch ON MERGE), so these
#   accumulate on origin indefinitely. Enumerated via `ls-remote` against
#   origin directly rather than local `refs/remotes/origin/*` -- unlike
#   STEP C/D, this branch may have no local ref to iterate at all. Guarded
#   exactly like STEP C/D: an in-flight worker's branch (its agent-id is in
#   --live-agents) and any branch with an open PR are never touched. A
#   branch whose unmerged commits touch ai/findings/ is first archived as
#   tag archive/<bead>-findings (pushed to origin; tag-only pushes skip the
#   pre-push test gate) and the tag is confirmed with `git ls-remote`; if
#   either fails the branch is kept.
# STEP G: reap every non-live ai/worktrees/agent-<id> and temp/review-scratch/*
#   worktree that is clean with HEAD on a remote or archive tag, whatever its
#   branch name; salvage-and-keep dirty/unpushed ones; reclaim target/ of kept
#   ones (see below). Runs before STEP C so C can delete the freed branches.
# STEP K: reap clean detached-HEAD verifier worktrees whose HEAD is on
#   origin/main or an open PR's head and whose agent-id is not live (see below).
# STEP L: reap clean worker/agent-<id> worktrees (fix-round workers) whose branch
#   is a strict ancestor of origin/main, so STEP C can delete the branch (see below).
# STEP M: kill ppid-1 `sleep N` processes whose cwd is a non-live worker worktree
#   (they pin it BUSY for STEP G/L); runs before them. Nothing else is killed.
# STEP I: kill `until|while ... pgrep -f "<pattern>"` wait loops whose pattern matches
#   nothing but wait loops (they match themselves and never exit). Only
#   shell `-c` loops older than 10 minutes with no limactl/ssh/exec involvement
#   are candidates; loops with a live target are never touched. Scope is every
#   process of the invoking user, across sessions and repos.
# STEP J: `bd gc --skip-decay --full --force` on the shared Dolt store, only
#   under --no-live-workers and only when no bd process is running; verifies
#   the `bd export` hash is unchanged (see STEP J below). Runs after STEP I.
# STEP N: delete `.claude/review-queue/log/*.jsonl` older than 30 days; decisions.tsv is kept.
# STEP H: read-only. Report loudly when the latest completed `audit.yaml`
#   decisive run on main is red (`failure`/`timed_out`/`startup_failure`) (run URL plus any RUSTSEC-/GHSA- ids from
#   its log). The audit is deliberately non-blocking for PRs, so this is
#   the only place a red main audit gets noticed. Runs under both
#   --live-agents and --no-live-workers; never skipped by a guard.
#
# --busy-minutes N (default 30): STEP L/G/K never touch a worktree (nor reclaim
#   its target/) while a process has its cwd or an open file under it, a process
#   command line names it, or any file under it (target/ included) changed in the
#   last N minutes; 0 disables the mtime check. ListAgents shows workers
#   "completed" while background builds still run, so this is independent of
#   --live-agents. STEP G runs `git fetch --prune origin` first and removes
#   nothing if that fails, and copies a worktree's ignored temp/ contents (bar
#   temp/research and VM disk images) to temp/hygiene-salvage/ before removal,
#   keeping the worktree if the copy fails.
#
# Exit codes (OR-able bits, plus the refusal code):
#   0 = clean tick, nothing found.
#   1 = an anomaly for the mayor to look at (STEP A kill-verify failure, STEP G/K/L
#       could not remove a worktree/branch, STEP J `bd gc`/export failure or
#       export-hash mismatch).
#   2 = refusal: missing/conflicting --live-agents / --no-live-workers (no
#       step ran).
#   4 = STEP H: main's latest decisive audit run is red (`failure`,
#       `timed_out`, `startup_failure`; cancelled/skipped runs are looked
#       past). Combines with 1 (5). A `gh` failure or no decisive run is
#       reported as a warning and does NOT set this bit: the check could not decide, and
#       a spurious "audit failing" on every offline tick would train the
#       mayor to ignore the code.
#   8 = free space on the worktree volume is below --min-free-gib N (default
#       50 GiB). Combines with the others (9, 10, 12, ...). An unreadable `df`
#       warns only.
# Details on code 1 -- STEP A's kill-verify failure (a process
# that survives its kill signal may be zombied/reparented and needs manual
# investigation, not an automatic retry); STEP B-D and F failures surface
# via this script's own `set -e` (a `git fetch`/`branch`/`push` failure
# aborts the run with git's exit code, which is itself already non-zero).
# STEP E never contributes to the exit code -- it only reports, it never
# mutates. A missing/empty --live-agents flag with no --no-live-workers
# fallback (or passing both together) exits 2 before any step runs (see
# main()).
#
# DRY_RUN=1 turns every destructive command (pkill, git branch -D/-d, git
# push origin --delete) into a logged no-op via run_cmd() -- same idiom the
# sibling merge/dashboard script uses for its own dry-run gate -- so this
# script's test suite (scripts/test-worktree-hygiene-logic.sh) never kills a
# real process or deletes a real branch.
#
# Testability: `worktree-hygiene.sh __call <fn> [args...]` invokes a single
# function from this file and exits, the same convention used across
# scripts/ for exercising real logic (not a reimplementation) from tests.
set -euo pipefail

REPO_ROOT="${WORKTREE_HYGIENE_REPO_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"

run_cmd() {
  if [ "${DRY_RUN:-0}" = "1" ]; then
    echo "[dry-run] would run: $*"
  else
    "$@"
  fi
}

# ---------------------------------------------------------------------------
# --live-agents liveness guard, shared by STEP A/C/D/F/G. The mayor's own
# ListAgents call is the ONLY reliable signal that an in-process worker
# sub-agent is still running: a sub-agent cannot call ListAgents on itself,
# and `claude agents --json` doesn't enumerate in-process subagents (both
# confirmed directly). main() REFUSES to run any destructive step at all
# without --live-agents (see below) -- dir-existence and merge-state alone
# already proved insufficient to tell a live worker's branch/worktree apart
# from a genuinely stale one.
# ---------------------------------------------------------------------------
# Overridable via an inherited env var (not a CLI flag) purely so the test
# suite can drive individual STEP functions through `__call` -- which
# bypasses main()'s --live-agents argv parsing entirely -- without needing
# the whole main() pipeline (including STEP A's real `ps aux` scan of the
# host machine) just to exercise one step. Real invocations always go
# through main(), which unconditionally overwrites this from --live-agents,
# so a stray inherited env var can never substitute for the flag or defeat
# main()'s fail-safe refusal below.
LIVE_AGENTS="${LIVE_AGENTS:-}"

# Strips whitespace around each comma-separated token (and drops empty
# tokens from e.g. a trailing comma or a whitespace-only input), so
# "a, b, c" / "a,b,c" / " a ,b, c " all normalize to the same "a,b,c" --
# without this, a comma-space-joined --live-agents value leaves a leading
# space on every id after the first, which then never matches the exact
# ",${agent_id}," substring check below and under-protects every live
# worker but the first in the list. A leading worker/agent- or agent- is also
# stripped so branch-style ids match the bare hex id callers compare against.
normalize_live_agents() {
  local live_agents="$1"
  local out="" tok
  while IFS= read -r tok; do
    tok="${tok#"${tok%%[![:space:]]*}"}"
    tok="${tok%"${tok##*[![:space:]]}"}"
    tok="${tok#worker/agent-}"
    tok="${tok#agent-}"
    [ -n "$tok" ] || continue
    out="${out:+${out},}${tok}"
  done <<< "$(printf '%s' "$live_agents" | tr ',' '\n')"
  printf '%s' "$out"
}

# True (exit 0) iff `agent_id` is present in the comma-separated
# --live-agents set. Empty `live_agents` (including whitespace-only, once
# normalized) never matches anything.
agent_id_is_live() {
  local agent_id="$1" live_agents="$2"
  [ -n "$agent_id" ] || return 1
  live_agents="$(normalize_live_agents "$live_agents")"
  [ -n "$live_agents" ] || return 1
  case ",${live_agents}," in
    *",${agent_id},"*) return 0 ;;
    *) return 1 ;;
  esac
}

# True (exit 0) iff `branch` is a worker/agent-<id> branch whose <id> is
# live per agent_id_is_live -- PROTECTS that branch/worktree from STEP
# C/D's delete unconditionally, regardless of dir existence or merge state.
# A non-worker/agent-* branch never matches, even if it coincidentally
# equals a --live-agents entry -- the same "name-shape gate before value
# comparison" discipline has_live_worktree_dir already uses below.
is_live_agent_branch() {
  local branch="$1" live_agents="$2"
  local agent_id="${branch#worker/agent-}"
  [ "$agent_id" != "$branch" ] || return 1
  agent_id_is_live "$agent_id" "$live_agents"
}

# ---------------------------------------------------------------------------
# STEP A -- orphaned host processes.
# ---------------------------------------------------------------------------

# Which of the four tracked process types (if any) a `ps aux` line
# belongs to.
proc_type_from_psline() {
  case "$(exe_basename_from_psline "$1")" in
    u7s-apiserver) printf 'apiserver' ;;
    u7s-scheduler) printf 'scheduler' ;;
    konnectivity-server|proxy-server-*) printf 'konnectivity-server' ;;
    *) case "$1" in
         *sample-run-metrics.sh*) printf 'sample-run-metrics' ;;
         *) printf '' ;;
       esac ;;
  esac
}

# Worker-slot apiserver ports 6444-6448 (dispatch template slot table); slot 0
# (6443) is the operator's own stack and is never in this set.
is_worker_slot_apiserver_port() {
  case "$1" in
    6444|6445|6446|6447|6448) return 0 ;;
    *) return 1 ;;
  esac
}

# The apiserver port a u7s-apiserver / u7s-scheduler line talks to: the
# apiserver's `--listen host:port`; the scheduler has no port flag, so the
# `server:` URL of the kubeconfig it was handed. Empty if undeterminable.
apiserver_port_from_psline() {
  local line="$1" kc
  case "$(proc_type_from_psline "$line")" in
    apiserver)
      printf '%s' "$line" | grep -oE -e '--listen[ =][^ ]*:[0-9]+' | head -1 | grep -oE '[0-9]+$' || true ;;
    scheduler)
      kc=$(printf '%s' "$line" | grep -oE -e '--kubeconfig[ =][^ ]+' | sed -n 1p | sed -E 's/^--kubeconfig[ =]//')
      [ -f "$kc" ] || return 0
      grep -m1 -E 'server: *https?://' "$kc" | grep -oE ':[0-9]+/?$' | grep -oE '[0-9]+' || true ;;
  esac
}

# argv[0] basename of a `ps aux` line (field 11 onward). The released
# konnectivity binary is cached as proxy-server-<os>-<arch>, so the name
# "konnectivity-server" only appears in its flags, never as the executable.
exe_basename_from_psline() {
  printf '%s' "$1" | awk '{n=split($11, a, "/"); print a[n]}'
}

# Host konnectivity server port (--server-port=N) of a konnectivity line.
konnectivity_port_from_psline() {
  printf '%s' "$1" | grep -oE -e '--server-port=[0-9]+' | sed -n 1p | cut -d= -f2
}

# Worker slots 1-5 konnectivity server ports (dispatch template slot table).
# Slot 0 (8135) is the operator's own stack and is never in this set.
is_worker_slot_konnectivity_port() {
  case "$1" in
    8235|8335|8435|8535|8635) return 0 ;;
    *) return 1 ;;
  esac
}

# The worktree root path embedded in a process's command line. Apiserver/
# scheduler pass `--kubeconfig <path>/temp/u7s/kubeconfig` (space-
# separated, see scripts/u7s-start.sh); konnectivity-server's flags are
# `=`-joined instead, e.g. `--server-cert=<path>/temp/u7s/...`. Excluding
# `=` (not just space) from the greedy match is what stops the extracted
# path from leaking the `--server-cert=` prefix into the result for that
# second style -- both contain `/temp/u7s` as a substring with the
# worktree root immediately before it, so one extraction covers both
# argument styles and all four process types.
extract_worktree_path_from_psline() {
  printf '%s' "$1" | grep -oE '[^ =]*/temp/u7s' | sed -n 1p | sed -E 's#/temp/u7s$##'
}

pid_from_psline() {
  printf '%s' "$1" | awk '{print $2}'
}

# Process cwd (absolute), or empty if it cannot be read.
process_cwd() {
  lsof -a -d cwd -p "$1" -Fn 2>/dev/null | sed -n 's/^n//p' | sed -n 1p
}

# Rewrites a relative workdir (`--workdir ./temp/u7s`) in a ps line to its
# absolute form, resolved against the process's cwd; a relative path matches no
# worktree and would read as orphaned. A line whose workdir cannot be resolved
# is dropped and logged: with no provable owner it must never be a kill
# candidate. Only a cwd that no longer exists resolves lexically (its owner is
# gone); a live cwd with a missing target, or a prefix containing `..`, is
# skipped.
absolutize_ps_line() {
  local line="$1" prefix pid cwd dir abs="" from to
  prefix=$(extract_worktree_path_from_psline "$line")
  case "$prefix" in
    ''|/*) printf '%s\n' "$line"; return 0 ;;
  esac
  pid=$(pid_from_psline "$line")
  cwd=$(process_cwd "$pid")
  if [ -n "$cwd" ]; then
    dir="$cwd/$prefix"
    if [ -d "$cwd" ]; then
      [ -d "$dir/temp/u7s" ] && abs=$(cd -P "$dir" 2>/dev/null && pwd -P)
    else
      case "/$prefix/" in
        */../*) ;;
        *) abs=$(printf '%s' "$dir" | sed -E 's#(/\.)+(/|$)#/#g; s#//+#/#g; s#(.)/$#\1#') ;;
      esac
    fi
  fi
  if [ -z "$abs" ]; then
    echo "[hygiene] orphan-skip (unresolvable workdir): $(proc_type_from_psline "$line") pid=${pid} args=${line}" >&2
    return 0
  fi
  from="$prefix/temp/u7s"
  to="$abs/temp/u7s"
  printf '%s\n' "${line/"$from"/$to}"
}

absolutize_ps_lines() {
  local line
  while IFS= read -r line; do
    [ -n "$line" ] && absolutize_ps_line "$line"
  done <<< "$1"
  return 0
}

# Cross-references candidate process lines (pre-filtered `ps aux` output)
# against the live-worktree path list and emits one
# `pid|proc_type|dead_worktree_path` record per orphan: a process whose
# embedded worktree path is no longer in the live set. Pure text
# processing, so the test suite can feed synthetic `ps`/worktree-list
# output instead of needing real orphaned processes on the test machine.
find_orphans() {
  local ps_output="$1" live_worktrees="$2"
  local line ptype wpath pid
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    ptype=$(proc_type_from_psline "$line")
    [ -n "$ptype" ] || continue
    wpath=$(extract_worktree_path_from_psline "$line")
    [ -n "$wpath" ] || continue
    if ! grep -qxF "$wpath" <<<"$live_worktrees"; then
      pid=$(pid_from_psline "$line")
      printf '%s|%s|%s\n' "$pid" "$ptype" "$wpath"
    fi
  done <<< "$ps_output"
}

# Emits a `pid|apiserver|worktree_path` record for every u7s-apiserver whose
# executable lies under an ai/worktrees/agent-<id> directory that no longer
# exists. Test fixtures start the apiserver with state under $TMPDIR, so the
# `/temp/u7s` workdir signal never sees it; its binary path is the only
# ownership evidence, and a gone worktree has no owner left to protect.
find_gone_worktree_apiservers() {
  local ps_output="$1"
  local line exe wt
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    [ "$(proc_type_from_psline "$line")" = "apiserver" ] || continue
    exe=$(printf '%s' "$line" | awk '{print $11}')
    wt=$(printf '%s' "$exe" | { grep -oE '^.*/ai/worktrees/agent-[^/]+/' || true; } | sed 's#/$##')
    [ -n "$wt" ] || continue
    [ ! -d "$wt" ] || continue
    printf '%s|apiserver|%s\n' "$(pid_from_psline "$line")" "$wt"
  done <<< "$ps_output"
}

# Emits a `pid|konnectivity-server|worktree_path` record for every
# konnectivity-server whose worktree is still live but which has no
# u7s-apiserver of the same workdir in the scan. konnectivity-server only
# exists to serve that apiserver (scripts/u7s-start.sh starts it after the
# apiserver), so an apiserver-less one is a leftover squatting the slot's
# konnectivity ports -- invisible to find_orphans because the mayor checkout
# (and any other live worktree) is never "gone". The live-agents guard is
# applied by the caller.
find_apiserverless_konnectivity() {
  local ps_output="$1" live_worktrees="$2"
  local line wpath pid api_paths
  api_paths=$(while IFS= read -r line; do
    [ "$(proc_type_from_psline "$line")" = "apiserver" ] || continue
    extract_worktree_path_from_psline "$line"
  done <<< "$ps_output")
  while IFS= read -r line; do
    [ "$(proc_type_from_psline "$line")" = "konnectivity-server" ] || continue
    wpath=$(extract_worktree_path_from_psline "$line")
    [ -n "$wpath" ] || continue
    grep -qxF "$wpath" <<<"$live_worktrees" || continue
    if grep -qxF "$wpath" <<<"$api_paths"; then continue; fi
    if [ -z "$(agent_id_from_worktree_path "$wpath")" ]; then
      is_worker_slot_konnectivity_port "$(konnectivity_port_from_psline "$line")" || continue
    fi
    pid=$(pid_from_psline "$line")
    printf '%s|konnectivity-server|%s\n' "$pid" "$wpath"
  done <<< "$ps_output"
}

# Emits a `pid|apiserver|path` / `pid|scheduler|path` record for every
# u7s-apiserver / u7s-scheduler of a worker-less checkout (the mayor's: no
# agent-<id> path) on a worker-slot port (6444-6448). The mayor checkout
# never legitimately owns a worker slot (its stack is slot 0, 6443), so such a
# process is a leftover squatting the slot -- unless a live agent worktree's
# apiserver/scheduler in the scan is on that same port, in which case the slot
# is in use and ownership is unclear, so nothing is flagged. The port must be
# provable from the process's own args/kubeconfig; otherwise it is left alone.
# The caller applies the rescan grace.
find_mayor_worker_slot_squatters() {
  local ps_output="$1" live_worktrees="$2"
  local line ptype wpath port agent_ports
  agent_ports=$(while IFS= read -r line; do
    [ -n "$line" ] || continue
    ptype=$(proc_type_from_psline "$line")
    [ "$ptype" = "apiserver" ] || [ "$ptype" = "scheduler" ] || continue
    wpath=$(extract_worktree_path_from_psline "$line")
    [ -n "$(agent_id_from_worktree_path "$wpath")" ] || continue
    apiserver_port_from_psline "$line"
  done <<< "$ps_output")
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    ptype=$(proc_type_from_psline "$line")
    [ "$ptype" = "apiserver" ] || [ "$ptype" = "scheduler" ] || continue
    wpath=$(extract_worktree_path_from_psline "$line")
    [ -n "$wpath" ] || continue
    grep -qxF "$wpath" <<<"$live_worktrees" || continue
    [ -z "$(agent_id_from_worktree_path "$wpath")" ] || continue
    port=$(apiserver_port_from_psline "$line")
    is_worker_slot_apiserver_port "$port" || continue
    if grep -qxF "$port" <<<"$agent_ports"; then continue; fi
    printf '%s|slot-squatter-%s|%s\n' "$(pid_from_psline "$line")" "$ptype" "$wpath"
  done <<< "$ps_output"
}

# The agent-id embedded in a worktree path shaped .../ai/worktrees/agent-<id>
# (the convention every worker worktree in this repo is created under), or
# empty if the path doesn't match that shape -- the mayor's own checkout has
# no such suffix and is therefore never a candidate for the live-agents
# guard below.
agent_id_from_worktree_path() {
  printf '%s' "$1" | { grep -oE 'ai/worktrees/agent-[^/]+$' || true; } | sed -E 's#^ai/worktrees/agent-##'
}

# Every agent-id in a path, one per line: a path can nest worktrees (decoys a
# worker spawns inside its own), and the outer worker owns them all.
agent_ids_in_path() {
  printf '%s' "$1" | { grep -oE 'ai/worktrees/agent-[^/]+' || true; } | sed -E 's#^ai/worktrees/agent-##'
}

# Drops any find_orphans record whose embedded worktree belongs to a
# worker/agent-<id> the --live-agents set still reports as running -- a
# live worker's host processes must never be killed just because their
# worktree path looks orphaned by path-existence alone. Applied once, up
# front, so the SAME filtered set feeds both the kill loop and the
# post-kill verify scan in step_a_orphaned_processes -- a protected orphan
# re-appearing in that verify scan is EXPECTED (nothing tried to kill it)
# and must never register as a failed kill.
filter_orphans_by_live_agents() {
  local orphans="$1" live_agents="$2"
  local line pid ptype wpath agent_id
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    IFS='|' read -r pid ptype wpath <<< "$line"
    while IFS= read -r agent_id; do
      [ -n "$agent_id" ] && agent_id_is_live "$agent_id" "$live_agents" && continue 2
    done <<< "$(agent_ids_in_path "$wpath")"
    printf '%s\n' "$line"
  done <<< "$orphans"
}

stale_records() {
  local ps_out="$1" live="$2"
  filter_orphans_by_live_agents "$(find_orphans "$ps_out" "$live"; find_apiserverless_konnectivity "$ps_out" "$live"; find_mayor_worker_slot_squatters "$ps_out" "$live"; find_gone_worktree_apiservers "$ps_out")" "$LIVE_AGENTS"
}

scan_ps() {
  absolutize_ps_lines "$(ps aux | grep -E 'u7s-apiserver|u7s-scheduler|konnectivity-server|sample-run-metrics.sh' | grep -v grep || true)"
}

step_a_orphaned_processes() {
  local live ps_out line pid ptype wpath
  local orphans=() still_alive=()

  live=$(git -C "$REPO_ROOT" worktree list --porcelain | awk '/^worktree / {print $2}')
  ps_out=$(scan_ps)
  [ -z "$ps_out" ] && return 0

  # An apiserver-less konnectivity-server is also what a live stack looks like
  # for a moment while its apiserver restarts, and a worker-slot-port mayor
  # process may be mid-handoff; only kill one seen in two scans.
  if [ -n "$(filter_orphans_by_live_agents "$(find_apiserverless_konnectivity "$ps_out" "$live"; find_mayor_worker_slot_squatters "$ps_out" "$live")" "$LIVE_AGENTS")" ]; then
    sleep "${HYGIENE_RESCAN_GRACE_S:-15}"
    ps_out=$(scan_ps)
  fi

  while IFS= read -r line; do
    [ -n "$line" ] && orphans+=("$line")
  done < <(stale_records "$ps_out" "$live")
  [ "${#orphans[@]}" -eq 0 ] && return 0

  for line in "${orphans[@]}"; do
    IFS='|' read -r pid ptype wpath <<< "$line"
    echo "[hygiene] orphan-kill: ${ptype} pid=${pid} workdir=${wpath}"
    # Only the classified pid: a path pattern can also match another owner's
    # process (the operator's slot-0 stack shares the mayor checkout path).
    run_cmd kill "$pid"
  done

  # Dry-run never actually killed anything, so a re-scan finding the same
  # processes still alive isn't a failure -- skip verification entirely.
  [ "${DRY_RUN:-0}" = "1" ] && return 0

  # Verify: any orphan pattern that still matches after the kill is a
  # failure -- surface it instead of silently retrying (a process that
  # survives one kill may be zombied/reparented and needs manual
  # investigation).
  ps_out=$(scan_ps)
  while IFS= read -r line; do
    [ -n "$line" ] && still_alive+=("$line")
  done < <(stale_records "$ps_out" "$live")

  if [ "${#still_alive[@]}" -gt 0 ]; then
    for line in "${still_alive[@]}"; do
      echo "[hygiene] orphan-kill-FAILED: $line" >&2
    done
    return 1
  fi
  return 0
}

# ---------------------------------------------------------------------------
# STEP B -- worktree metadata.
# ---------------------------------------------------------------------------
step_b_prune_worktrees() {
  echo "worktree-hygiene: STEP B: pruning worktree metadata"
  run_cmd git -C "$REPO_ROOT" worktree prune -v
}

# ---------------------------------------------------------------------------
# STEP C -- stale worker branches, in-flight-safe.
# ---------------------------------------------------------------------------

# Branches currently checked out in ANY worktree (the `branch
# refs/heads/<name>` lines of `git worktree list --porcelain`) -- these are
# in-flight workers (or the mayor's own checkout) and must never be
# force-deleted, including ones with no upstream pushed yet.
checked_out_branches() {
  printf '%s' "$1" | awk '/^branch refs\/heads\// {sub("refs/heads/","",$2); print $2}'
}

# True (exit 0) iff `branch` is in the given newline-separated
# checked_out_branches set -- the in-flight guard.
is_checked_out() {
  local branch="$1" checked_out="$2"
  grep -qxF "$branch" <<<"$checked_out"
}

# True (exit 0) iff `branch` has commits not yet reflected (by patch-id) in
# origin/main -- still unmerged, even via a squash-merge that `git branch
# --merged` would miss. Exercises real git rather than synthetic text
# because patch-id comparison genuinely needs two commit graphs; the test
# suite runs this against a disposable sandbox git repo.
is_unmerged_by_patch_id() {
  local branch="$1"
  [ -n "$(git -C "$REPO_ROOT" cherry origin/main "$branch" 2>/dev/null)" ]
}

# True (exit 0) iff `branch` appears in the given newline-separated list of
# open PRs' head branch names. Observed 2026-08-28: PR #1433's commits
# reached main via a different PR (#1435) while #1433 itself was still
# open -- is_unmerged_by_patch_id alone would call #1433's branch "safe to
# delete" since its patch-id is already in origin/main, but deleting a
# branch with an open PR makes GitHub auto-close that PR, destroying its
# review state and any unresolved threads. patch-id cannot see this; only
# a PR-state check can.
has_open_pr() {
  local branch="$1" open_pr_branches="$2"
  [ -n "$branch" ] || return 1
  grep -qxF "$branch" <<<"$open_pr_branches"
}

# All open PRs as "<headRefName> <headRefOid>" lines -- the shared query behind
# has_open_pr's exact-match check. `--limit` is set well above `gh pr list`'s
# default page cap (30): without it, a repo with more than 30 open PRs would
# silently truncate this list, and a branch whose PR fell past the cap would
# then look exactly like a branch with no open PR at all -- has_open_pr's
# exact match can't tell a missing entry from a truncated one. Shared by
# STEP C and STEP F so this fix (and the single `gh` call per invocation
# each already relies on) lives in one place.
fetch_open_pr_branches() {
  gh pr list -R litehop/u7s --state open --limit 1000 --json headRefName,headRefOid --jq '.[] | "\(.headRefName) \(.headRefOid)"'
}

# Open-PR head list, fetched at most once per run and shared by every
# destructive step (C, D, F, G) whatever the branch is named. Each step calls it
# itself and returns 1 on a `gh` failure, so no step can delete with an empty
# list.
OPEN_PR_BRANCHES=""
OPEN_PR_OIDS=""
OPEN_PR_LOADED=0
load_open_prs() {
  [ "$OPEN_PR_LOADED" = 1 ] && return 0
  local raw
  raw=$(fetch_open_pr_branches) || return 1
  OPEN_PR_BRANCHES=$(printf '%s\n' "$raw" | awk 'NF {print $1}')
  OPEN_PR_OIDS=$(printf '%s\n' "$raw" | awk 'NF > 1 {print $2}')
  OPEN_PR_LOADED=1
}

# True (exit 0) iff `branch` is `worker/agent-<id>` and a live worktree
# directory ai/worktrees/agent-<id> exists, regardless of which branch that
# worktree currently has checked out. Observed 2026-08-28: a worker
# switched its worktree to a scratch branch mid-dispatch to build a
# throwaway PR, leaving worker/agent-<id> checked out nowhere -- the
# in-flight guard (is_checked_out) alone is blind to this, since it only
# protects a branch that's CURRENTLY checked out somewhere. The worktree
# directory name encodes the agent id directly, so this is a plain
# name-to-directory lookup rather than a snapshot of what's checked out
# right now.
has_live_worktree_dir() {
  local branch="$1" repo_root="$2"
  local agent_id="${branch#worker/agent-}"
  [ "$agent_id" != "$branch" ] && [ -d "$repo_root/ai/worktrees/agent-$agent_id" ]
}

step_c_stale_worker_branches() {
  run_cmd git -C "$REPO_ROOT" fetch origin main
  local porcelain checked_out branch
  porcelain=$(git -C "$REPO_ROOT" worktree list --porcelain)
  checked_out=$(checked_out_branches "$porcelain")
  load_open_prs || return 1
  while IFS= read -r branch; do
    [ -n "$branch" ] || continue
    case "$branch" in
      worker/agent-*) ;;
      *) continue ;;
    esac
    is_live_agent_branch "$branch" "$LIVE_AGENTS" && continue
    is_checked_out "$branch" "$checked_out" && continue
    is_unmerged_by_patch_id "$branch" && continue
    has_open_pr "$branch" "$OPEN_PR_BRANCHES" && continue
    has_live_worktree_dir "$branch" "$REPO_ROOT" && continue
    echo "worktree-hygiene: STEP C: deleting stale branch $branch"
    run_cmd git -C "$REPO_ROOT" branch -D "$branch"
  done < <(git -C "$REPO_ROOT" for-each-ref --format='%(refname:short)' refs/heads/)
}

# ---------------------------------------------------------------------------
# STEP D -- non-worker branches with a gone upstream.
# ---------------------------------------------------------------------------

# Extracts branch names whose tracked upstream is `[gone]` from
# `git for-each-ref --format='%(refname:short) %(upstream:track)'` output.
# Pure text processing, so the test suite can feed synthetic for-each-ref
# lines without needing a real stale-upstream branch on disk.
gone_upstream_branches() {
  printf '%s' "$1" | awk '$2 == "[gone]" {print $1}'
}

# True iff an archive/*-findings tag points exactly at `branch`'s tip, so
# deleting the branch loses nothing even though it is unmerged.
branch_archived_as_tag() {
  [ -n "$(git -C "$REPO_ROOT" tag -l 'archive/*-findings*' --points-at "refs/heads/$1")" ]
}

step_d_gone_upstream_branches() {
  local refs branch checked_out rc=0
  load_open_prs || return 1
  refs=$(git -C "$REPO_ROOT" for-each-ref --format='%(refname:short) %(upstream:track)' refs/heads/)
  checked_out=$(checked_out_branches "$(git -C "$REPO_ROOT" worktree list --porcelain)")
  while IFS= read -r branch; do
    [ -n "$branch" ] || continue
    # A merged worker branch's upstream goes [gone] the instant the merge
    # queue deletes its remote head, which can race ahead of the tick that
    # reaps its worktree. `git branch -d` refuses to delete a branch checked
    # out in ANY live worktree regardless of merge state, and that refusal
    # would otherwise abort this whole run via `set -e` (see file header) --
    # leave it for the tick's reap (or the next hygiene run once the
    # worktree is gone) instead of erroring on a benign, self-resolving race.
    is_live_agent_branch "$branch" "$LIVE_AGENTS" && continue
    is_checked_out "$branch" "$checked_out" && continue
    has_open_pr "$branch" "$OPEN_PR_BRANCHES" && continue
    echo "worktree-hygiene: STEP D: deleting gone-upstream branch $branch"
    if branch_archived_as_tag "$branch"; then
      run_cmd git -C "$REPO_ROOT" branch -D "$branch" || rc=1
    elif ! run_cmd git -C "$REPO_ROOT" branch -d "$branch"; then
      echo "worktree-hygiene: STEP D: $branch is unmerged and not archived as a tag; keeping it" >&2
      rc=1
    fi
  done < <(gone_upstream_branches "$refs")
  return $rc
}

# ---------------------------------------------------------------------------
# STEP E -- findings-enforcement drift backstop.
#
# CI's check-findings-closed-bead-refs.sh reads .beads/issues.jsonl, the
# git-tracked bd export, which only refreshes at session-wrap commits and
# loses a bead entirely once it closes AND is later `bd prune`-d -- two
# documented holes on that check's own bead. This step reads LIVE bd
# state instead (bd IS available in the mayor's own environment, unlike
# CI's), closing both: a bead closed since the export was last committed,
# and a bead pruned after closing, which the export-based check can only
# treat as "no signal" since it can't tell "pruned" apart from "not
# exported yet". Live bd has no such staleness excuse, so this step
# treats "no live record at all" as ALSO stale, unlike the CI check.
#
# WARN-ONLY, not auto-delete: unlike STEP A-D/F (process kills, worktree
# metadata pruning, branch deletion -- none of which touch the tracked
# tree or need a commit), deleting a findings/*.md file requires
# committing that deletion. An unattended cron sweep committing tree
# changes on its own is a materially bigger action than anything else in
# this loop, so this step reports loudly and leaves the delete-and-commit
# to a human or a follow-up workflow.
# ---------------------------------------------------------------------------

# Bead ID from a findings file's `Bead: <id>` header (first 5 lines), or
# empty if absent. Extracts only the leading bead-ID token, stopping before
# any trailing descriptive text (e.g. a parenthetical naming related beads)
# -- the old whitespace-stripped whole-line slurp mangled such a header into
# a compound string that would never match any live bd record, making this
# step warn to delete a finding that's actually still open.
bead_id_from_finding() {
  local f="$1" bead_line
  bead_line=$(head -n 5 "$f" | grep -m1 -E '^Bead: ' || true)
  printf '%s' "$bead_line" | grep -oE 'mayor-[a-z0-9.]+' | sed -n 1p
}

# True (exit 0) iff a bead in the given live-bd status is stale enough to
# warn about: closed, or an empty status (bd has no live record at all --
# pruned after closing, or a bad reference; either way there's nothing left
# to cross-reference).
is_stale_bead_status() {
  local status="$1"
  [ "$status" = "closed" ] || [ -z "$status" ]
}

step_e_stale_findings() {
  local findings f bead_id status
  findings=$(git -C "$REPO_ROOT" ls-files 'ai/findings/*.md' | grep -v '^ai/findings/legacy/') || true
  [ -n "$findings" ] || return 0

  while IFS= read -r f; do
    [ -n "$f" ] || continue
    bead_id=$(bead_id_from_finding "$REPO_ROOT/$f")
    [ -n "$bead_id" ] || continue
    status=$(bd -C "$REPO_ROOT" show "$bead_id" --json 2>/dev/null | jq -r '.[0]?.status // empty') || true
    if is_stale_bead_status "$status"; then
      if [ -z "$status" ]; then
        echo "[hygiene] stale-finding: $f references $bead_id, which bd has no live record of (pruned, or a bad reference) -- delete it, git history is the archive"
      else
        echo "[hygiene] stale-finding: $f references $bead_id, which is closed -- delete it, git history is the archive"
      fi
    fi
  done <<< "$findings"
}

# ---------------------------------------------------------------------------
# STEP F -- orphaned origin/worker/agent-* branches.
#
# The merge queue deletes a PR's head branch ON MERGE, and STEP C above
# deletes a stale LOCAL worker/agent-* branch -- but neither ever touches a
# branch that only exists on origin with no local trace at all: a crashed
# worker (dead before it ever opened a PR) or a closed-unmerged PR (closing
# a PR does not delete its branch) both leave exactly that. Nothing else in
# this script, or in the merge queue, ever revisits it, so these accumulate
# on origin indefinitely (observed: ~30 orphaned origin/worker/agent-*
# branches before this step existed).
# ---------------------------------------------------------------------------

# worker/agent-<id> branch names that currently exist on origin, queried
# directly via `ls-remote` rather than local refs/remotes/origin/* -- unlike
# STEP C/D's targets, a crashed worker's branch may have no local ref at all
# to iterate (its worktree, and often its local branch, are already gone).
origin_worker_branches() {
  local repo_root="$1"
  git -C "$repo_root" ls-remote --heads origin 'worker/agent-*' 2>/dev/null | awk '{print $2}' | sed -E 's#^refs/heads/##'
}

# Archives `branch` (an origin worker branch about to be deleted) as tag
# archive/<bead>-findings, pushed to origin, iff it carries commits not in
# origin/main that touch ai/findings/. Audit workers commit their findings doc
# with no PR (main is protected), so such a branch can hold the only copy.
# Returns 0 when nothing needs archiving or the archive is in place; nonzero
# when the archive could not be made, so the caller keeps the branch.
archive_findings_branch() {
  local branch="$1" files bead name tip f
  git -C "$REPO_ROOT" fetch -q origin "refs/heads/$branch" || return 1
  tip=$(git -C "$REPO_ROOT" rev-parse FETCH_HEAD)
  files=$(git -C "$REPO_ROOT" log --name-only --format= "$tip" --not origin/main -- ai/findings/ | sort -u)
  [ -n "$files" ] || return 0
  bead=""
  while IFS= read -r f; do
    bead=$(git -C "$REPO_ROOT" show "$tip:$f" 2>/dev/null | head -n 5 | { grep -m1 -E '^Bead: ' || true; } | sed -E 's/^Bead: *//' | awk '{print $1}')
    [ -n "$bead" ] && break
  done <<<"$files"
  [ -n "$bead" ] || bead="${branch//\//-}"
  name="archive/$bead-findings"
  if git -C "$REPO_ROOT" rev-parse -q --verify "refs/tags/$name" >/dev/null \
    && [ "$(git -C "$REPO_ROOT" rev-parse "refs/tags/$name^{commit}")" != "$tip" ]; then
    name="$name-${tip:0:8}"
  fi
  echo "worktree-hygiene: archiving $branch as tag $name before delete" >&2
  run_cmd git -C "$REPO_ROOT" tag -f "$name" "$tip" || return 1
  run_cmd git -C "$REPO_ROOT" push -q origin "refs/tags/$name" || return 1
  if [ "${DRY_RUN:-0}" != "1" ] &&
    [ "$(git -C "$REPO_ROOT" ls-remote origin "refs/tags/$name" | awk '{print $1}')" != "$(git -C "$REPO_ROOT" rev-parse "refs/tags/$name")" ]; then
    echo "worktree-hygiene: tag $name is not on origin after push; keeping $branch" >&2
    return 1
  fi
  reap_archived_local_branch "$branch" "$tip"
}

# Once a findings branch is archived, its local branch and worktree only make
# the tick report no-pr-for-branch. Removed only when the local branch holds
# nothing beyond the archived tip and the worktree is clean; otherwise kept
# loudly. Never fails the archive: the tag is already pushed.
reap_archived_local_branch() {
  local branch="$1" tip="$2" local_tip path
  local_tip=$(git -C "$REPO_ROOT" rev-parse -q --verify "refs/heads/$branch") || return 0
  if ! git -C "$REPO_ROOT" merge-base --is-ancestor "$local_tip" "$tip"; then
    echo "worktree-hygiene: local $branch has commits beyond the archived tip; keeping local branch and worktree" >&2
    return 0
  fi
  path=$(git -C "$REPO_ROOT" worktree list --porcelain | awk -v b="refs/heads/$branch" '/^worktree / {p=substr($0, 10)} $0 == "branch " b {print p}')
  if [ -n "$path" ]; then
    if [ -n "$(git -C "$path" status --porcelain 2>/dev/null)" ] || worktree_op_in_progress "$path"; then
      echo "worktree-hygiene: archived $branch but worktree $path is dirty or mid-operation; keeping it and the local branch" >&2
      return 0
    fi
    echo "worktree-hygiene: removing archived worktree $path"
    run_cmd git -C "$REPO_ROOT" worktree remove "$path" || { echo "worktree-hygiene: could not remove $path; keeping it" >&2; return 0; }
  fi
  run_cmd git -C "$REPO_ROOT" branch -D "$branch" >/dev/null
}

step_f_orphaned_origin_branches() {
  local branch
  load_open_prs || return 1
  while IFS= read -r branch; do
    [ -n "$branch" ] || continue
    is_live_agent_branch "$branch" "$LIVE_AGENTS" && continue
    has_open_pr "$branch" "$OPEN_PR_BRANCHES" && continue
    if ! archive_findings_branch "$branch"; then
      echo "worktree-hygiene: could not archive findings on $branch; keeping it" >&2
      continue
    fi
    echo "worktree-hygiene: STEP F: deleting origin branch $branch"
    run_cmd git -C "$REPO_ROOT" push origin --delete "$branch"
  done < <(origin_worker_branches "$REPO_ROOT")
}

# ---------------------------------------------------------------------------
# STEP G -- finished worktrees, keyed on worktree liveness, not branch name.
#
# Scope: every ai/worktrees/agent-<id> and temp/review-scratch/<name> whose id
# is not live. STEP C/D skip any branch that is checked out or has a worktree
# dir, so a worktree must go first. Tracked-clean with HEAD on a remote ref or
# archive/* tag: `git worktree remove`, whatever the branch is named and even
# with an open PR (the PR needs only the remote branch). Dirty or with commits
# on no remote: a patch/bundle goes to temp/hygiene-salvage/ and the worktree
# is kept. A kept worktree still loses its target/ and temp/research/*-target.
# After removal a non-worker branch is deleted unless an open PR matches its
# name, upstream, or HEAD's sha; worker/agent-* branches are left to STEP C.
# ---------------------------------------------------------------------------
#
# STEP F deletes a closed-unmerged PR's origin branch, after which HEAD is on
# no remote ref; GitHub still holds its commits at refs/pull/<N>/head, so a
# HEAD reachable from a non-open PR's pull-ref tip counts as pushed too.
# (Chosen over reaping inside STEP F: this keeps every guard in one place and
# also catches review-fix worktrees on differently named local branches and
# worktrees stranded by earlier runs.)

# Tips of refs/pull/<N>/head on origin, fetched once per run. A failed
# ls-remote leaves the list empty, which only keeps worktrees.
PULL_REF_TIPS=""
PULL_REF_TIPS_LOADED=0
load_pull_ref_tips() {
  [ "$PULL_REF_TIPS_LOADED" = 1 ] && return 0
  PULL_REF_TIPS=$(git -C "$REPO_ROOT" ls-remote origin 'refs/pull/*/head' 2>/dev/null | awk '{print $1}' || true)
  PULL_REF_TIPS_LOADED=1
}

# True (exit 0) iff `sha` equals or is an ancestor of the tip of a closed PR's
# pull ref. Open PRs' tips are excluded: their review state lives on the
# branch, not just the commits. A tip missing locally fails the ancestry
# check, so the worktree is kept.
reachable_from_closed_pr() {
  local sha="$1" tips
  tips=$(grep -vxFf <(printf '%s\n' "$OPEN_PR_OIDS") <<<"$PULL_REF_TIPS" |
    git -C "$REPO_ROOT" cat-file --batch-check='%(objectname) %(objecttype)' 2>/dev/null |
    awk '$2 == "commit" {print "^" $1}' || true)
  [ -n "$tips" ] || return 1
  # rev-list prints `sha` only if no tip reaches it; a git failure must read
  # as "not reachable", never as empty output.
  local outside
  outside=$({ echo "$sha"; echo "$tips"; } | git -C "$REPO_ROOT" rev-list -n1 --stdin 2>/dev/null) || return 1
  [ -z "$outside" ]
}

# Worktrees in STEP G's scope: every registered ai/worktrees/agent-<id> plus
# temp/review-scratch/<name>, as "<path><TAB><id>" lines.
reapable_worktree_scope() {
  local path id
  while IFS= read -r path; do
    [ -n "$path" ] || continue
    id=$(agent_id_from_worktree_path "$path" || true)
    case "$path" in
      */temp/review-scratch/*) id="${path##*/}" ;;
    esac
    [ -n "$id" ] || continue
    printf '%s\t%s\n' "$path" "$id"
  done < <(git -C "$REPO_ROOT" worktree list --porcelain | awk '/^worktree / {print substr($0, 10)}')
}

# Saves what exists only in `path` (tracked changes as a patch, commits on no
# remote as a bundle) under temp/hygiene-salvage/ so it survives even if the
# kept worktree is later deleted by hand.
salvage_worktree() {
  local path="$1" id="$2" dir stamp out tmp rc=0 ok
  dir="$REPO_ROOT/temp/hygiene-salvage"
  stamp="$(date -u +%Y%m%dT%H%M%SZ)-$(git -C "$path" rev-parse --short HEAD 2>/dev/null || echo nohead)"
  mkdir -p "$dir" || return 1
  if [ -n "$(git -C "$path" status --porcelain --untracked-files=no 2>/dev/null)" ]; then
    out="$dir/$id-$stamp.patch"
    ok=0
    if [ ! -e "$out" ]; then
      if git -C "$path" diff --binary HEAD >"$out" 2>/dev/null; then ok=1; else rm -f "$out"; fi
    else
      tmp="$out.cmp.$$"
      if git -C "$path" diff --binary HEAD >"$tmp" 2>/dev/null && cmp -s "$tmp" "$out"; then ok=1; fi
      rm -f "$tmp"
    fi
    if [ "$ok" = 1 ]; then
      echo "worktree-hygiene: STEP G SALVAGE: $path has uncommitted changes; patch saved to $out; worktree kept" >&2
    else
      echo "worktree-hygiene: STEP G SALVAGE FAILED: could not write patch $out for $path; worktree kept" >&2
      rc=1
    fi
  fi
  if [ -n "$(git -C "$path" ls-files --others --exclude-standard 2>/dev/null)" ]; then
    out="$dir/$id-$stamp-untracked.tar"
    ok=0
    if [ ! -e "$out" ]; then
      if git -C "$path" ls-files --others --exclude-standard -z 2>/dev/null | tar -C "$path" --null -T - -cf "$out" 2>/dev/null; then
        ok=1
      else
        rm -f "$out"
      fi
    fi
    if [ "$ok" = 1 ]; then
      echo "worktree-hygiene: STEP G SALVAGE: $path has untracked files; archive saved to $out; worktree kept" >&2
    else
      echo "worktree-hygiene: STEP G SALVAGE FAILED: could not write untracked archive $out for $path; worktree kept" >&2
      rc=1
    fi
  fi
  if [ -n "$(git -C "$path" rev-list HEAD --not --remotes 2>/dev/null)" ]; then
    out="$dir/$id-$stamp.bundle"
    ok=0
    if [ -e "$out" ]; then
      git -C "$path" bundle verify "$out" >/dev/null 2>&1 && ok=1
    elif git -C "$path" bundle create "$out" HEAD --not --remotes >/dev/null 2>&1; then
      ok=1
    else
      rm -f "$out"
    fi
    if [ "$ok" = 1 ]; then
      echo "worktree-hygiene: STEP G SALVAGE: $path has commits on no remote; bundle saved to $out; worktree kept" >&2
    else
      echo "worktree-hygiene: STEP G SALVAGE FAILED: could not write bundle $out for $path; worktree kept" >&2
      rc=1
    fi
  fi
  return "$rc"
}

# Minutes of quiet required of a worktree (any file's mtime, target/ included)
# before STEP L/G/K may touch it; 0 disables the mtime check. main() resets
# this from --busy-minutes so a stray inherited value never weakens a real run.
BUSY_MINUTES="${BUSY_MINUTES:-30}"

# One `lsof` listing of every open path (cwd included) per step: it costs
# seconds, so it is shared by all worktrees the step examines.
refresh_busy_snapshot() {
  BUSY_LSOF=$(lsof -n -Fn 2>/dev/null | grep '^n' || true)
  BUSY_LSOF_TAKEN=1
}

# Exit 0 (and print why) iff something may still be using `path`: a process
# has its cwd or any open file under it, a process command line mentions it
# (cargo/rustc), or a file under it changed in the last BUSY_MINUTES. The
# mayor's ListAgents reports workers "completed" while their background
# builds and tests still run, so liveness alone cannot protect a worktree.
worktree_busy() {
  local path="$1" hit
  [ -n "${BUSY_LSOF_TAKEN:-}" ] || refresh_busy_snapshot
  if [ -z "$BUSY_LSOF" ]; then
    echo "lsof listed no open files, so use of the worktree cannot be ruled out"
    return 0
  fi
  hit=$(printf '%s\n' "$BUSY_LSOF" | awk -v p="$path" '{ f = substr($0, 2); if (f == p || index(f, p "/") == 1) { print f; exit } }' || true)
  if [ -n "$hit" ]; then
    echo "a process has $hit open (cwd or file)"
    return 0
  fi
  worktree_busy_cheap "$path"
}

# The ps + mtime half of worktree_busy, with no lsof: cheap enough to re-run
# right before each destructive operation, after slow steps (a salvage copy)
# have given a process time to start using the worktree.
worktree_busy_cheap() {
  local path="$1" hit
  # git reports the canonical /private/var/... on macOS while a command line
  # may carry the /var/... symlink form, so match both.
  hit=$(ps -axww -o pid=,command= 2>/dev/null | BUSY_PATH="$path" BUSY_ALT="${path#/private}" awk \
    'index($0, "worktree-hygiene.sh") == 0 && (index($0, ENVIRON["BUSY_PATH"]) || index($0, ENVIRON["BUSY_ALT"])) { print $1; exit }' || true)
  if [ -n "$hit" ]; then
    echo "pid $hit has the worktree path on its command line"
    return 0
  fi
  if [ "$BUSY_MINUTES" -gt 0 ]; then
    hit=$(find "$path" -mmin "-$BUSY_MINUTES" -print -quit 2>/dev/null || true)
    if [ -n "$hit" ]; then
      echo "$hit was modified within the last $BUSY_MINUTES minutes"
      return 0
    fi
  fi
  return 1
}

# Logs and returns 0 iff `path` is busy; callers skip the worktree entirely.
skip_if_busy() {
  local why
  why=$(worktree_busy "$1") || return 1
  echo "worktree-hygiene: $2 BUSY: $1 is in use ($why); skipping it entirely" >&2
  return 0
}

# skip_if_busy for the moment just before a destructive operation.
skip_if_busy_now() {
  local why
  why=$(worktree_busy_cheap "$1") || return 1
  echo "worktree-hygiene: $2 BUSY: $1 became busy ($why) before $3; keeping it" >&2
  return 0
}

# `git worktree remove` silently deletes gitignored files, and temp/* is
# ignored. Everything under <path>/temp except temp/research (re-fetchable
# upstream caches and *-target build output) is copied to
# temp/hygiene-salvage/<id>-<stamp>-temp/ first. VM disk images are too large
# and are left to die with the worktree. Returns 1 if the copy failed; the
# caller must then keep the worktree.
salvage_ignored_temp() {
  local path="$1" id="$2" dest stamp need_kib avail_kib floor_kib
  [ -d "$path/temp" ] || return 0
  [ -z "$(find "$path/temp" -path "$path/temp/research" -prune -o \( -type f -o -type l \) \
    ! -name '*.qcow2' ! -name '*.img' ! -name '*.raw' ! -name '*.vmdk' ! -name '*.iso' ! -name diffdisk ! -name basedisk -print -quit 2>/dev/null)" ] && return 0
  need_kib=$(find "$path/temp" -path "$path/temp/research" -prune -o \( -type f -o -type l \) \
    ! -name '*.qcow2' ! -name '*.img' ! -name '*.raw' ! -name '*.vmdk' ! -name '*.iso' ! -name diffdisk ! -name basedisk \
    -exec du -sk {} + 2>/dev/null | awk '{s += $1} END {print s + 0}')
  avail_kib=$(df -Pk "$REPO_ROOT" 2>/dev/null | awk 'NR==2 {print $4}')
  # Already under the floor the copy cannot "newly cross" it, and refusing
  # would keep every worktree exactly when reclaiming matters most. Refuse only
  # when the copy leaves under 1 GiB of headroom or newly crosses the floor.
  floor_kib=$(( MIN_FREE_GIB * 1048576 ))
  if ! [[ "$avail_kib" =~ ^[0-9]+$ ]] \
    || [ "$need_kib" -gt $(( avail_kib - 1048576 )) ] \
    || { [ "$avail_kib" -ge "$floor_kib" ] && [ $(( avail_kib - need_kib )) -lt "$floor_kib" ]; }; then
    echo "worktree-hygiene: SALVAGE SKIPPED: copying $path/temp needs ${need_kib} KiB but ${avail_kib:-unknown} KiB is free on the volume of $REPO_ROOT, which would leave less than 1 GiB or newly cross the ${MIN_FREE_GIB} GiB minimum; worktree kept" >&2
    return 1
  fi
  stamp="$(date -u +%Y%m%dT%H%M%SZ)-$(git -C "$path" rev-parse --short HEAD 2>/dev/null || echo nohead)"
  dest="$REPO_ROOT/temp/hygiene-salvage/$id-$stamp-temp"
  if ! { mkdir -p "$REPO_ROOT/temp/hygiene-salvage" && mkdir "$dest"; } 2>/dev/null; then
    echo "worktree-hygiene: SALVAGE FAILED: cannot create $dest for $path/temp; worktree kept" >&2
    return 1
  fi
  if (
    set -o pipefail
    tar -C "$path/temp" --exclude=./research --exclude='*.qcow2' --exclude='*.img' --exclude='*.raw' \
      --exclude='*.vmdk' --exclude='*.iso' --exclude=diffdisk --exclude=basedisk -cf - . | tar -C "$dest" -xf -
  ) 2>/dev/null; then
    echo "worktree-hygiene: SALVAGE: copied ignored files of $path/temp (all but research/ and VM disk images) to $dest" >&2
  else
    rm -rf "$dest"
    echo "worktree-hygiene: SALVAGE FAILED: could not copy $path/temp to $dest; worktree kept" >&2
    return 1
  fi
}

reclaim_build_output() {
  local path="$1" dir
  for dir in "$path/target" "$path"/temp/research/*-target; do
    [ -d "$dir" ] || continue
    skip_if_busy_now "$path" "STEP G" "reclaiming build output" && return 0
    echo "worktree-hygiene: STEP G: reclaiming build output $dir"
    run_cmd rm -rf "$dir"
  done
}

# True iff `sha` is contained in a remote-tracking ref or an archive/* tag.
worktree_head_preserved() {
  [ -z "$(git -C "$REPO_ROOT" rev-list "$1" --not --remotes --tags='archive/*' 2>/dev/null)" ]
}

step_g_fix_round_worktrees() {
  local path agent_id branch upstream rc=0 sha removed remotes_fresh=1
  load_open_prs || return 1
  load_pull_ref_tips
  # Local remote-tracking refs may name commits origin has since deleted;
  # "HEAD is on a remote" is only trusted after a successful prune-fetch.
  if ! run_cmd git -C "$REPO_ROOT" fetch --prune origin; then
    echo "worktree-hygiene: STEP G WARNING: git fetch --prune origin failed; remote refs may be stale, so no worktree is removed this run" >&2
    remotes_fresh=0
  fi
  refresh_busy_snapshot
  while IFS=$'\t' read -r path agent_id; do
    [ -n "$path" ] || continue
    agent_id_is_live "$agent_id" "$LIVE_AGENTS" && continue
    skip_if_busy "$path" "STEP G" && continue
    removed=0
    branch=$(git -C "$path" rev-parse --abbrev-ref HEAD 2>/dev/null || true)
    sha=$(git -C "$path" rev-parse HEAD 2>/dev/null || true)
    if [ -z "$sha" ]; then
      echo "worktree-hygiene: STEP G: cannot read HEAD of $path; keeping it" >&2
    elif worktree_op_in_progress "$path"; then
      echo "worktree-hygiene: STEP G: $path is mid rebase/merge/cherry-pick; keeping it" >&2
    elif [ -n "$(git -C "$path" status --porcelain --untracked-files=no 2>/dev/null)" ] ||
      { ! worktree_head_preserved "$sha" && ! reachable_from_closed_pr "$sha"; }; then
      salvage_worktree "$path" "$agent_id" || rc=1
    elif [ "$remotes_fresh" != 1 ]; then
      echo "worktree-hygiene: STEP G: $path not removed (remote refs unverified); keeping it" >&2
    elif ! salvage_ignored_temp "$path" "$agent_id"; then
      rc=1
    elif skip_if_busy_now "$path" "STEP G" "removal"; then
      :
    else
      echo "worktree-hygiene: STEP G: removing worktree $path (branch ${branch:-detached}, HEAD $sha is on a remote or archive tag)"
      if run_cmd git -C "$REPO_ROOT" worktree remove "$path"; then
        removed=1
        # worker/agent-* branches are left to STEP C's merge and open-PR rules.
        case "$branch" in
          ""|HEAD|worker/agent-*) ;;
          *)
            upstream=$(git -C "$REPO_ROOT" rev-parse --abbrev-ref "$branch@{upstream}" 2>/dev/null || true)
            if has_open_pr "$branch" "$OPEN_PR_BRANCHES" || has_open_pr "$sha" "$OPEN_PR_OIDS" ||
              { [ -n "$upstream" ] && has_open_pr "${upstream#*/}" "$OPEN_PR_BRANCHES"; }; then
              echo "worktree-hygiene: STEP G: keeping branch $branch (open PR)"
            elif ! run_cmd git -C "$REPO_ROOT" branch -D "$branch"; then
              echo "worktree-hygiene: STEP G removed $path but could not delete branch $branch" >&2
              rc=1
            fi
            ;;
        esac
      else
        echo "worktree-hygiene: STEP G could not remove $path (locked or untracked files?); keeping it" >&2
        rc=1
      fi
    fi
    [ "$removed" = 1 ] || reclaim_build_output "$path"
  done < <(reapable_worktree_scope)
  return "$rc"
}

# ---------------------------------------------------------------------------
# STEP K -- finished verifier worktrees on a detached HEAD.
#
# A verifier checks out a PR head with `git checkout --detach FETCH_HEAD`, so
# its worktree has no branch: STEP C/D never see it and STEP G skips it. Reaped
# once the worker is gone: agent-id not live, no tracked changes, and HEAD an
# ancestor of origin/main or of an open PR's head (the commits survive there).
# `git worktree remove` is never forced, so untracked files keep a worktree
# (reported, exit 1).
# ---------------------------------------------------------------------------

head_reachable_from_main_or_open_pr() {
  local sha="$1" oid
  git -C "$REPO_ROOT" merge-base --is-ancestor "$sha" origin/main 2>/dev/null && return 0
  while IFS= read -r oid; do
    [ -n "$oid" ] || continue
    git -C "$REPO_ROOT" merge-base --is-ancestor "$sha" "$oid" 2>/dev/null && return 0
  done <<<"$OPEN_PR_OIDS"
  return 1
}

# True (exit 0) iff the worktree is stopped mid-rebase/merge/cherry-pick. Such
# a worktree reads as a detached HEAD, and removing it destroys the operation
# state (the todo list, conflict resolutions) that no ref preserves.
worktree_op_in_progress() {
  local path="$1" marker gitpath
  for marker in rebase-merge rebase-apply CHERRY_PICK_HEAD MERGE_HEAD; do
    gitpath=$(git -C "$path" rev-parse --path-format=absolute --git-path "$marker" 2>/dev/null) || return 0
    [ -e "$gitpath" ] && return 0
  done
  return 1
}

step_k_detached_verifier_worktrees() {
  local path agent_id sha rc=0
  load_open_prs || return 1
  refresh_busy_snapshot
  while IFS= read -r path; do
    [ -n "$path" ] || continue
    agent_id=$(agent_id_from_worktree_path "$path" || true)
    [ -n "$agent_id" ] || continue
    agent_id_is_live "$agent_id" "$LIVE_AGENTS" && continue
    [ "$(git -C "$path" rev-parse --abbrev-ref HEAD 2>/dev/null || true)" = HEAD ] || continue
    worktree_op_in_progress "$path" && continue
    [ -z "$(git -C "$path" status --porcelain --untracked-files=no 2>/dev/null)" ] || continue
    sha=$(git -C "$path" rev-parse HEAD 2>/dev/null) || continue
    head_reachable_from_main_or_open_pr "$sha" || continue
    skip_if_busy "$path" "STEP K" && continue
    salvage_ignored_temp "$path" "$agent_id" || { rc=1; continue; }
    skip_if_busy_now "$path" "STEP K" "removal" && continue
    echo "worktree-hygiene: STEP K: removing detached-HEAD worktree $path (HEAD $sha reachable from origin/main or an open PR)"
    if ! run_cmd git -C "$REPO_ROOT" worktree remove "$path"; then
      echo "worktree-hygiene: STEP K could not remove $path (locked or untracked files?); keeping it" >&2
      rc=1
    fi
  done < <(git -C "$REPO_ROOT" worktree list --porcelain | awk '/^worktree / {print $2}')
  return "$rc"
}

# ---------------------------------------------------------------------------
# STEP H -- main's cargo-audit status (read-only).
# ---------------------------------------------------------------------------
AUDIT_FAILING_RC=4

# Pure: `gh run list --json conclusion,...` output (arg 1, newest first) ->
# prints the newest decisive run as one JSON object, or nothing. Decisive =
# success, or failure/timed_out/startup_failure (an audit that cannot
# complete is as actionable as a red one). cancelled/skipped/neutral/
# action_required/anything else says nothing about the lockfile, so it is
# looked past.
audit_decisive_run() {
  printf '%s' "${1:-}" | jq -c '[.[] | select(.conclusion == "success" or .conclusion == "failure" or .conclusion == "timed_out" or .conclusion == "startup_failure")] | first // empty' 2>/dev/null || true
}

# Pure: same input -> prints ok | failing | unknown. Unknown = no decisive
# run, an empty list or unparseable input (nothing to judge).
audit_verdict() {
  local conclusion
  conclusion=$(audit_decisive_run "${1:-}" | jq -r '.conclusion' 2>/dev/null) || conclusion=""
  case "$conclusion" in
    success) echo ok ;;
    failure|timed_out|startup_failure) echo failing ;;
    *) echo unknown ;;
  esac
}

step_h_main_audit() {
  local json verdict run id url conclusion created advisories
  if ! json=$(gh run list -R litehop/u7s --workflow audit.yaml --branch main --status completed --limit 10 --json databaseId,conclusion,createdAt,event,url); then
    echo "worktree-hygiene: STEP H WARNING: could not query main's audit runs (gh failed); audit status unknown" >&2
    return 0
  fi
  verdict=$(audit_verdict "$json")
  case "$verdict" in
    ok) return 0 ;;
    unknown)
      echo "worktree-hygiene: STEP H WARNING: no decisive audit.yaml run among main's last completed runs (or unparseable gh output); audit status unknown" >&2
      return 0
      ;;
  esac
  run=$(audit_decisive_run "$json")
  id=$(printf '%s' "$run" | jq -r '.databaseId')
  url=$(printf '%s' "$run" | jq -r '.url')
  conclusion=$(printf '%s' "$run" | jq -r '.conclusion')
  created=$(printf '%s' "$run" | jq -r '.createdAt')
  advisories=$(gh run view "$id" -R litehop/u7s --log 2>/dev/null | grep -oE 'RUSTSEC-[0-9]{4}-[0-9]+|GHSA-[0-9a-z]{4}-[0-9a-z]{4}-[0-9a-z]{4}' | sort -u | tr '\n' ' ' || true)
  echo "worktree-hygiene: STEP H ALERT: main's latest decisive audit.yaml run is red: run $id $conclusion at $created: $url -- advisories: ${advisories:-none extracted}. Investigate and dispatch a bump bead." >&2
  return "$AUDIT_FAILING_RC"
}

# ---------------------------------------------------------------------------
# STEP I -- orphaned self-matching wait loops.
# `until ! pgrep -f "<pattern>"; do sleep N; done` (also `while pgrep -f ...`,
# or a compound condition such as `until [ -f F ] && ! pgrep -f ...`) matches
# its own command line, so it never exits. Kill such a loop only when it is certainly an
# orphan; every doubt means "keep". The process must be a shell running
# `-c <script>`, must not involve limactl/ssh/docker exec/kubectl exec (host
# pgrep can't see a guest or remote target), must be older than
# WAIT_LOOP_MIN_AGE_SECS, and no process outside the loops may match its
# pattern. Scope: every process of the invoking user, from any session or repo
# (ownership can't be read from a command line, so --live-agents is not
# consulted).
# ---------------------------------------------------------------------------
WAIT_LOOP_MIN_AGE_SECS=600
WAIT_LOOP_REMOTE_RE='limactl|(^|[^[:alnum:]_])ssh([^[:alnum:]_]|$)|docker exec|kubectl exec'
WAIT_LOOP_SHELL_RE='^([^ ]*/)?(bash|zsh|sh) (-[A-Za-z-]+ )*-[A-Za-z]*c '

# Output: "pid ppid etime command" per candidate line.
wait_loop_lines() {
  ps -u "$(id -u)" -o pid=,ppid=,etime=,command= | grep -E "(while|until) .*pgrep -f" || true
}

# [[dd-]hh:]mm:ss -> seconds; prints nothing when malformed.
etime_to_secs() {
  local re='^(([0-9]+)-)?(([0-9]+):)?([0-9]+):([0-9]+)$'
  [[ "$1" =~ $re ]] || return 0
  echo $(( ((10#${BASH_REMATCH[2]:-0} * 24 + 10#${BASH_REMATCH[4]:-0}) * 60 + 10#${BASH_REMATCH[5]}) * 60 + 10#${BASH_REMATCH[6]} ))
}

# True when the -c script of "$1" has a `while`/`until ... pgrep -f` loop that
# starts a shell statement outside any quotes. A wrapper that merely quotes loop
# text (e.g. `gh pr create --body "until ! pgrep -f ..."`) is not a loop.
wait_loop_is_statement() {
  local script q="" c i n=0 before rest
  local lead_re='(^|[;&|(]|'$'\n''|(^|[[:space:]])[{])[[:space:]]*$|(^|[^[:alnum:]_])(do|then|else|elif|!)[[:space:]]+$'
  [[ "$1" =~ $WAIT_LOOP_SHELL_RE ]] || return 1
  script="${1:${#BASH_REMATCH[0]}}"
  n=${#script}
  for (( i = 0; i < n; i++ )); do
    c="${script:i:1}"
    if [ "$q" = "'" ]; then
      [ "$c" = "'" ] && q=""
      continue
    fi
    if [ "$c" = "\\" ]; then
      i=$(( i + 1 ))
      continue
    fi
    if [ "$q" = "ANSI" ]; then
      [ "$c" = "'" ] && q=""
      continue
    fi
    if [ -n "$q" ]; then
      [ "$c" = "$q" ] && q=""
      continue
    fi
    if [ "$c" = '$' ] && [ "${script:i+1:1}" = "'" ]; then
      q="ANSI"
      i=$(( i + 1 ))
      continue
    fi
    case "$c" in
      "'" | '"') q="$c"; continue ;;
    esac
    rest="${script:i}"
    if [[ "$rest" =~ ^(while|until)[[:space:]] ]]; then
      before="${script:0:i}"
      if [[ "$before" =~ $lead_re ]] && [[ "$rest" == *"pgrep -f"* ]]; then
        return 0
      fi
    fi
  done
  return 1
}

# True for a well-formed, old-enough shell -c loop with no remote/VM
# involvement. Arg: "pid ppid etime command".
wait_loop_killable() {
  local pid ppid etime cmd secs parent
  read -r pid ppid etime cmd <<< "$1"
  [[ "$pid" =~ ^[0-9]+$ && "$ppid" =~ ^[0-9]+$ ]] || return 1
  secs=$(etime_to_secs "$etime")
  [ -n "$secs" ] && [ "$secs" -ge "$WAIT_LOOP_MIN_AGE_SECS" ] || return 1
  wait_loop_is_statement "$cmd" || return 1
  [[ "$cmd" =~ $WAIT_LOOP_REMOTE_RE ]] && return 1
  parent=$(ps -o command= -p "$ppid" 2>/dev/null || true)
  [[ "$parent" =~ $WAIT_LOOP_REMOTE_RE ]] && return 1
  return 0
}

wait_loop_pattern() {
  local re='(while|until) [^;]*pgrep -f (-- )?("([^"]*)"|'"'"'([^'"'"']*)'"'"')'
  if [[ "$1" =~ $re ]]; then
    printf '%s\n' "${BASH_REMATCH[4]}${BASH_REMATCH[5]}"
  fi
}

step_i_orphaned_wait_loops() {
  local lines line pid pattern p other
  local loop_pids=" "
  lines=$(wait_loop_lines)
  [ -z "$lines" ] && return 0

  while IFS= read -r line; do
    [ -z "$line" ] && continue
    wait_loop_killable "$line" || continue
    pid=$(awk '{print $1}' <<< "$line")
    loop_pids+="$pid "
  done <<< "$lines"

  while IFS= read -r line; do
    [ -z "$line" ] && continue
    wait_loop_killable "$line" || continue
    pid=$(awk '{print $1}' <<< "$line")
    pattern=$(wait_loop_pattern "$line")
    [ -z "$pattern" ] && continue
    other=""
    for p in $(pgrep -f -- "$pattern" || true); do
      case "$loop_pids" in *" $p "*) continue ;; esac
      [ "$p" = "$$" ] && continue
      other="$p"
      break
    done
    if [ -n "$other" ]; then
      continue
    fi
    echo "worktree-hygiene: STEP I: killing orphaned wait loop pid=$pid (nothing but wait loops matches pgrep -f '$pattern')"
    run_cmd kill "$pid"
  done <<< "$lines"
}

# ---------------------------------------------------------------------------
# STEP M -- orphaned `sleep N` processes pinning a non-live worker worktree.
# A finished worker's background wait (`sleep 3300`) is reparented to init and
# keeps its cwd inside ai/worktrees/agent-<id>, so STEP G/L report that
# worktree BUSY on every run. Kill only a process that is provably inert: ppid
# 1, command exactly `sleep <digits>`, cwd under this repo's ai/worktrees/
# agent-<id> whose id is not in --live-agents. Anything else (limactl usernet,
# a sleep with a parent, a sleep elsewhere) is kept. Runs before the BUSY checks.
# ---------------------------------------------------------------------------
# Args: pid ppid command live_agents repo_root. Exit 0 = reapable. The cwd
# lookup (lsof) comes after the cheap ppid/command guards so it runs only for
# candidate sleeps.
orphan_sleep_reapable() {
  local pid="$1" ppid="$2" cmd="$3" live_agents="$4" root="$5" cwd rest agent_id
  [ "$ppid" = "1" ] || return 1
  [[ "$cmd" =~ ^([^[:space:]]*/)?sleep\ [0-9]+$ ]] || return 1
  [ -n "$root" ] || return 1
  cwd=$(process_cwd "$pid")
  case "$cwd" in
    "$root"/ai/worktrees/agent-*) ;;
    *) return 1 ;;
  esac
  rest="${cwd#"$root"/ai/worktrees/agent-}"
  agent_id="${rest%%/*}"
  [ -n "$agent_id" ] || return 1
  agent_id_is_live "$agent_id" "$live_agents" && return 1
  return 0
}

step_m_orphaned_worktree_sleeps() {
  local root pid ppid cmd i rc=0
  root=$(cd "$REPO_ROOT" 2>/dev/null && pwd -P) || return 0
  while read -r pid ppid cmd; do
    orphan_sleep_reapable "$pid" "$ppid" "$cmd" "$LIVE_AGENTS" "$root" || continue
    echo "worktree-hygiene: STEP M: killing orphaned '$cmd' pid=$pid (ppid 1, cwd $(process_cwd "$pid") is a non-live worker worktree)"
    run_cmd kill "$pid" || true
    [ "${DRY_RUN:-0}" = "1" ] && continue
    for i in 1 2 3 4 5 6 7 8 9 10; do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.2
    done
    if kill -0 "$pid" 2>/dev/null; then
      echo "worktree-hygiene: STEP M: kill-FAILED: pid=$pid '$cmd' still alive" >&2
      rc=1
    fi
  done < <(ps -axww -o pid=,ppid=,command= 2>/dev/null || true)
  return $rc
}

# ---------------------------------------------------------------------------
# STEP N -- prune .claude/review-queue/log/*.jsonl (raw hook-input dumps nothing reads back;
# only decisions.tsv and its rotations are consumed).
# 30 days: the dumps are only for debugging a recent dispatch decision, and no script or agent reads them.
LOG_RETENTION_DAYS=30
step_n_prune_review_logs() {
  local dir="$REPO_ROOT/.claude/review-queue/log"
  [ -d "$dir" ] || return 0
  local n
  n=$(find "$dir" -maxdepth 1 -name '*.jsonl' -mtime +"$LOG_RETENTION_DAYS" | wc -l | tr -d ' ')
  [ "$n" -gt 0 ] || return 0
  echo "worktree-hygiene: STEP N: deleting $n review-queue log file(s) older than $LOG_RETENTION_DAYS days"
  run_cmd find "$dir" -maxdepth 1 -name '*.jsonl' -mtime +"$LOG_RETENTION_DAYS" -delete
}

# ---------------------------------------------------------------------------
# STEP J -- guarded bd Dolt GC.
# The embedded Dolt store bloats (1.3G for 9M of data) and every bd read slows
# with it; `bd gc --skip-decay --full --force` reclaims it in seconds. The store
# is single-writer and file-locked, so it runs only when no worker can be
# writing (--no-live-workers) and no bd process is running. The issue export is
# hashed before and after; a difference is an anomaly (exit 1) and both tmpfiles
# are kept. Runs after the steps that invoke bd (STEP E) and after the
# destructive steps, so a GC failure can't block them.
# ---------------------------------------------------------------------------
BD="${HYGIENE_BD:-bd}"

bd_store_kb() {
  du -sk "$REPO_ROOT/.beads/embeddeddolt" 2>/dev/null | awk '{print $1}'
}

step_j_bd_gc() {
  if [ -n "$(normalize_live_agents "${LIVE_AGENTS:-}")" ]; then
    echo "worktree-hygiene: STEP J: skipped -- live workers (--live-agents) may be writing to the bd store"
    return 0
  fi
  if ! command -v pgrep >/dev/null 2>&1; then
    echo "worktree-hygiene: STEP J: skipped -- pgrep not found, cannot tell whether a bd process is running"
    return 0
  fi
  local running prc=0
  running=$(pgrep -x bd 2>/dev/null) || prc=$?
  if [ "$prc" -gt 1 ]; then
    echo "worktree-hygiene: STEP J: skipped -- pgrep failed (rc $prc), cannot tell whether a bd process is running"
    return 0
  fi
  if [ -n "$running" ]; then
    echo "worktree-hygiene: STEP J: skipped -- a bd process is running (pid $(echo $running)); the embedded Dolt store is single-writer"
    return 0
  fi
  local state="${HYGIENE_GC_STATE:-$REPO_ROOT/temp/hygiene-bd-gc-post-kb}" last_kb cur_kb
  last_kb=$(cat "$state" 2>/dev/null || true)
  cur_kb=$(bd_store_kb)
  if [[ "$last_kb" =~ ^[0-9]+$ ]] && [[ "$cur_kb" =~ ^[0-9]+$ ]] && [ "$cur_kb" -lt $(( last_kb * 2 )) ]; then
    echo "worktree-hygiene: STEP J: skipped -- store ${cur_kb}K is below 2x the last post-GC size (${last_kb}K); a GC with little garbage grows the store"
    return 0
  fi
  if [ "${DRY_RUN:-0}" = "1" ]; then
    echo "[dry-run] would run: bd gc --skip-decay --full --force"
    return 0
  fi
  local before after before_kb after_kb tmp_before tmp_after
  tmp_before=$(mktemp "${TMPDIR:-/tmp}/hygiene-bd-export-before.XXXXXX")
  tmp_after=$(mktemp "${TMPDIR:-/tmp}/hygiene-bd-export-after.XXXXXX")
  if ! "$BD" -C "$REPO_ROOT" export -o "$tmp_before" >/dev/null 2>&1; then
    echo "worktree-hygiene: STEP J WARNING: pre-GC 'bd export' failed; GC not run (cannot verify it) -- investigate ($tmp_before)" >&2
    return 1
  fi
  before=$(shasum -a 256 < "$tmp_before" | awk '{print $1}')
  before_kb=$(bd_store_kb)
  if ! "$BD" -C "$REPO_ROOT" gc --skip-decay --full --force >/dev/null 2>&1; then
    echo "worktree-hygiene: STEP J WARNING: 'bd gc' failed -- investigate (store may be mid-GC)" >&2
    rm -f "$tmp_before" "$tmp_after"
    return 1
  fi
  after_kb=$(bd_store_kb)
  if ! "$BD" -C "$REPO_ROOT" export -o "$tmp_after" >/dev/null 2>&1; then
    echo "worktree-hygiene: STEP J ALERT: post-GC 'bd export' failed; GC result unverified -- investigate (pre-GC export: $tmp_before)" >&2
    return 1
  fi
  after=$(shasum -a 256 < "$tmp_after" | awk '{print $1}')
  if [ "$before" != "$after" ]; then
    echo "worktree-hygiene: STEP J ALERT: bd export changed across GC: before=$before ($tmp_before) after=$after ($tmp_after) -- investigate" >&2
    return 1
  fi
  rm -f "$tmp_before" "$tmp_after"
  if [[ "$after_kb" =~ ^[0-9]+$ ]]; then
    mkdir -p "$(dirname "$state")"
    echo "$after_kb" > "$state"
  fi
  echo "worktree-hygiene: STEP J: bd gc ok, export unchanged (sha256 $before); store ${before_kb:-?}K -> ${after_kb:-?}K"
}

# ---------------------------------------------------------------------------
# STEP L -- merged fix-round worktrees on their own worker/agent-<id> branch.
#
# A fix-round worker gets its own worker/agent-<id> branch but pushes via
# HEAD:<pr-branch>, so that branch never has a PR; STEP C skips it while it is
# checked out. Runs before STEP C so C deletes the branch in the same run.
# Reaped once the worker is gone: agent-id not live, tree clean (tracked and
# untracked), no open PR for the branch or its HEAD, not mid-rebase/merge, and
# the branch a strict ancestor of origin/main. Ancestor-only (squash-merged
# commits are not detected): such a branch stays for STEP G or the mayor. A
# branch AT origin/main is kept -- it is indistinguishable from a worker that
# has just been spawned.
# ---------------------------------------------------------------------------

step_l_merged_fix_round_worktrees() {
  local path agent_id branch tip main_tip rc=0
  run_cmd git -C "$REPO_ROOT" fetch origin main || true
  load_open_prs || return 1
  refresh_busy_snapshot
  main_tip=$(git -C "$REPO_ROOT" rev-parse --verify -q origin/main) || return 0
  while IFS= read -r path; do
    [ -n "$path" ] || continue
    agent_id=$(agent_id_from_worktree_path "$path" || true)
    [ -n "$agent_id" ] || continue
    agent_id_is_live "$agent_id" "$LIVE_AGENTS" && continue
    branch=$(git -C "$path" rev-parse --abbrev-ref HEAD 2>/dev/null || true)
    case "$branch" in
      worker/agent-*) ;;
      *) continue ;;
    esac
    is_live_agent_branch "$branch" "$LIVE_AGENTS" && continue
    has_open_pr "$branch" "$OPEN_PR_BRANCHES" && continue
    worktree_op_in_progress "$path" && continue
    [ -z "$(git -C "$path" status --porcelain 2>/dev/null)" ] || continue
    skip_if_busy "$path" "STEP L" && continue
    tip=$(git -C "$path" rev-parse HEAD 2>/dev/null) || continue
    [ "$tip" != "$main_tip" ] || continue
    has_open_pr "$tip" "$OPEN_PR_OIDS" && continue
    git -C "$REPO_ROOT" merge-base --is-ancestor "$tip" "$main_tip" 2>/dev/null || continue
    salvage_ignored_temp "$path" "$agent_id" || { rc=1; continue; }
    skip_if_busy_now "$path" "STEP L" "removal" && continue
    echo "worktree-hygiene: STEP L: removing merged fix-round worktree $path (branch $branch is an ancestor of origin/main)"
    if ! run_cmd git -C "$REPO_ROOT" worktree remove "$path"; then
      echo "worktree-hygiene: STEP L could not remove $path (locked?); keeping it" >&2
      rc=1
    fi
  done < <(git -C "$REPO_ROOT" worktree list --porcelain | awk '/^worktree / {print $2}')
  return "$rc"
}

# ---------------------------------------------------------------------------
# Free-space check on the volume holding the worktrees.
# ---------------------------------------------------------------------------
LOW_DISK_RC=8
MIN_FREE_GIB="${MIN_FREE_GIB:-50}"

step_free_space() {
  local avail_kib
  avail_kib=$(df -Pk "$REPO_ROOT" 2>/dev/null | awk 'NR==2 {print $4}')
  if ! [[ "$avail_kib" =~ ^[0-9]+$ ]]; then
    echo "worktree-hygiene: free-space WARNING: could not read free space of $REPO_ROOT" >&2
    return 0
  fi
  if [ $(( avail_kib / 1048576 )) -lt "$MIN_FREE_GIB" ]; then
    echo "worktree-hygiene: LOW DISK ALERT: $(( avail_kib / 1048576 )) GiB free on the volume of $REPO_ROOT, below the ${MIN_FREE_GIB} GiB threshold" >&2
    return "$LOW_DISK_RC"
  fi
  return 0
}

main() {
  local live_agents_provided=0 no_live_workers=0
  BUSY_MINUTES=30
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --min-free-gib)
        MIN_FREE_GIB="${2:-}"
        shift 2
        ;;
      --busy-minutes)
        BUSY_MINUTES="${2:-}"
        shift 2
        ;;
      --live-agents)
        LIVE_AGENTS="${2:-}"
        live_agents_provided=1
        shift 2
        ;;
      --no-live-workers)
        no_live_workers=1
        shift
        ;;
      *)
        shift
        ;;
    esac
  done

  if ! [[ "$BUSY_MINUTES" =~ ^[0-9]+$ ]]; then
    echo "worktree-hygiene: refusing to run -- --busy-minutes needs a non-negative integer, got '$BUSY_MINUTES'." >&2
    exit 2
  fi

  # Mutually exclusive: each flag is a different affirmative claim about
  # the live-agent set (a specific non-empty set vs. affirmatively empty),
  # and passing both leaves no way to tell which one the caller meant.
  if [ "$live_agents_provided" -eq 1 ] && [ "$no_live_workers" -eq 1 ]; then
    echo "worktree-hygiene: refusing to run -- --live-agents and --no-live-workers are mutually exclusive. Pass --live-agents <ids> when ListAgents shows running workers, or --no-live-workers when it shows zero -- never both." >&2
    exit 2
  fi

  if [ "$no_live_workers" -eq 1 ]; then
    # Affirmative idle-state declaration: run STEP A/C/D/F/G with an empty
    # live-protection set. This does NOT lower the staleness bar: STEP C's
    # merge-state and open-PR guards apply regardless of LIVE_AGENTS'
    # contents (see the file header), so a branch with an open, unmerged
    # PR is still preserved by STEP C even with zero live workers. STEPs D, F
    # and G apply the same open-PR guard.
    LIVE_AGENTS=""
  # Fail-safe, not a default: STEP A/C/D/F/G are destructive (process kill,
  # branch delete), and dir-existence/merge-state alone already proved
  # insufficient to distinguish a live worker from a stale one (the bug
  # this script exists to close). Refusing outright on a missing flag --
  # rather than guessing "assume none are live" or "assume all are live"
  # -- permanently forecloses the reap-a-live-worker bug class via
  # mis-invocation, at the cost of a no-op tick until the caller is fixed.
  # Checking normalize_live_agents' output (not just the raw flag/argv
  # presence) also closes an empty/whitespace-only value -- `--live-agents
  # ""` or `--live-agents "   "` -- which would otherwise sail past a
  # presence-only check and run the destructive steps with an effectively
  # empty live set. That case is indistinguishable from "forgot the flag"
  # and must still refuse -- --no-live-workers above is the only way to
  # affirmatively declare zero live workers.
  elif [ "$live_agents_provided" -ne 1 ] || [ -z "$(normalize_live_agents "$LIVE_AGENTS")" ]; then
    echo "worktree-hygiene: refusing to run -- --live-agents <comma-separated-agent-ids> (non-empty after trimming whitespace) or --no-live-workers is required. Without one there is no way to tell a live worker's branch/worktree apart from a stale one, and STEP A/C/D/F/G are destructive." >&2
    exit 2
  fi

  local rc=0
  step_a_orphaned_processes || rc=1
  step_b_prune_worktrees
  step_m_orphaned_worktree_sleeps || rc=1
  step_l_merged_fix_round_worktrees || rc=1
  step_g_fix_round_worktrees || rc=1
  step_c_stale_worker_branches
  step_d_gone_upstream_branches || rc=1
  step_e_stale_findings
  step_f_orphaned_origin_branches
  step_k_detached_verifier_worktrees || rc=1
  step_i_orphaned_wait_loops
  step_n_prune_review_logs
  step_j_bd_gc || rc=1
  local audit_rc=0
  step_h_main_audit || audit_rc=$?
  local disk_rc=0
  step_free_space || disk_rc=$?
  exit $(( rc | audit_rc | disk_rc ))
}

if [[ "${BASH_SOURCE[0]:-$0}" == "${0}" ]]; then
  if [ "${1:-}" = "__call" ]; then
    shift
    "$@"
  else
    main "$@"
  fi
fi
