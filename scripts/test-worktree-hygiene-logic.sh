#!/usr/bin/env bash
# Unit test for scripts/worktree-hygiene.sh's pure functions.
#
# Exercises the REAL script as a subprocess via its `__call <fn> [args...]`
# entry point (same "real script, not a reimplementation" technique the
# sibling scripts/test-*-logic.sh suites use) -- a reimplementation of the
# process-line parsing, branch-guard logic, or patch-id check would keep
# passing even if the real logic regressed.
#
# Covers the four areas the extraction from mayor-bootstrap.md is load-bearing
# for:
#   1. STEP A orphan detection (find_orphans / proc_type_from_psline /
#      extract_worktree_path_from_psline) against
#      synthetic `ps aux` output -- a regression here either leaves a real
#      orphan process squatting on a VM slot's ports (never detected) or
#      kills a live worker's process (false positive on a live worktree).
#   2. STEP C's in-flight guard (checked_out_branches / is_checked_out) --
#      the mechanism that keeps a worker mid-dispatch from having its
#      branch force-deleted out from under it.
#   3. STEP C's patch-id merge check (is_unmerged_by_patch_id) -- the only
#      thing that distinguishes "safe to delete" from "would silently
#      destroy unmerged work," including the squash-merge case
#      `git branch --merged` would misjudge.
#   4. STEP D's gone-upstream match (gone_upstream_branches) -- must only
#      match branches whose upstream is actually `[gone]`, not ones with no
#      upstream configured at all (e.g. `investigation/*`).
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib/drain-grep.sh"

REPO="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$REPO/scripts/worktree-hygiene.sh"

PASS=0
FAIL=0

assert() {
  local label="$1" ok="$2"
  if [ "$ok" = "1" ]; then
    echo "PASS: $label"
    PASS=$(( PASS + 1 ))
  else
    echo "FAIL: $label"
    FAIL=$(( FAIL + 1 ))
  fi
}

call() {  # runs the real script's __call entry point, capturing stdout
  bash "$SCRIPT" __call "$@"
}

new_sandbox() {
  local dir="$1"
  git init -q -b main "$dir"
  git -C "$dir" config user.email test@example.com
  git -C "$dir" config user.name "Test"
}

# Sandbox worktrees are created seconds before each run; the mtime-busy guard
# is off except in the tests that exercise it.
export BUSY_MINUTES=0
# Real free space on the test host must not decide whether a salvage runs.
export MIN_FREE_GIB=0

SANDBOX_ROOT=$(mktemp -d)
trap 'rm -rf "$SANDBOX_ROOT"' EXIT
# Default `gh`: no open PRs. Every destructive step queries open PRs, so a
# test must never reach the real gh; tests needing PRs prepend their own stub.
STUB_GH_DEFAULT="$SANDBOX_ROOT/stub-gh-default"
mkdir -p "$STUB_GH_DEFAULT"
printf '#!/usr/bin/env bash\nexit 0\n' > "$STUB_GH_DEFAULT/gh"
chmod +x "$STUB_GH_DEFAULT/gh"
export PATH="$STUB_GH_DEFAULT:$PATH"
# The busy check's full `lsof -n -Fn` listing takes seconds on a loaded host;
# tests that do not exercise it get a canned listing (section 12b sets
# REAL_LSOF=1). Per-pid lsof calls (STEP A) always reach the real binary.
STUB_LSOF="$SANDBOX_ROOT/stub-lsof"
mkdir -p "$STUB_LSOF"
REAL_LSOF_BIN=$(command -v lsof)
printf '#!/usr/bin/env bash\nif [ "$*" = "-n -Fn" ] && [ -z "${REAL_LSOF:-}" ]; then echo n/dev/null; else exec %s "$@"; fi\n' "$REAL_LSOF_BIN" > "$STUB_LSOF/lsof"
chmod +x "$STUB_LSOF/lsof"
export PATH="$STUB_LSOF:$PATH"

# ---------------------------------------------------------------------------
# 1. STEP A -- orphaned host process detection.
# ---------------------------------------------------------------------------

# Fixture argument styles match the real launchers in scripts/u7s-start.sh:
# apiserver/scheduler take `--kubeconfig <path>` space-separated; the
# konnectivity-server case below deliberately uses an `=`-joined flag
# (`--server-cert=<path>`, that binary's real style) to prove extraction
# doesn't leak the `--server-cert=` prefix into the matched worktree path.
# The sample-run-metrics.sh line matches its real launch shape (run-all.sh's
# `bash sample-run-metrics.sh start --workdir <path>/temp/u7s ...`, backgrounded
# via `sampler_loop &` so the surviving process keeps this exact argv) -- an
# orphan of this type is invisible resource use (RSS/vm-free polling against a
# VM slot that then looks free to the next dispatch), not a port bind, so it
# must be caught by the same pattern the other three types are.
PS_OUTPUT='alice  1111   0.0  0.1  123456  1234 s001  S+   10:00AM   0:00.05 target/release/u7s-apiserver --kubeconfig /Users/alice/worktrees/dead-worktree/temp/u7s/kubeconfig --port 6443
alice  1112   0.0  0.1  123456  1234 s001  S+   10:00AM   0:00.05 target/release/u7s-scheduler --kubeconfig /Users/alice/worktrees/live-worktree/temp/u7s/kubeconfig
alice  1113   0.0  0.1  123456  1234 s001  S+   10:00AM   0:00.05 konnectivity-server --logtostderr=true --server-cert=/Users/alice/worktrees/dead-worktree-2/temp/u7s/konnectivity-server.crt
alice  1114   0.0  0.1  123456  1234 s001  S+   10:00AM   0:00.05 bash scripts/conformance/sample-run-metrics.sh start --workdir /Users/alice/worktrees/dead-worktree-3/temp/u7s --port 6443 --vm lima-node-2'
LIVE_WORKTREES='/Users/alice/worktrees/live-worktree
/Users/alice/orchestrator-checkout'

ORPHANS=$(call find_orphans "$PS_OUTPUT" "$LIVE_WORKTREES")

assert "an apiserver process whose worktree is gone is flagged as an orphan" \
  "$(printf '%s\n' "$ORPHANS" | drain_grep -qF '1111|apiserver|/Users/alice/worktrees/dead-worktree' && echo 1 || echo 0)"
assert "a konnectivity-server process whose worktree is gone is flagged as an orphan (its --flag=path style must not leak the '--server-cert=' prefix into the matched path)" \
  "$(printf '%s\n' "$ORPHANS" | drain_grep -qF '1113|konnectivity-server|/Users/alice/worktrees/dead-worktree-2' && echo 1 || echo 0)"
assert "a sample-run-metrics.sh process whose worktree is gone is flagged as an orphan (regression: this type was dropped from STEP A's grep, letting it squat undetected)" \
  "$(printf '%s\n' "$ORPHANS" | drain_grep -qF '1114|sample-run-metrics|/Users/alice/worktrees/dead-worktree-3' && echo 1 || echo 0)"
assert "a scheduler process whose worktree is still live is NOT flagged (must not kill a live worker's process)" \
  "$(! printf '%s\n' "$ORPHANS" | drain_grep -q '^1112|' && echo 1 || echo 0)"
assert "exactly three orphans are found, not more (no false positives from the live-worktree line)" \
  "$([ "$(printf '%s\n' "$ORPHANS" | grep -c '|')" = "3" ] && echo 1 || echo 0)"

assert "an empty ps scan (no matching processes at all) yields no orphans" \
  "$([ -z "$(call find_orphans '' "$LIVE_WORKTREES")" ] && echo 1 || echo 0)"

assert "proc_type_from_psline classifies a sample-run-metrics.sh line as its own type (must not be silently ignored as an unmatched process)" \
  "$([ "$(call proc_type_from_psline 'bash scripts/conformance/sample-run-metrics.sh start --workdir /x/temp/u7s')" = 'sample-run-metrics' ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 1b. STEP A -- --live-agents protection. A worker whose worktree DIRECTORY
#     is already gone (the routine orphan case above) but whose agent-id
#     the mayor's ListAgents call still reports as running must never have
#     its host process killed -- path-existence alone is exactly the signal
#     that misclassified a genuinely live worker before this fix.
# ---------------------------------------------------------------------------

assert "agent_id_from_worktree_path extracts the trailing agent-<id> path component" \
  "$([ "$(call agent_id_from_worktree_path '/repo/ai/worktrees/agent-liveid123')" = "liveid123" ] && echo 1 || echo 0)"
assert "agent_id_from_worktree_path returns empty for a path with no ai/worktrees/agent-<id> suffix (e.g. the mayor's own checkout) -- never a candidate for the live-agents guard" \
  "$([ -z "$(call agent_id_from_worktree_path '/repo')" ] && echo 1 || echo 0)"

PS_OUTPUT_LIVE_AGENT='alice  2222   0.0  0.1  123456  1234 s001  S+   10:00AM   0:00.05 target/release/u7s-apiserver --kubeconfig /repo/ai/worktrees/agent-liveid123/temp/u7s/kubeconfig --port 6444'
RAW_ORPHAN_LIVE_AGENT=$(call find_orphans "$PS_OUTPUT_LIVE_AGENT" '')
assert "sanity: without the live-agents filter, this process is classified an orphan by path alone (its worktree isn't in the live-worktree-path list)" \
  "$(printf '%s\n' "$RAW_ORPHAN_LIVE_AGENT" | drain_grep -qF '2222|apiserver|/repo/ai/worktrees/agent-liveid123' && echo 1 || echo 0)"

FILTERED_PROTECTED=$(call filter_orphans_by_live_agents "$RAW_ORPHAN_LIVE_AGENT" "liveid123")
assert "an orphan process whose embedded worktree belongs to an agent-id IN --live-agents is filtered out -- its host process must never be killed just because path-existence alone looks orphaned (the original bug: a ListAgents-confirmed-live worker's worktree/branch was reaped anyway)" \
  "$([ -z "$FILTERED_PROTECTED" ] && echo 1 || echo 0)"

FILTERED_STALE=$(call filter_orphans_by_live_agents "$RAW_ORPHAN_LIVE_AGENT" "some-other-agent")
assert "the SAME orphan record, with a --live-agents set that does NOT include its agent-id, survives filtering and remains a genuine kill target" \
  "$(printf '%s\n' "$FILTERED_STALE" | drain_grep -qF '2222|apiserver|/repo/ai/worktrees/agent-liveid123' && echo 1 || echo 0)"

GONE_WT="$SANDBOX_ROOT/ai/worktrees/agent-gonewt"
ALIVE_WT="$SANDBOX_ROOT/ai/worktrees/agent-alivewt"
mkdir -p "$ALIVE_WT"
PS_GONE_BIN="alice  7001   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 $GONE_WT/target/debug/u7s-apiserver --db /tmp/u7s-kcm-x-1/state.db --listen 127.0.0.1:41000"
PS_ALIVE_BIN="alice  7002   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 $ALIVE_WT/target/debug/u7s-apiserver --db /tmp/u7s-kcm-x-2/state.db --listen 127.0.0.1:41001"
assert "an apiserver whose binary lives under a deleted worktree is an orphan even with no /temp/u7s workdir -- the kcm test fixture leaked such processes for days" \
  "$([ "$(call find_gone_worktree_apiservers "$PS_GONE_BIN")" = "7001|apiserver|$GONE_WT" ] && echo 1 || echo 0)"
assert "an apiserver whose binary lives under an EXISTING worktree is never flagged by the gone-worktree check -- it may belong to a running worker" \
  "$([ -z "$(call find_gone_worktree_apiservers "$PS_ALIVE_BIN")" ] && echo 1 || echo 0)"
assert "a gone-worktree apiserver still goes through the live-agents filter in stale_records -- a --live-agents id protects it" \
  "$([ -z "$(LIVE_AGENTS=gonewt call stale_records "$PS_GONE_BIN" "")" ] && [ -n "$(LIVE_AGENTS=other call stale_records "$PS_GONE_BIN" "")" ] && echo 1 || echo 0)"

NESTED_REC='9001|apiserver|/repo/ai/worktrees/agent-liveid123/ai/worktrees/agent-decoy0000'
assert "a process whose workdir is nested under a LIVE worker's worktree is protected -- a worker's own decoy stack was orphan-killed mid-session when only the innermost agent-<id> segment was checked" \
  "$([ -z "$(call filter_orphans_by_live_agents "$NESTED_REC" liveid123)" ] && echo 1 || echo 0)"
assert "the SAME nested record survives when NO enclosing worktree belongs to a live worker -- a decoy under a dead worktree is a genuine orphan" \
  "$([ "$(call filter_orphans_by_live_agents "$NESTED_REC" other-agent)" = "$NESTED_REC" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 1c. STEP A -- apiserver-less konnectivity-server in a LIVE worktree (e.g.
#     the mayor checkout): the leftover that squats a worker slot's
#     konnectivity ports while find_orphans can't see it.
# ---------------------------------------------------------------------------

KONN_LINE='alice  3001   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 konnectivity-server --server-cert=/repo/temp/u7s/konnectivity-server.crt --server-port=8235'
API_LINE='alice  3002   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 target/release/u7s-apiserver --kubeconfig /repo/temp/u7s/kubeconfig --port 6444'
LIVE_WITH_MAYOR='/repo
/repo/ai/worktrees/agent-liveid123'

SQUATTER=$(call find_apiserverless_konnectivity "$KONN_LINE" "$LIVE_WITH_MAYOR")
assert "a konnectivity-server in a live (mayor) checkout with no apiserver of that workdir is flagged -- it is the slot squatter no other reaper sees" \
  "$([ "$SQUATTER" = '3001|konnectivity-server|/repo' ] && echo 1 || echo 0)"

assert "the same konnectivity-server is NOT flagged while its workdir's apiserver is running -- an operator's healthy stack must never be reaped" \
  "$([ -z "$(call find_apiserverless_konnectivity "$KONN_LINE
$API_LINE" "$LIVE_WITH_MAYOR")" ] && echo 1 || echo 0)"

OTHER_API_LINE='alice  3003   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 target/release/u7s-apiserver --kubeconfig /repo/ai/worktrees/agent-liveid123/temp/u7s/kubeconfig --port 6445'
assert "another workdir's apiserver does not vouch for this workdir's konnectivity-server (staleness is per workdir, not global)" \
  "$([ "$(call find_apiserverless_konnectivity "$KONN_LINE
$OTHER_API_LINE" "$LIVE_WITH_MAYOR")" = '3001|konnectivity-server|/repo' ] && echo 1 || echo 0)"

assert "a konnectivity-server whose worktree is gone is left to find_orphans, not double-reported here" \
  "$([ -z "$(call find_apiserverless_konnectivity "$KONN_LINE" '/elsewhere')" ] && echo 1 || echo 0)"

LIVE_AGENT_KONN='alice  3004   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 konnectivity-server --server-cert=/repo/ai/worktrees/agent-liveid123/temp/u7s/konnectivity-server.crt --server-port=8335'
LIVE_AGENT_REC=$(call find_apiserverless_konnectivity "$LIVE_AGENT_KONN" "$LIVE_WITH_MAYOR")
assert "sanity: a live worker's apiserver-less konnectivity-server is a candidate before the live-agents filter" \
  "$([ "$LIVE_AGENT_REC" = '3004|konnectivity-server|/repo/ai/worktrees/agent-liveid123' ] && echo 1 || echo 0)"
assert "...and the live-agents filter drops it, so a live worker mid-restart is never reaped" \
  "$([ -z "$(call filter_orphans_by_live_agents "$LIVE_AGENT_REC" liveid123)" ] && echo 1 || echo 0)"

KONN_SLOT0='alice  3005   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 konnectivity-server --server-cert=/repo/temp/u7s/konnectivity-server.crt --server-port=8135'
KONN_NOPORT='alice  3006   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 konnectivity-server --server-cert=/repo/temp/u7s/konnectivity-server.crt'
KONN_SLOT2='alice  3007   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 konnectivity-server --server-cert=/repo/temp/u7s/konnectivity-server.crt --server-port=8335'
assert "an apiserver-less mayor checkout konnectivity-server on slot 0 (8135) is NOT flagged -- that is the operator's own stack" \
  "$([ -z "$(call find_apiserverless_konnectivity "$KONN_SLOT0" "$LIVE_WITH_MAYOR")" ] && echo 1 || echo 0)"
assert "a mayor checkout konnectivity-server with no --server-port is NOT flagged -- no proof it squats a worker slot" \
  "$([ -z "$(call find_apiserverless_konnectivity "$KONN_NOPORT" "$LIVE_WITH_MAYOR")" ] && echo 1 || echo 0)"
assert "a mayor checkout konnectivity-server on worker slot 2 (8335) IS flagged" \
  "$([ "$(call find_apiserverless_konnectivity "$KONN_SLOT2" "$LIVE_WITH_MAYOR")" = '3007|konnectivity-server|/repo' ] && echo 1 || echo 0)"

TAIL_LINE='alice  3008   0.0  0.0  123456  1234 s001  S    10:00AM   0:00.01 tail -f /repo/temp/u7s/konnectivity-server.log'
REAL_KONN='alice  3009   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 /Users/alice/.cache/u7s/konnectivity/v0.35.0/proxy-server-darwin-arm64 --server-cert=/repo/ai/worktrees/agent-x/temp/u7s/konnectivity-server.crt --server-port=8335'
assert "a 'tail -f .../konnectivity-server.log' line is not typed as a konnectivity-server -- it must never be a kill candidate" \
  "$([ -z "$(call proc_type_from_psline "$TAIL_LINE")" ] && echo 1 || echo 0)"
assert "the real cached binary (proxy-server-<os>-<arch>) IS typed as a konnectivity-server, whose name appears only in its flags" \
  "$([ "$(call proc_type_from_psline "$REAL_KONN")" = 'konnectivity-server' ] && echo 1 || echo 0)"

# 1d. STEP A -- mayor checkout apiserver/scheduler squatting a worker-slot port.
SQ_DIR="$SANDBOX_ROOT/sq"
mkdir -p "$SQ_DIR/temp/u7s"
printf 'clusters:\n- cluster:\n    server: https://127.0.0.1:6445\n' > "$SQ_DIR/temp/u7s/kubeconfig-scheduler"
printf 'clusters:\n- cluster:\n    server: https://127.0.0.1:6443\n' > "$SQ_DIR/temp/u7s/kubeconfig-slot0"
SQ_LIVE="$SQ_DIR"
mk_api() {  # pid listen-port wpath
  echo "alice  $1   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 /repo/target/release/u7s-apiserver --db $3/temp/u7s/state.db --listen 127.0.0.1:$2 --kubeconfig $3/temp/u7s/kubeconfig"
}
mk_sched() {  # pid kubeconfig-file wpath
  echo "alice  $1   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 /repo/target/release/u7s-scheduler --kubeconfig $3/temp/u7s/$2"
}
squat() { call find_mayor_worker_slot_squatters "$1" "$SQ_LIVE"; }

assert "a mayor checkout apiserver on slot 0 (6443) is NOT flagged -- that is the operator's own stack" \
  "$([ -z "$(squat "$(mk_api 4001 6443 "$SQ_DIR")")" ] && echo 1 || echo 0)"
assert "a mayor checkout apiserver on worker slot 2 (6445) with no live worker on it IS flagged -- the mayor never owns a worker slot" \
  "$([ "$(squat "$(mk_api 4002 6445 "$SQ_DIR")")" = "4002|slot-squatter-apiserver|$SQ_DIR" ] && echo 1 || echo 0)"
AGENT_API="$(mk_api 4003 6445 "/repo/ai/worktrees/agent-liveid9")"
assert "a mayor checkout apiserver on 6445 is NOT flagged while a live worker's apiserver is on 6445 -- slot ownership unclear, never kill" \
  "$([ -z "$(squat "$(mk_api 4002 6445 "$SQ_DIR")
$AGENT_API")" ] && echo 1 || echo 0)"
assert "a live worker's apiserver on a worker slot is never flagged by the mayor squatter rule" \
  "$([ -z "$(call find_mayor_worker_slot_squatters "$AGENT_API" "/repo/ai/worktrees/agent-liveid9")" ] && echo 1 || echo 0)"
assert "a mayor checkout scheduler whose kubeconfig points at worker slot 6445 IS flagged" \
  "$([ "$(squat "$(mk_sched 4004 kubeconfig-scheduler "$SQ_DIR")")" = "4004|slot-squatter-scheduler|$SQ_DIR" ] && echo 1 || echo 0)"
assert "a mayor checkout scheduler whose kubeconfig points at slot 0 (6443) is NOT flagged" \
  "$([ -z "$(squat "$(mk_sched 4005 kubeconfig-slot0 "$SQ_DIR")")" ] && echo 1 || echo 0)"
assert "a mayor checkout scheduler with an unreadable kubeconfig is NOT flagged -- port unprovable" \
  "$([ -z "$(squat "$(mk_sched 4006 kubeconfig-missing "$SQ_DIR")")" ] && echo 1 || echo 0)"
CARGO_LINE="alice  4007   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 cargo build --release -p u7s-apiserver -p u7s-scheduler --listen 127.0.0.1:6445 --manifest-path $SQ_DIR/temp/u7s/kubeconfig"
assert "a non-u7s process merely mentioning u7s-apiserver (cargo build) is not typed, so never a kill candidate" \
  "$([ -z "$(call proc_type_from_psline "$CARGO_LINE")" ] && [ -z "$(squat "$CARGO_LINE")" ] && echo 1 || echo 0)"
assert "the live-agents filter passes a mayor checkout record through (no agent-id in its path must not abort the set -e script, or the squatter is silently never reaped)" \
  "$([ "$(call filter_orphans_by_live_agents "4002|slot-squatter-apiserver|$SQ_DIR" liveid9)" = "4002|slot-squatter-apiserver|$SQ_DIR" ] && echo 1 || echo 0)"
assert "u7s-apiserver is typed by argv[0] basename, even from a full path" \
  "$([ "$(call proc_type_from_psline "$(mk_api 4008 6445 "$SQ_DIR")")" = apiserver ] && echo 1 || echo 0)"

# 1e. STEP A end to end (DRY_RUN=1, stubbed scan_ps): the real entry point must
# signal exactly the squatter's pid -- a `pkill -f` path pattern would also
# kill the operator's slot-0 stack, which shares the mayor checkout path.
SA_DIR="$SANDBOX_ROOT/stepa"
mkdir -p "$SA_DIR/temp/u7s"
new_sandbox "$SA_DIR"
SA_REAL=$(cd -P "$SA_DIR" && pwd)
mk_konn() {  # pid server-port wpath
  echo "alice  $1   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 konnectivity-server --server-cert=$3/temp/u7s/konnectivity-server.crt --server-port=$2"
}
step_a_dry() {  # ps lines -> every "would run:" line of a dry-run STEP A
  local out
  out=$(
    export DRY_RUN=1 HYGIENE_RESCAN_GRACE_S=0 WORKTREE_HYGIENE_REPO_ROOT="$SA_REAL"
    # shellcheck disable=SC1090
    source "$SCRIPT"
    LIVE_AGENTS="liveid9"
    PS_FIXTURE="$1"
    scan_ps() { printf '%s\n' "$PS_FIXTURE"; }
    step_a_orphaned_processes 2>&1
  )
  printf '%s\n' "$out" | grep 'would run:' || true
}
SA_API_6445=$(mk_api 5001 6445 "$SA_REAL")
SA_API_6443=$(mk_api 5002 6443 "$SA_REAL")
SA_KONN_SLOT0=$(mk_konn 5003 8135 "$SA_REAL")
SA_KONN_8335=$(mk_konn 5004 8335 "$SA_REAL")
SA_WORKER_API=$(mk_api 5005 6446 "/repo/ai/worktrees/agent-liveid9")

assert "STEP A (a): a mayor checkout apiserver on 6445 is killed by pid alone -- the only signal that spares the slot-0 stack at the same path" \
  "$([ "$(step_a_dry "$SA_API_6445")" = "[dry-run] would run: kill 5001" ] && echo 1 || echo 0)"
assert "STEP A (b): the operator's slot-0 stack (apiserver 6443 + konnectivity 8135) is never signalled, and no pkill -f pattern is issued" \
  "$([ -z "$(step_a_dry "$SA_API_6443
$SA_KONN_SLOT0")" ] && echo 1 || echo 0)"
assert "STEP A (b'): a 6445 squatter next to the slot-0 stack is killed by pid only -- no pkill -f that would match slot 0" \
  "$([ "$(step_a_dry "$SA_API_6443
$SA_KONN_SLOT0
$SA_API_6445")" = "[dry-run] would run: kill 5001" ] && echo 1 || echo 0)"
assert "STEP A (c): an apiserver-less mayor checkout konnectivity on 8335 is reaped by pid (exactly one kill)" \
  "$([ "$(step_a_dry "$SA_KONN_8335")" = "[dry-run] would run: kill 5004" ] && echo 1 || echo 0)"
assert "STEP A (b''): a stale 8335 konnectivity beside the operator's slot-0 konnectivity (same path) is killed by pid only -- a path pkill would take down slot 0" \
  "$([ "$(step_a_dry "$SA_KONN_SLOT0
$SA_KONN_8335")" = "[dry-run] would run: kill 5004" ] && echo 1 || echo 0)"
assert "STEP A (d): a live worker's 6446 apiserver is untouched even beside a real squatter, which alone is killed" \
  "$([ "$(step_a_dry "$SA_WORKER_API
$SA_API_6445")" = "[dry-run] would run: kill 5001" ] && echo 1 || echo 0)"
assert "STEP A (d'): a live worker's 6446 apiserver alone produces no kill" \
  "$([ -z "$(step_a_dry "$SA_WORKER_API")" ] && echo 1 || echo 0)"

# A dead worktree whose path is a suffix of the live one (/stepa vs
# <tmp>/stepa) must yield a pkill -f pattern that cannot match the live
# process's argv -- otherwise reaping the dead one kills a live stack.
SA_DEAD_SUFFIX="/$(basename "$SA_REAL")"
SA_API_DEAD=$(mk_api 5006 6447 "$SA_DEAD_SUFFIX")
SA_API_LIVE=$(mk_api 5007 6443 "$SA_REAL")
SA_KILLS=$(step_a_dry "$SA_API_LIVE
$SA_API_DEAD")
assert "STEP A suffix collision: only the dead worktree's pid is killed, never the live stack whose path ends with the dead path" \
  "$([ "$SA_KILLS" = "[dry-run] would run: kill 5006" ] && echo 1 || echo 0)"

# 1f. Relative workdirs (run-all.sh passes `--workdir ./temp/u7s`), resolved
# against the process cwd via stubbed ps/lsof. A relative path matches no
# worktree, so unresolved it reads as orphaned and a LIVE worker's process dies.
RW_BIN="$SANDBOX_ROOT/rw-bin"
mkdir -p "$RW_BIN"
cat > "$RW_BIN/ps" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$STUB_PS"
STUB
cat > "$RW_BIN/lsof" <<'STUB'
#!/usr/bin/env bash
pid="${@: -2:1}"
var="STUB_CWD_${pid}"
[ -n "${!var:-}" ] || exit 1
printf 'p%s\nfcwd\nn%s\n' "$pid" "${!var}"
STUB
chmod +x "$RW_BIN/ps" "$RW_BIN/lsof"
git -C "$SA_REAL" commit -q --allow-empty -m init
git -C "$SA_REAL" worktree add -q -b rw-wt "$SANDBOX_ROOT/rw-live"
mkdir -p "$SANDBOX_ROOT/rw-live/temp/u7s" "$SANDBOX_ROOT/rw-live/scripts"
RW_LIVE=$(cd -P "$SANDBOX_ROOT/rw-live" && pwd)
RW_DEAD="$SANDBOX_ROOT/rw-dead-gone"
mk_sampler() {  # pid workdir-arg
  echo "alice  $1   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 bash scripts/conformance/sample-run-metrics.sh start --workdir $2 --port 6443"
}
step_a_stub() {  # ps lines [NAME=VALUE lsof stub env...] -> STEP A dry-run output
  local ps_lines="$1"
  shift
  (
    export DRY_RUN=1 HYGIENE_RESCAN_GRACE_S=0 WORKTREE_HYGIENE_REPO_ROOT="$SA_REAL" STUB_PS="$ps_lines"
    export PATH="$RW_BIN:$PATH"
    for kv in "$@"; do export "$kv"; done
    # shellcheck disable=SC1090
    source "$SCRIPT"
    LIVE_AGENTS="liveid9"
    step_a_orphaned_processes 2>&1
  )
}
RW_S=$(mk_sampler 6001 ./temp/u7s)
assert "a live worker's sampler started with a relative workdir must survive hygiene (regression: '.' matched no worktree and was killed)" \
  "$([ -z "$(step_a_stub "$RW_S" "STUB_CWD_6001=$RW_LIVE")" ] && echo 1 || echo 0)"
assert "a relative-workdir sampler whose cwd is a deleted worktree is still reaped, by pid" \
  "$([ "$(step_a_stub "$RW_S" "STUB_CWD_6001=$RW_DEAD" | grep 'would run')" = '[dry-run] would run: kill 6001' ] && echo 1 || echo 0)"
RW_OUT=$(step_a_stub "$RW_S")
assert "a sampler whose cwd cannot be read is never killed (no provable owner)" \
  "$(! printf '%s\n' "$RW_OUT" | drain_grep -q 'would run' && echo 1 || echo 0)"
assert "an unresolvable workdir is logged loudly as orphan-skip with type, pid and args" \
  "$(printf '%s\n' "$RW_OUT" | drain_grep -qF '[hygiene] orphan-skip (unresolvable workdir): sample-run-metrics pid=6001 args=' && echo 1 || echo 0)"
assert "a '..' relative workdir whose cwd is gone cannot be resolved, so it is skipped, not killed" \
  "$([ -z "$(step_a_stub "$(mk_sampler 6001 ../x/temp/u7s)" "STUB_CWD_6001=$RW_DEAD" | grep 'would run')" ] && echo 1 || echo 0)"
RW_SUB_OUT=$(step_a_stub "$RW_S" "STUB_CWD_6001=$RW_LIVE/scripts")
assert "a live cwd (subdir of a live worktree) with a missing relative target is never killed (regression: lexical fallback resolved it to the subdir and reaped a live process)" \
  "$(! printf '%s\n' "$RW_SUB_OUT" | drain_grep -q 'would run' && echo 1 || echo 0)"
assert "a live cwd with a missing relative target is logged as orphan-skip (unresolvable workdir)" \
  "$(printf '%s\n' "$RW_SUB_OUT" | drain_grep -qF '[hygiene] orphan-skip (unresolvable workdir): sample-run-metrics pid=6001' && echo 1 || echo 0)"
RW_TWO="$(mk_sampler 6001 ./temp/u7s)
$(mk_sampler 6002 ./temp/u7s)"
assert "two samplers with the same relative workdir in different cwds: only the stale one dies" \
  "$([ "$(step_a_stub "$RW_TWO" "STUB_CWD_6001=$RW_LIVE" "STUB_CWD_6002=$RW_DEAD" | grep 'would run')" = '[dry-run] would run: kill 6002' ] && echo 1 || echo 0)"
RW_API="alice  6003   0.0  0.1  123456  1234 s001  S    10:00AM   0:00.05 /repo/target/release/u7s-apiserver --listen 127.0.0.1:6443 --kubeconfig ./temp/u7s/kubeconfig"
assert "a live worker's relative-workdir apiserver survives too (every process type shares the classification point)" \
  "$([ -z "$(step_a_stub "$RW_API" "STUB_CWD_6003=$RW_LIVE")" ] && echo 1 || echo 0)"
assert "an absolute-path orphan is killed by pid without consulting cwd" \
  "$([ "$(step_a_stub "$(mk_sampler 6004 /gone/dead/temp/u7s)" | grep 'would run')" = '[dry-run] would run: kill 6004' ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 2. STEP C -- in-flight guard.
# ---------------------------------------------------------------------------

PORCELAIN='worktree /repo
HEAD abc123
branch refs/heads/main

worktree /worktrees/agent-live
HEAD def456
branch refs/heads/worker/agent-live'

CHECKED_OUT=$(call checked_out_branches "$PORCELAIN")
assert "checked_out_branches extracts every worktree's checked-out branch" \
  "$(printf '%s\n' "$CHECKED_OUT" | drain_grep -qxF 'worker/agent-live' && printf '%s\n' "$CHECKED_OUT" | drain_grep -qxF 'main' && echo 1 || echo 0)"

RC=0
call is_checked_out 'worker/agent-live' "$CHECKED_OUT" || RC=$?
assert "a branch checked out in a live worktree is guarded as in-flight (must not be force-deleted)" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

RC=0
call is_checked_out 'worker/agent-gone' "$CHECKED_OUT" || RC=$?
assert "a branch NOT checked out in any worktree is not guarded by the in-flight check" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 3. STEP C -- patch-id merge check. Runs real git (not synthetic text)
#    against a disposable sandbox repo with a real `origin` remote, since
#    patch-id comparison genuinely needs two commit graphs.
# ---------------------------------------------------------------------------

BARE="$SANDBOX_ROOT/origin.git"
git init -q --bare "$BARE"

S="$SANDBOX_ROOT/patchid-repo"
new_sandbox "$S"
printf 'line one\n' > "$S/file.txt"
git -C "$S" add -A
git -C "$S" commit -q -m initial
git -C "$S" remote add origin "$BARE"
git -C "$S" push -q origin main

# Genuinely unmerged: a worker branch with a commit `origin/main` has never
# seen at all.
git -C "$S" branch worker/agent-unmerged main
git -C "$S" checkout -q worker/agent-unmerged
printf 'line one\nunmerged addition\n' > "$S/file.txt"
git -C "$S" commit -q -am 'unmerged work'
git -C "$S" checkout -q main

RC=0
WORKTREE_HYGIENE_REPO_ROOT="$S" call is_unmerged_by_patch_id worker/agent-unmerged >/dev/null 2>&1 || RC=$?
assert "a branch with commits origin/main has never seen at all is flagged unmerged (skip deletion)" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

# Genuinely merged: a branch that is a literal ancestor of origin/main (its
# commit was pushed straight to main) -- `git cherry` reports no output at
# all, since every commit in the branch is already reachable from upstream.
git -C "$S" branch worker/agent-ff-merged main
printf 'line one\nff merged addition\n' > "$S/file.txt"
git -C "$S" commit -q -am 'ff-mergeable work'
git -C "$S" push -q origin main
RC=0
WORKTREE_HYGIENE_REPO_ROOT="$S" call is_unmerged_by_patch_id worker/agent-ff-merged >/dev/null 2>&1 || RC=$?
assert "a branch whose commits are already an ancestor of origin/main is NOT flagged unmerged (safe to delete)" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

# The squash-merge case mayor-bootstrap.md's design specifically calls out:
# origin/main gains a NEW commit with the same net patch as the branch's
# commit (a different SHA, as a real squash-merge produces) --
# `git branch --merged` would call this branch unmerged (its commit SHA
# isn't an ancestor), but `git cherry` detects the patch-id match and still
# produces output (a `-`-prefixed line) -- so this branch is ALSO guarded
# as "has output, skip" under the loop body's literal semantics, same as
# the genuinely-unmerged case above (the loop is a conservative backstop,
# not the primary merge-cleanup path -- that's the merge/dashboard script's
# job once a PR is confirmed merged).
git -C "$S" checkout -q -b worker/agent-squashed main
printf 'line one\nsquash payload\n' > "$S/file.txt"
git -C "$S" commit -q -am 'squash payload'
git -C "$S" checkout -q main
printf 'line one\nsquash payload\n' > "$S/file.txt"
git -C "$S" commit -q -am 'squash payload (squash-merged onto main under a new SHA)'
git -C "$S" push -q origin main
RC=0
WORKTREE_HYGIENE_REPO_ROOT="$S" call is_unmerged_by_patch_id worker/agent-squashed >/dev/null 2>&1 || RC=$?
assert "a squash-merged branch (same patch, different SHA) still produces cherry output and is guarded, matching mayor-bootstrap.md's literal 'any output -> skip' rule" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 3b. STEP C -- open-PR guard. Observed 2026-08-28: PR #1433's
#    commits reached main via a DIFFERENT PR (#1435) while #1433 itself was
#    still open -- patch-id alone would call #1433's branch safe to delete,
#    but deleting it would auto-close the still-open PR and destroy its
#    review state. This must be judged on PR state, not patch-id.
# ---------------------------------------------------------------------------
OPEN_PRS='worker/agent-has-open-pr
worker/agent-other-open-pr'

RC=0
call has_open_pr 'worker/agent-has-open-pr' "$OPEN_PRS" || RC=$?
assert "a branch with an open PR is guarded, even though its commits might already be merged elsewhere by patch-id" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

RC=0
call has_open_pr 'worker/agent-no-pr' "$OPEN_PRS" || RC=$?
assert "a branch with no open PR is not guarded by the open-PR check" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 3c. STEP C -- live-worktree-directory guard. Observed
#    2026-08-28: a worker switched its worktree to a scratch branch
#    mid-dispatch, leaving worker/agent-<id> checked out nowhere --
#    is_checked_out alone is blind to this since it only sees what's
#    checked out RIGHT NOW, not which worktree directories still exist.
# ---------------------------------------------------------------------------
LIVE_AGENT_DIR="$SANDBOX_ROOT/live-agent-worktrees/ai/worktrees/agent-live123"
mkdir -p "$LIVE_AGENT_DIR"

RC=0
call has_live_worktree_dir 'worker/agent-live123' "$SANDBOX_ROOT/live-agent-worktrees" || RC=$?
assert "a worker/agent-<id> branch with a live worktree directory is guarded, regardless of what that worktree currently has checked out" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

RC=0
call has_live_worktree_dir 'worker/agent-gone456' "$SANDBOX_ROOT/live-agent-worktrees" || RC=$?
assert "a worker/agent-<id> branch with no matching worktree directory is not guarded by this check" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

RC=0
call has_live_worktree_dir 'main' "$SANDBOX_ROOT/live-agent-worktrees" || RC=$?
assert "a non-worker/agent-* branch name (e.g. main) never matches this check, even if a coincidentally-named directory existed" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 3d. STEP C -- --live-agents guard. THE only reliable liveness signal for
#    an in-process worker sub-agent (a sub-agent cannot call ListAgents on
#    itself, and `claude agents --json` doesn't enumerate in-process
#    subagents -- both confirmed directly). Fires FIRST and unconditionally,
#    ahead of every other STEP C guard, since it's the only one that isn't
#    itself derivable from stale git/filesystem state.
# ---------------------------------------------------------------------------

RC=0
call is_live_agent_branch 'worker/agent-abc123' 'xyz999,abc123,def456' || RC=$?
assert "a worker/agent-<id> branch whose id is ANY entry in a comma-separated --live-agents list is protected" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

RC=0
call is_live_agent_branch 'worker/agent-gone999' 'abc123,def456' || RC=$?
assert "a worker/agent-<id> branch whose id is NOT in --live-agents is not protected by this guard -- a genuinely stale branch must still be reapable" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

RC=0
call is_live_agent_branch 'worker/agent-abc123' '' || RC=$?
assert "an empty --live-agents set protects nothing -- an unknown agent must never be assumed live" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

RC=0
call is_live_agent_branch 'main' 'main' || RC=$?
assert "a non-worker/agent-* branch name never matches, even if it coincidentally equals a --live-agents entry" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

# --live-agents entries given as agent-<id> or worker/agent-<id> must still
# protect the worker: a mismatch silently strips protection from the
# destructive steps.
for LIVE_FORM in 'abc123' 'agent-abc123' 'worker/agent-abc123' 'xyz999, agent-abc123' 'xyz999, worker/agent-abc123'; do
  RC=0
  call is_live_agent_branch 'worker/agent-abc123' "$LIVE_FORM" || RC=$?
  assert "--live-agents entry form '${LIVE_FORM}' protects worker/agent-abc123 -- a prefixed id must not leave a live worker reapable" \
    "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"
done

RC=0
call is_live_agent_branch 'worker/agent-gone999' 'agent-abc123,worker/agent-def456' || RC=$?
assert "prefixed --live-agents entries still do not protect an unrelated worker branch" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 3e. Whitespace-tolerant --live-agents membership match. A comma-space-
#    joined list (e.g. "a, b, c") must protect EVERY id, not just the
#    first -- without normalization, the naive ",${live_agents}," substring
#    match leaves a leading space on every id after the first, so only the
#    first id in the list ever matches and every subsequent live worker is
#    left unprotected/reapable.
# ---------------------------------------------------------------------------

RC=0
call agent_id_is_live 'abc123' 'abc123, def456, ghi789' || RC=$?
assert "sanity: a comma-space-joined --live-agents list protects the FIRST id" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

RC=0
call agent_id_is_live 'def456' 'abc123, def456, ghi789' || RC=$?
assert "...and it protects the MIDDLE id too -- fails without normalization, since \", \" leaves the id as \" def456\", which never equals the bare \"def456\" the substring match searches for" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

RC=0
call agent_id_is_live 'ghi789' 'abc123, def456, ghi789' || RC=$?
assert "...and it protects the LAST id too, proving every id in a comma-space-joined list is protected, not just the first" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

RC=0
call is_live_agent_branch 'worker/agent-def456' 'abc123, def456, ghi789' || RC=$?
assert "the same whitespace tolerance holds at the STEP C/D branch-guard level (is_live_agent_branch) -- this is what actually protects a live worker's branch from force-delete" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 3f. STEP C -- reap-all (--no-live-workers) end-to-end. --no-live-workers
#    sets LIVE_AGENTS="" (see main()); this proves that with an EMPTY live
#    set, STEP C's merge-state and open-PR checks -- not --live-agents --
#    are what decide what's safe to delete. That's the safety constraint
#    --no-live-workers depends on: waiving the live-agent dimension must
#    never lower the staleness bar, or reap-all mode would nuke a branch
#    with a pending PR the instant zero workers are running. Mirrors the
#    real scenario this flag exists for: several completed workers' branches
#    have OPEN PRs (queued-to-merge or draft) and must survive a zero-live-
#    worker hygiene tick, while a genuinely merged, no-PR branch is reaped.
# ---------------------------------------------------------------------------
BARE_NLW="$SANDBOX_ROOT/origin-nlw.git"
git init -q --bare "$BARE_NLW"

NLW="$SANDBOX_ROOT/reap-all-repo"
new_sandbox "$NLW"
printf 'line one\n' > "$NLW/file.txt"
git -C "$NLW" add -A
git -C "$NLW" commit -q -m initial
git -C "$NLW" remote add origin "$BARE_NLW"
git -C "$NLW" push -q origin main

# Reapable: merged by patch-id (ff push straight to main), no open PR.
git -C "$NLW" branch worker/agent-mergednopr main
printf 'line one\nmerged no-pr work\n' > "$NLW/file.txt"
git -C "$NLW" commit -q -am 'merged, no open PR'
git -C "$NLW" push -q origin main

# NOT reapable despite ALSO being merged by patch-id: an OPEN PR still
# references it (the #1433/#1435 case STEP C's header documents) -- only
# has_open_pr, not patch-id, can see this.
git -C "$NLW" checkout -q -b worker/agent-openpr main
printf 'line one\nqueued-to-merge work\n' > "$NLW/file.txt"
git -C "$NLW" commit -q -am 'queued-to-merge work'
git -C "$NLW" checkout -q main
printf 'line one\nqueued-to-merge work\n' > "$NLW/file.txt"
git -C "$NLW" commit -q -am 'queued-to-merge work (already landed on main by patch-id, e.g. via a different PR)'
git -C "$NLW" push -q origin main

STUB_GH_ONE_OPEN_PR="$SANDBOX_ROOT/stub-gh-one-open-pr"
mkdir -p "$STUB_GH_ONE_OPEN_PR"
cat > "$STUB_GH_ONE_OPEN_PR/gh" <<'EOF'
#!/usr/bin/env bash
echo 'worker/agent-openpr'
EOF
chmod +x "$STUB_GH_ONE_OPEN_PR/gh"

LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$NLW" PATH="$STUB_GH_ONE_OPEN_PR:$PATH" \
  call step_c_stale_worker_branches >/dev/null 2>&1

assert "reap-all mode (LIVE_AGENTS=\"\", what --no-live-workers sets) reaps a branch that is merged by patch-id AND has no open PR -- the idle-state win this flag exists for" \
  "$(! git -C "$NLW" branch --list worker/agent-mergednopr | drain_grep -q worker/agent-mergednopr && echo 1 || echo 0)"

assert "...but PRESERVES a branch in that SAME empty live-set run when an OPEN PR still references it, even though patch-id alone says it's already merged -- proves reap-all mode does not lower STEP C's staleness bar, it only waives the live-agent dimension (the safety constraint --no-live-workers must uphold, checked on revert: deleting has_open_pr's guard would flip this to reaped)" \
  "$(git -C "$NLW" branch --list worker/agent-openpr | drain_grep -q worker/agent-openpr && echo 1 || echo 0)"

# End-to-end: a worker branch that is ALREADY MERGED (ff-mergeable, so
# is_unmerged_by_patch_id says false), has no open PR, and no live worktree
# directory -- by every OTHER STEP C guard this branch is indistinguishable
# from a genuinely stale, safe-to-delete one. Only --live-agents membership
# can save it, proving the guard fires "unconditionally, regardless of dir
# existence or merge state" (the exact original bug: a ListAgents-confirmed-
# live worker's branch was force-deleted anyway because every OTHER signal
# said "safe").
BARE_LIVE="$SANDBOX_ROOT/origin-live.git"
git init -q --bare "$BARE_LIVE"

L="$SANDBOX_ROOT/step-c-live-agent-repo"
new_sandbox "$L"
printf 'line one\n' > "$L/file.txt"
git -C "$L" add -A
git -C "$L" commit -q -m initial
git -C "$L" remote add origin "$BARE_LIVE"
git -C "$L" push -q origin main

git -C "$L" branch worker/agent-liveagent456 main
printf 'line one\nmore work on main\n' > "$L/file.txt"
git -C "$L" commit -q -am 'advance main'
git -C "$L" push -q origin main

STUB_GH_NO_OPEN_PRS="$SANDBOX_ROOT/stub-gh-no-open-prs"
mkdir -p "$STUB_GH_NO_OPEN_PRS"
cat > "$STUB_GH_NO_OPEN_PRS/gh" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$STUB_GH_NO_OPEN_PRS/gh"

LIVE_AGENTS="liveagent456" WORKTREE_HYGIENE_REPO_ROOT="$L" PATH="$STUB_GH_NO_OPEN_PRS:$PATH" \
  call step_c_stale_worker_branches >/dev/null 2>&1
assert "STEP C protects a worker/agent-<id> branch whose id IS in --live-agents even though it's already merged, has no open PR, and no live worktree directory -- every other guard alone would have called it safe to delete" \
  "$(git -C "$L" branch --list worker/agent-liveagent456 | drain_grep -q worker/agent-liveagent456 && echo 1 || echo 0)"

LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$L" PATH="$STUB_GH_NO_OPEN_PRS:$PATH" \
  call step_c_stale_worker_branches >/dev/null 2>&1
assert "...the SAME branch, with no matching --live-agents entry, is force-deleted -- proving the guard (not some accident of the other checks) is what protected it above" \
  "$(! git -C "$L" branch --list worker/agent-liveagent456 | drain_grep -q worker/agent-liveagent456 && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 4. STEP D -- gone-upstream match.
# ---------------------------------------------------------------------------

FOR_EACH_REF='main [ahead 1]
worker/agent-done [gone]
investigation/scratch
worker/agent-active [behind 2]'

GONE=$(call gone_upstream_branches "$FOR_EACH_REF")
assert "a branch with a [gone] upstream is matched for deletion" \
  "$(printf '%s\n' "$GONE" | drain_grep -qxF 'worker/agent-done' && echo 1 || echo 0)"
assert "a branch with no upstream configured at all (no track field) is NOT matched (only [gone] counts, not merely absent)" \
  "$(! printf '%s\n' "$GONE" | drain_grep -qxF 'investigation/scratch' && echo 1 || echo 0)"
assert "a branch that is merely behind (not gone) is NOT matched" \
  "$(! printf '%s\n' "$GONE" | drain_grep -qxF 'worker/agent-active' && echo 1 || echo 0)"
assert "a branch that is ahead (not gone) is NOT matched" \
  "$(! printf '%s\n' "$GONE" | drain_grep -qxF 'main' && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 4b. STEP D -- checked-out guard, exercised end-to-end (not via a
#    reimplemented text check) against a disposable sandbox repo with a real
#    worktree, since the bug is a genuine `git branch -d` refusal, not a
#    text-matching mistake. Regression: observed 2026-09-06 twice (PRs
#    #1595, #1599) -- a worker branch's upstream goes `[gone]` the instant
#    the merge queue deletes its remote head, which can race ahead of the
#    tick that reaps its worktree. Unlike STEP C, STEP D had no
#    is_checked_out guard, so `git branch -d` on that still-checked-out
#    branch made git refuse, and this script's `set -e` turned that refusal
#    into a whole-run abort (skipping STEP E) on what is actually a benign,
#    self-resolving race.
# ---------------------------------------------------------------------------

BARE_D="$SANDBOX_ROOT/origin-d.git"
git init -q --bare "$BARE_D"

D="$SANDBOX_ROOT/step-d-repo"
new_sandbox "$D"
printf 'line one\n' > "$D/file.txt"
git -C "$D" add -A
git -C "$D" commit -q -m initial
git -C "$D" remote add origin "$BARE_D"
git -C "$D" push -q origin main

# A branch checked out in a second worktree, then merged and its remote
# head deleted -- exactly the merge-queue race: local upstream tracking
# still points at origin/worker/agent-gone, but that ref is gone.
git -C "$D" branch worker/agent-gone main
git -C "$D" push -q -u origin worker/agent-gone
git -C "$D" worktree add -q "$SANDBOX_ROOT/step-d-worktree" worker/agent-gone
git -C "$D" push -q origin --delete worker/agent-gone
git -C "$D" fetch -q --prune origin

RC=0
WORKTREE_HYGIENE_REPO_ROOT="$D" call step_d_gone_upstream_branches >/dev/null 2>&1 || RC=$?
assert "STEP D does not abort the whole hygiene tick (skipping STEP E) when a gone-upstream branch is still checked out in a live worktree" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"
assert "...and the branch itself survives -- skipped for the tick's reap, not force-deleted out from under the live worktree" \
  "$(git -C "$D" branch --list worker/agent-gone | drain_grep -q worker/agent-gone && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 4c. STEP D -- --live-agents guard, exercised end-to-end against a
#    gone-upstream branch that is NOT checked out anywhere (unlike 4b
#    above, which covers the is_checked_out guard specifically) -- by
#    STEP D's only OTHER guard this branch is fully reapable via `-d`.
#    Only --live-agents membership can save it.
# ---------------------------------------------------------------------------

BARE_D2="$SANDBOX_ROOT/origin-d2.git"
git init -q --bare "$BARE_D2"

D2="$SANDBOX_ROOT/step-d-live-agent-repo"
new_sandbox "$D2"
printf 'line one\n' > "$D2/file.txt"
git -C "$D2" add -A
git -C "$D2" commit -q -m initial
git -C "$D2" remote add origin "$BARE_D2"
git -C "$D2" push -q origin main

git -C "$D2" branch worker/agent-liveagent789 main
git -C "$D2" push -q -u origin worker/agent-liveagent789
git -C "$D2" push -q origin --delete worker/agent-liveagent789
git -C "$D2" fetch -q --prune origin

LIVE_AGENTS="liveagent789" WORKTREE_HYGIENE_REPO_ROOT="$D2" call step_d_gone_upstream_branches >/dev/null 2>&1
assert "STEP D protects a gone-upstream worker/agent-<id> branch whose id IS in --live-agents, even though it's not checked out anywhere (STEP D's only other guard)" \
  "$(git -C "$D2" branch --list worker/agent-liveagent789 | drain_grep -q worker/agent-liveagent789 && echo 1 || echo 0)"

LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$D2" call step_d_gone_upstream_branches >/dev/null 2>&1
assert "...the SAME branch, with no matching --live-agents entry, is deleted -- proving the guard is what saved it above" \
  "$(! git -C "$D2" branch --list worker/agent-liveagent789 | drain_grep -q worker/agent-liveagent789 && echo 1 || echo 0)"

# 4d. STEP D -- an unmerged gone-upstream branch is deleted only when an
#    archive/*-findings tag holds its exact tip; otherwise it is kept loudly.
D3="$SANDBOX_ROOT/step-d-archived-repo"
BARE_D3="$SANDBOX_ROOT/origin-d3.git"
git init -q --bare "$BARE_D3"
new_sandbox "$D3"
printf 'x\n' > "$D3/file.txt"
git -C "$D3" add -A
git -C "$D3" commit -q -m initial
git -C "$D3" remote add origin "$BARE_D3"
git -C "$D3" push -q origin main
for b in archived ahead unarchived; do
  git -C "$D3" checkout -q -b "worker/agent-$b" main
  git -C "$D3" commit -q --allow-empty -m "findings $b"
  git -C "$D3" push -q -u origin "worker/agent-$b"
  git -C "$D3" checkout -q main
done
git -C "$D3" tag "archive/mayo""r-d3a-findings" "worker/agent-archived"
git -C "$D3" tag "archive/mayo""r-d3b-findings" "worker/agent-ahead"
git -C "$D3" checkout -q worker/agent-ahead
git -C "$D3" commit -q --allow-empty -m "more work after the archive"
git -C "$D3" checkout -q main
for b in archived ahead unarchived; do git -C "$D3" push -q origin --delete "worker/agent-$b"; done
git -C "$D3" fetch -q --prune origin

D3_RC=0
LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$D3" call step_d_gone_upstream_branches >/dev/null 2>&1 || D3_RC=$?
assert "STEP D force-deletes a gone-upstream branch whose exact tip is held by an archive/*-findings tag -- otherwise 'git branch -d' refuses it on every tick and the tick exits non-zero forever" \
  "$(! git -C "$D3" rev-parse -q --verify refs/heads/worker/agent-archived >/dev/null && echo 1 || echo 0)"
assert "STEP D keeps an unmerged gone-upstream branch with no archive tag -- its commits exist nowhere else" \
  "$(git -C "$D3" rev-parse -q --verify refs/heads/worker/agent-unarchived >/dev/null && echo 1 || echo 0)"
assert "STEP D keeps a branch that has commits beyond its archive tag -- the tag does not hold them" \
  "$(git -C "$D3" rev-parse -q --verify refs/heads/worker/agent-ahead >/dev/null && echo 1 || echo 0)"
assert "STEP D returns nonzero when it keeps an unmerged branch (loud), instead of aborting the run" \
  "$([ "$D3_RC" != 0 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 5. run_cmd dry-run gate -- the mechanism that keeps THIS test suite (and
#    any manual dry-run) from ever killing a real process or deleting a
#    real branch.
# ---------------------------------------------------------------------------

MARKER="$SANDBOX_ROOT/marker"
OUT=$(DRY_RUN=1 call run_cmd touch "$MARKER")
assert "DRY_RUN=1 logs the command instead of running it" \
  "$(printf '%s' "$OUT" | drain_grep -q 'would run: touch' && echo 1 || echo 0)"
assert "...and the gated command genuinely did not execute" \
  "$([ ! -e "$MARKER" ] && echo 1 || echo 0)"

call run_cmd touch "$MARKER" >/dev/null
assert "without DRY_RUN, run_cmd executes the real command" \
  "$([ -e "$MARKER" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 6. STEP E -- findings-enforcement drift backstop. Only the two pure
#    functions are covered here (bead-id extraction and staleness
#    classification, which together fully capture the branching logic);
#    step_e_stale_findings() itself isn't, since it calls live `bd show`
#    against this repo's real, mutable bead state -- referencing a real
#    bead ID here would make the test's outcome depend on that bead's
#    status at whatever moment CI happens to run, silently flipping
#    PASS/FAIL as unrelated bead lifecycle events occur elsewhere. This was
#    instead verified manually against real live bd state during
#    development (a scratch ai/findings/*.md staged against a genuinely
#    closed bead, a genuinely open bead, and a nonexistent bead ID all
#    produced the expected warn/silent split) -- the same "exercise the
#    real thing, not a synthetic stand-in" principle this suite follows
#    elsewhere, just not automatable here without a disposable bd database.
# ---------------------------------------------------------------------------

# Fixture suffixes below are intentionally 2 chars, one below the real
# generator's 3-5 char range (see check-bead-id-refs.sh), so these
# synthetic bead-ID-shaped strings don't trip that guard's rot check --
# they're placeholders for the parser test, not references to real beads.
FINDING_CLOSED="$SANDBOX_ROOT/finding-closed.md"
printf 'Bead: mayor-fx\n\nBody text.\n' > "$FINDING_CLOSED"
assert "bead_id_from_finding extracts the bead id from a well-formed header" \
  "$([ "$(call bead_id_from_finding "$FINDING_CLOSED")" = "mayor-fx" ] && echo 1 || echo 0)"

FINDING_NO_HEADER="$SANDBOX_ROOT/finding-no-header.md"
printf 'Just prose, no bead reference.\n' > "$FINDING_NO_HEADER"
assert "bead_id_from_finding returns empty for a file with no Bead: header (must not be treated as a match for any bead)" \
  "$([ -z "$(call bead_id_from_finding "$FINDING_NO_HEADER")" ] && echo 1 || echo 0)"

# Regression: a header with trailing descriptive text (e.g. a parenthetical
# naming related beads) used to be slurped whole, whitespace stripped, into
# one mangled compound token that matches no live bd record -- so a real,
# still-open finding got flagged stale and recommended for deletion. The
# parser must stop at the first bead-ID token and ignore everything after.
FINDING_TRAILING="$SANDBOX_ROOT/finding-trailing.md"
printf 'Bead: mayor-tp (decision-prep for mayor-ab Phase 3 / mayor-cd)\n\nBody text.\n' > "$FINDING_TRAILING"
EXTRACTED_TRAILING=$(call bead_id_from_finding "$FINDING_TRAILING")
assert "bead_id_from_finding stops at the bead-ID token instead of slurping trailing text (incl. other mayor-* mentions) into a mangled string that would never match any live bead" \
  "$([ "$EXTRACTED_TRAILING" = "mayor-tp" ] && echo 1 || echo 0)"

# Feeding the correctly-extracted id's status through is_stale_bead_status
# as "open" proves the fix, not a coincidental match, is what keeps a live
# finding with a trailing-parenthetical header from being flagged stale.
RC=0
call is_stale_bead_status "open" || RC=$?
assert "a trailing-parenthetical header for an open bead ($EXTRACTED_TRAILING) is NOT flagged stale once the id is extracted correctly" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

RC=0
call is_stale_bead_status "closed" || RC=$?
assert "is_stale_bead_status flags a closed bead as stale (the case check-findings-closed-bead-refs.sh already catches via the export)" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

RC=0
call is_stale_bead_status "" || RC=$?
assert "is_stale_bead_status flags an empty (no live bd record) status as stale -- the pruned-bead hole the export-based CI check cannot see" \
  "$([ "$RC" -eq 0 ] && echo 1 || echo 0)"

RC=0
call is_stale_bead_status "open" || RC=$?
assert "is_stale_bead_status does NOT flag an open bead -- must not warn on every routine in-flight finding" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

RC=0
call is_stale_bead_status "in_progress" || RC=$?
assert "is_stale_bead_status does NOT flag an in_progress bead" \
  "$([ "$RC" -eq 1 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 7. main()'s fail-safe refusal without --live-agents. STEP A/C/D are
#    destructive (process kill, branch delete); dir-existence and
#    merge-state checks alone already proved insufficient to tell a live
#    worker apart from a stale one, so a missing flag must abort the whole
#    run rather than guess "assume none live" or "assume all live". This
#    permanently forecloses the reap-a-live-worker bug class via
#    mis-invocation. Invokes the real script directly (not via __call,
#    which bypasses main()'s own argv parsing and this exact gate) with no
#    args at all -- safe because the refusal fires before any step runs, so
#    no real `ps aux`/git state is ever touched.
# ---------------------------------------------------------------------------

FAILSAFE_RC=0
FAILSAFE_OUT=$(bash "$SCRIPT" 2>&1) || FAILSAFE_RC=$?
assert "worktree-hygiene refuses to run at all when --live-agents is omitted, exiting non-zero instead of silently defaulting" \
  "$([ "$FAILSAFE_RC" -eq 2 ] && echo 1 || echo 0)"
assert "...and the refusal is explained on stderr naming the missing flag, not a silent no-op" \
  "$(printf '%s' "$FAILSAFE_OUT" | drain_grep -q -- '--live-agents' && echo 1 || echo 0)"
assert "...and no destructive-step log output appears at all -- STEP A/B/C/D/E never even started" \
  "$(! printf '%s' "$FAILSAFE_OUT" | drain_grep -qE '\[hygiene\]|worktree prune' && echo 1 || echo 0)"

# Same fail-safe, but for a PRESENT --live-agents flag whose VALUE is empty
# or whitespace-only -- the flag TOKEN appearing in argv is not enough on
# its own; without checking the value too, `--live-agents ""` (e.g. a
# ListAgents call that returned zero running agents, mis-joined into an
# empty string instead of omitting the flag) would sail past a
# presence-only check and run the destructive steps with an effectively
# empty live set, reaping any genuinely live worker.
FAILSAFE_EMPTY_RC=0
FAILSAFE_EMPTY_OUT=$(bash "$SCRIPT" --live-agents "" 2>&1) || FAILSAFE_EMPTY_RC=$?
assert "worktree-hygiene refuses to run when --live-agents is present but its value is the empty string, exiting non-zero rather than treating it as a valid (if empty) live set" \
  "$([ "$FAILSAFE_EMPTY_RC" -eq 2 ] && echo 1 || echo 0)"
assert "...and no destructive-step log output appears at all for the empty-value case either" \
  "$(! printf '%s' "$FAILSAFE_EMPTY_OUT" | drain_grep -qE '\[hygiene\]|worktree prune' && echo 1 || echo 0)"

FAILSAFE_WS_RC=0
FAILSAFE_WS_OUT=$(bash "$SCRIPT" --live-agents "   " 2>&1) || FAILSAFE_WS_RC=$?
assert "worktree-hygiene also refuses to run when --live-agents is whitespace-only -- a value that is non-empty as a raw string but carries no actual agent id must not bypass the fail-safe" \
  "$([ "$FAILSAFE_WS_RC" -eq 2 ] && echo 1 || echo 0)"
assert "...and no destructive-step log output appears at all for the whitespace-only case either" \
  "$(! printf '%s' "$FAILSAFE_WS_OUT" | drain_grep -qE '\[hygiene\]|worktree prune' && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 7b. main() -- --no-live-workers: an explicit, affirmative "zero live
#    workers" declaration, DISTINCT from the forgot-the-flag case above
#    (which --live-agents "" and omitting both flags both still trigger).
#    Without this flag, the idle state -- exactly when orphaned host
#    processes and stale branches accumulate -- could never be reaped,
#    since an empty --live-agents value is indistinguishable from a
#    forgotten flag. Mutually exclusive with --live-agents: passing both
#    leaves no way to tell which one the caller meant.
# ---------------------------------------------------------------------------

BOTH_RC=0
BOTH_OUT=$(bash "$SCRIPT" --live-agents abc123 --no-live-workers 2>&1) || BOTH_RC=$?
assert "worktree-hygiene refuses to run when BOTH --live-agents and --no-live-workers are given -- ambiguous which one the caller meant" \
  "$([ "$BOTH_RC" -eq 2 ] && echo 1 || echo 0)"
assert "...and the refusal names both flags as mutually exclusive, not a silent pick-one" \
  "$(printf '%s' "$BOTH_OUT" | drain_grep -q -- '--no-live-workers' && printf '%s' "$BOTH_OUT" | drain_grep -q -- '--live-agents' && echo 1 || echo 0)"

# --no-live-workers alone must NOT trip the fail-safe -- exercised through
# the REAL main() (not __call, which bypasses argv parsing) against a
# disposable sandbox repo. DRY_RUN=1 so STEP A's real `ps aux` scan of the
# host machine can never actually kill a real process regardless of what
# else happens to be running on the machine this test executes on, and
# `gh` is stubbed so STEP C never hits the real network.
BARE_NLW_MAIN="$SANDBOX_ROOT/origin-nlw-main.git"
git init -q --bare "$BARE_NLW_MAIN"
NLW_MAIN="$SANDBOX_ROOT/no-live-workers-main-repo"
new_sandbox "$NLW_MAIN"
printf 'line one\n' > "$NLW_MAIN/file.txt"
git -C "$NLW_MAIN" add -A
git -C "$NLW_MAIN" commit -q -m initial
git -C "$NLW_MAIN" remote add origin "$BARE_NLW_MAIN"
git -C "$NLW_MAIN" push -q origin main

STUB_GH_EMPTY="$SANDBOX_ROOT/stub-gh-empty"
mkdir -p "$STUB_GH_EMPTY"
cat > "$STUB_GH_EMPTY/gh" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$STUB_GH_EMPTY/gh"

NLW_MAIN_RC=0
NLW_MAIN_OUT=$(DRY_RUN=1 WORKTREE_HYGIENE_REPO_ROOT="$NLW_MAIN" PATH="$STUB_GH_EMPTY:$PATH" \
  bash "$SCRIPT" --no-live-workers 2>&1) || NLW_MAIN_RC=$?
assert "worktree-hygiene runs (does not refuse) with --no-live-workers alone, unlike an omitted or empty --live-agents -- this is the idle-state reap path the flag exists to unlock" \
  "$([ "$NLW_MAIN_RC" -eq 0 ] && echo 1 || echo 0)"
assert "...and the fail-safe refusal message never appears for --no-live-workers" \
  "$(! printf '%s' "$NLW_MAIN_OUT" | drain_grep -q 'refusing to run' && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 8. STEP F -- orphaned origin/worker/agent-* branches. Mirrors STEP C/D's
#    end-to-end sandbox style (a real bare "origin" repo, a stub `gh`), but
#    each branch under test is pushed to origin and then deleted LOCALLY --
#    the exact crashed-worker shape this step exists for (its worktree, and
#    often its local branch, are already gone; only the origin ref
#    remains). This proves origin_worker_branches() finds such a branch via
#    `ls-remote` -- STEP C's local `refs/heads/*` iteration cannot see it at
#    all, since there IS no local branch.
# ---------------------------------------------------------------------------

BARE_F="$SANDBOX_ROOT/origin-f.git"
git init -q --bare "$BARE_F"

F="$SANDBOX_ROOT/step-f-repo"
new_sandbox "$F"
printf 'line one\n' > "$F/file.txt"
git -C "$F" add -A
git -C "$F" commit -q -m initial
git -C "$F" remote add origin "$BARE_F"
git -C "$F" push -q origin main

# Reapable: crashed worker, no PR ever opened, id not in --live-agents.
git -C "$F" branch worker/agent-crashed main
git -C "$F" push -q origin worker/agent-crashed
git -C "$F" branch -D worker/agent-crashed

# NOT reapable: an OPEN PR still references this branch, even though it
# looks just as "crashed" (zero local trace) as the one above.
git -C "$F" branch worker/agent-openpr main
git -C "$F" push -q origin worker/agent-openpr
git -C "$F" branch -D worker/agent-openpr

# NOT reapable: id IS in --live-agents, even with no PR at all -- an
# in-flight worker that simply hasn't opened a PR yet.
git -C "$F" branch worker/agent-liveagent main
git -C "$F" push -q origin worker/agent-liveagent
git -C "$F" branch -D worker/agent-liveagent

assert "origin_worker_branches finds a branch via ls-remote even with zero local trace -- the crashed-worker shape STEP C's local refs/heads/* iteration cannot see" \
  "$(printf '%s\n' "$(call origin_worker_branches "$F")" | drain_grep -qxF 'worker/agent-openpr' && echo 1 || echo 0)"

STUB_GH_STEP_F="$SANDBOX_ROOT/stub-gh-step-f"
mkdir -p "$STUB_GH_STEP_F"
cat > "$STUB_GH_STEP_F/gh" <<'EOF'
#!/usr/bin/env bash
echo 'worker/agent-openpr'
EOF
chmod +x "$STUB_GH_STEP_F/gh"

# Reapable only after archiving: an audit worker's PR-less branch whose sole
# commit is the findings doc.
BEAD_PFX="mayo""r-"
git -C "$F" checkout -q -b worker/agent-audit main
mkdir -p "$F/ai/findings"
printf 'Bead: %saudit1\n' "$BEAD_PFX" > "$F/ai/findings/2026-01-01-${BEAD_PFX}audit1-cis.md"
git -C "$F" add -A
git -C "$F" commit -q -m "findings"
AUDIT_TIP=$(git -C "$F" rev-parse HEAD)
git -C "$F" push -q origin worker/agent-audit
git -C "$F" checkout -q main
git -C "$F" branch -D worker/agent-audit

# Findings branches whose local worktree still exists: clean one is reaped
# with its branch, dirty one is kept.
mkdir -p "$F/ai/worktrees"
for kind in clean dirty; do
  git -C "$F" worktree add -q -b "worker/agent-wt$kind" "$F/ai/worktrees/agent-wt$kind" main
  mkdir -p "$F/ai/worktrees/agent-wt$kind/ai/findings"
  printf 'Bead: %swt%s\n' "$BEAD_PFX" "$kind" > "$F/ai/worktrees/agent-wt$kind/ai/findings/2026-01-01-${BEAD_PFX}wt${kind}-x.md"
  git -C "$F/ai/worktrees/agent-wt$kind" add -A
  git -C "$F/ai/worktrees/agent-wt$kind" -c user.email=t@example.com -c user.name=T commit -q -m findings
  git -C "$F/ai/worktrees/agent-wt$kind" push -q origin "worker/agent-wt$kind"
done
printf 'scratch\n' > "$F/ai/worktrees/agent-wtdirty/scratch.txt"

LIVE_AGENTS="liveagent" WORKTREE_HYGIENE_REPO_ROOT="$F" PATH="$STUB_GH_STEP_F:$PATH" \
  call step_f_orphaned_origin_branches >/dev/null 2>&1

assert "STEP F tags an orphan branch whose commits touch ai/findings/ as archive/<bead>-findings at its tip, on origin -- otherwise deleting it destroys the only copy of an audit doc" \
  "$([ "$(git -C "$BARE_F" rev-parse "refs/tags/archive/${BEAD_PFX}audit1-findings^{commit}" 2>/dev/null)" = "$AUDIT_TIP" ] && echo 1 || echo 0)"
assert "...and only then deletes that branch from origin" \
  "$(! git -C "$F" ls-remote --heads origin 'worker/agent-audit' | drain_grep -q . && echo 1 || echo 0)"
assert "STEP F removes the clean local worktree and branch of an archived findings branch -- otherwise the tick reports no-pr-for-branch and the mayor cleans by hand" \
  "$([ ! -d "$F/ai/worktrees/agent-wtclean" ] && ! git -C "$F" rev-parse -q --verify refs/heads/worker/agent-wtclean >/dev/null && echo 1 || echo 0)"
assert "STEP F keeps a DIRTY worktree of an archived findings branch -- uncommitted files are not in the tag" \
  "$([ -d "$F/ai/worktrees/agent-wtdirty" ] && git -C "$F" rev-parse -q --verify refs/heads/worker/agent-wtdirty >/dev/null && echo 1 || echo 0)"
assert "a findings-free orphan branch gets no archive tag -- tags are for branches with unique findings only" \
  "$([ "$(git -C "$BARE_F" tag -l 'archive/*' | wc -l | tr -d ' ')" = "3" ] && echo 1 || echo 0)"

origin_f_heads() {
  git -C "$F" ls-remote --heads origin 'worker/agent-*' | awk '{print $2}'
}

assert "STEP F deletes a crashed-worker branch that exists ONLY on origin, has no open PR, and whose id is not in --live-agents -- the class of branch nothing else in this script or the merge queue ever revisits" \
  "$(! origin_f_heads | drain_grep -qxF 'refs/heads/worker/agent-crashed' && echo 1 || echo 0)"
assert "...but PRESERVES a same-shaped orphan-looking branch when an OPEN PR still references it -- has_open_pr, not liveness, is what saves it here" \
  "$(origin_f_heads | drain_grep -qxF 'refs/heads/worker/agent-openpr' && echo 1 || echo 0)"
assert "...and PRESERVES a branch whose id IS in --live-agents even with no PR at all -- an in-flight worker that hasn't opened a PR yet must never be reaped" \
  "$(origin_f_heads | drain_grep -qxF 'refs/heads/worker/agent-liveagent' && echo 1 || echo 0)"
# ---------------------------------------------------------------------------
# 8b. STEP F archive details: the tag's bead id comes from the findings
#     'Bead:' header, a colliding tag gets a tip suffix, a failed tag push
#     keeps the origin branch, DRY_RUN changes nothing, and the keep-paths of
#     the local-branch reap (commits beyond the tip, mid-operation worktree).
# ---------------------------------------------------------------------------

BARE_H="$SANDBOX_ROOT/origin-h.git"
git init -q --bare "$BARE_H"
cat > "$BARE_H/hooks/pre-receive" <<'EOF'
#!/bin/sh
while read old new ref; do
  case "$ref" in refs/tags/archive/*pushfail*) echo "rejected" >&2; exit 1 ;; esac
done
EOF
chmod +x "$BARE_H/hooks/pre-receive"

H="$SANDBOX_ROOT/step-h-repo"
new_sandbox "$H"
printf 'x\n' > "$H/file.txt"
git -C "$H" add -A
git -C "$H" commit -q -m initial
git -C "$H" remote add origin "$BARE_H"
git -C "$H" push -q origin main
mkdir -p "$H/ai/worktrees"

# Pushes a findings-only branch: <agent> <header bead> <file name>.
h_findings_branch() {
  local agent="$1" bead="$2" file="$3"
  git -C "$H" checkout -q -b "worker/agent-$agent" main
  mkdir -p "$H/ai/findings"
  printf 'Bead: %s\n' "$bead" > "$H/ai/findings/$file"
  git -C "$H" add ai/findings
  git -C "$H" commit -q -m "findings $agent"
  git -C "$H" push -q origin "worker/agent-$agent"
  git -C "$H" checkout -q main
  git -C "$H" branch -D "worker/agent-$agent" >/dev/null
}
H_PFX="mayo""r-"
h_findings_branch hdr "${H_PFX}hdr1" "2026-01-01-cis-audit.md"
h_findings_branch coll "${H_PFX}coll1" "2026-01-01-coll.md"
h_findings_branch pushfail "${H_PFX}pushfail1" "2026-01-01-pf.md"
git -C "$H" tag "archive/${H_PFX}coll1-findings" main
COLL_TIP=$(git -C "$H" ls-remote origin refs/heads/worker/agent-coll | cut -c1-8)

DRY_OUT=$(DRY_RUN=1 WORKTREE_HYGIENE_REPO_ROOT="$H" call step_f_orphaned_origin_branches 2>&1 || true)
assert "DRY_RUN STEP F creates no tag on origin and deletes no origin branch -- a dry run must be side-effect free" \
  "$([ -z "$(git -C "$BARE_H" tag -l 'archive/*')" ] && [ "$(git -C "$H" ls-remote --heads origin 'worker/agent-*' | wc -l | tr -d ' ')" = 3 ] && echo 1 || echo 0)"

WORKTREE_HYGIENE_REPO_ROOT="$H" call step_f_orphaned_origin_branches >/dev/null 2>&1 || true
assert "the archive tag is named from the findings 'Bead:' header, not the filename -- a file without the id in its name must not become archive/worker-agent-<id>-findings" \
  "$(git -C "$BARE_H" rev-parse -q --verify "refs/tags/archive/${H_PFX}hdr1-findings" >/dev/null && echo 1 || echo 0)"
assert "a tag name already taken by a different commit gets the tip suffix instead of being overwritten -- the earlier archive must survive" \
  "$(git -C "$BARE_H" rev-parse -q --verify "refs/tags/archive/${H_PFX}coll1-findings-$COLL_TIP" >/dev/null && echo 1 || echo 0)"
assert "...and the colliding local tag still points at its original commit" \
  "$([ "$(git -C "$H" rev-parse "archive/${H_PFX}coll1-findings^{commit}")" = "$(git -C "$H" rev-parse main)" ] && echo 1 || echo 0)"
assert "a failed archive-tag push keeps the origin branch -- deleting it would destroy the only copy of the findings" \
  "$(git -C "$H" ls-remote --heads origin 'worker/agent-pushfail' | drain_grep -q . && echo 1 || echo 0)"
assert "...while the archived branches are deleted from origin" \
  "$(! git -C "$H" ls-remote --heads origin 'worker/agent-hdr' 'worker/agent-coll' | drain_grep -q . && echo 1 || echo 0)"

# Keep-paths: origin tip archived, but the local branch must survive.
h_local_branch() {
  local agent="$1"
  h_findings_branch "$agent" "${H_PFX}$agent" "2026-01-01-$agent.md"
  git -C "$H" fetch -q origin "worker/agent-$agent"
  git -C "$H" worktree add -q -b "worker/agent-$agent" "$H/ai/worktrees/agent-$agent" FETCH_HEAD
}
h_local_branch ahead
git -C "$H/ai/worktrees/agent-ahead" -c user.email=t@example.com -c user.name=T commit -q --allow-empty -m "unpushed work"
h_local_branch midop
git -C "$H/ai/worktrees/agent-midop" rev-parse HEAD > "$(git -C "$H/ai/worktrees/agent-midop" rev-parse --path-format=absolute --git-path MERGE_HEAD)"

WORKTREE_HYGIENE_REPO_ROOT="$H" call step_f_orphaned_origin_branches >/dev/null 2>&1 || true
assert "STEP F keeps the local branch and worktree holding commits beyond the archived tip -- unpushed work is not in the tag" \
  "$([ -d "$H/ai/worktrees/agent-ahead" ] && git -C "$H" rev-parse -q --verify refs/heads/worker/agent-ahead >/dev/null && echo 1 || echo 0)"
assert "STEP F keeps a worktree mid-merge/rebase even though 'git status' is clean -- removing it discards the operation state" \
  "$([ -d "$H/ai/worktrees/agent-midop" ] && git -C "$H" rev-parse -q --verify refs/heads/worker/agent-midop >/dev/null && echo 1 || echo 0)"
assert "both keep-path branches are still archived and deleted from origin" \
  "$(git -C "$BARE_H" rev-parse -q --verify "refs/tags/archive/${H_PFX}ahead-findings" >/dev/null && git -C "$BARE_H" rev-parse -q --verify "refs/tags/archive/${H_PFX}midop-findings" >/dev/null && echo 1 || echo 0)"


# ---------------------------------------------------------------------------
# 9. STEP G -- fix-round worktrees on fix-<PR> branches. STEP C only knows
#    worker/agent-* names, so without STEP G these worktrees accumulate
#    forever after the worker finishes.
# ---------------------------------------------------------------------------

BARE_G="$SANDBOX_ROOT/origin-g.git"
git init -q --bare "$BARE_G"
G="$SANDBOX_ROOT/step-g-repo"
new_sandbox "$G"
printf 'x\n' > "$G/file.txt"
git -C "$G" add -A
git -C "$G" commit -q -m initial
git -C "$G" remote add origin "$BARE_G"
git -C "$G" push -q origin main
mkdir -p "$G/ai/worktrees"
for pair in done:fix-1 live:fix-2 dirty:fix-3 unpushed:fix-4; do
  id="${pair%%:*}"; br="${pair##*:}"
  git -C "$G" branch "$br" main
  git -C "$G" push -q origin "$br"
  git -C "$G" worktree add -q "$G/ai/worktrees/agent-$id" "$br"
done
printf 'wip\n' > "$G/ai/worktrees/agent-dirty/wip.txt"
git -C "$G/ai/worktrees/agent-dirty" add wip.txt
git -C "$G/ai/worktrees/agent-unpushed" config user.email test@example.com
git -C "$G/ai/worktrees/agent-unpushed" config user.name Test
git -C "$G/ai/worktrees/agent-unpushed" commit -q --allow-empty -m "local only"

LIVE_AGENTS="live" WORKTREE_HYGIENE_REPO_ROOT="$G" call step_g_fix_round_worktrees >/dev/null 2>&1
assert "STEP G reaps a finished fix-<PR> worktree (clean, pushed, agent not live) -- otherwise it survives every hygiene run until the mayor deletes it by hand" \
  "$([ ! -d "$G/ai/worktrees/agent-done" ] && echo 1 || echo 0)"
assert "...and deletes its local fix-<PR> branch" \
  "$(! git -C "$G" rev-parse --verify -q refs/heads/fix-1 >/dev/null && echo 1 || echo 0)"
assert "STEP G keeps a fix-<PR> worktree whose agent id is live -- reaping would pull the checkout from under a running worker" \
  "$([ -d "$G/ai/worktrees/agent-live" ] && echo 1 || echo 0)"
assert "STEP G keeps a worktree with uncommitted changes -- they exist nowhere else" \
  "$([ -d "$G/ai/worktrees/agent-dirty" ] && echo 1 || echo 0)"
assert "STEP G keeps a worktree with commits on no remote -- reaping would destroy unpushed work" \
  "$([ -d "$G/ai/worktrees/agent-unpushed" ] && echo 1 || echo 0)"
assert "STEP G returns 0 when every removal succeeded -- a nonzero rc on a clean run would make every hygiene tick report an anomaly" \
  "$(LIVE_AGENTS="live" WORKTREE_HYGIENE_REPO_ROOT="$G" call step_g_fix_round_worktrees >/dev/null 2>&1 && echo 1 || echo 0)"

# --no-live-workers sets LIVE_AGENTS="" (see main()): a worktree whose agent
# id would be live under --live-agents is reaped, while the clean/pushed
# guards still protect dirty and unpushed ones.
for pair in idle:fix-5 idledirty:fix-6; do
  id="${pair%%:*}"; br="${pair##*:}"
  git -C "$G" branch "$br" main
  git -C "$G" push -q origin "$br"
  git -C "$G" worktree add -q "$G/ai/worktrees/agent-$id" "$br"
done
printf 'wip\n' > "$G/ai/worktrees/agent-idledirty/wip.txt"
git -C "$G/ai/worktrees/agent-idledirty" add wip.txt
LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$G" call step_g_fix_round_worktrees >/dev/null 2>&1
assert "STEP G with an empty live set (--no-live-workers) reaps a finished fix-<PR> worktree, including one whose id was live in the earlier run -- otherwise idle-state ticks leave fix worktrees forever" \
  "$([ ! -d "$G/ai/worktrees/agent-idle" ] && [ ! -d "$G/ai/worktrees/agent-live" ] && echo 1 || echo 0)"
assert "...but an empty live set still keeps a dirty worktree -- waiving liveness must not waive the uncommitted-work guard" \
  "$([ -d "$G/ai/worktrees/agent-idledirty" ] && echo 1 || echo 0)"
assert "...and still keeps a worktree with unpushed commits" \
  "$([ -d "$G/ai/worktrees/agent-unpushed" ] && echo 1 || echo 0)"

# A worktree whose removal fails (locked) must not abort the step: later
# worktrees are still reaped and the failure surfaces as a nonzero rc.
for pair in aaalocked:fix-7 zzafter:fix-8; do
  id="${pair%%:*}"; br="${pair##*:}"
  git -C "$G" branch "$br" main
  git -C "$G" push -q origin "$br"
  git -C "$G" worktree add -q "$G/ai/worktrees/agent-$id" "$br"
done
git -C "$G" worktree lock "$G/ai/worktrees/agent-aaalocked"
G_RC=0
LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$G" call step_g_fix_round_worktrees >/dev/null 2>&1 || G_RC=$?
assert "STEP G keeps going after a failed worktree remove -- one locked worktree must not strand every later fix-<PR> worktree" \
  "$([ ! -d "$G/ai/worktrees/agent-zzafter" ] && echo 1 || echo 0)"
assert "...keeps the locked worktree and its branch" \
  "$([ -d "$G/ai/worktrees/agent-aaalocked" ] && git -C "$G" rev-parse --verify -q refs/heads/fix-7 >/dev/null && echo 1 || echo 0)"
assert "...and returns nonzero so the failed removal counts as an anomaly" \
  "$([ "$G_RC" -ne 0 ] && echo 1 || echo 0)"

# A failing `git branch -D` after a successful remove (a stale ref lock stands
# in for any failure) must not abort the step either.
for pair in aaabranchfail:fix-9 zzafter2:fix-10; do
  id="${pair%%:*}"; br="${pair##*:}"
  git -C "$G" branch "$br" main
  git -C "$G" push -q origin "$br"
  git -C "$G" worktree add -q "$G/ai/worktrees/agent-$id" "$br"
done
git -C "$G" worktree unlock "$G/ai/worktrees/agent-aaalocked"
git -C "$G" worktree remove --force "$G/ai/worktrees/agent-aaalocked"
touch "$G/.git/refs/heads/fix-9.lock"
G_RC=0
LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$G" call step_g_fix_round_worktrees >/dev/null 2>&1 || G_RC=$?
assert "STEP G keeps going after a failed branch delete -- one undeletable branch must not strand every later fix-<PR> worktree" \
  "$([ ! -d "$G/ai/worktrees/agent-zzafter2" ] && echo 1 || echo 0)"
assert "...and returns nonzero so the failed branch delete counts as an anomaly" \
  "$([ "$G_RC" -ne 0 ] && echo 1 || echo 0)"

# A finished worker's worker/agent-<id> branch stays checked out in its
# worktree, so STEP C skips it; STEP G must reap it or it lingers forever.
for id in wdone wlive wdirty wunpushed; do
  git -C "$G" branch "worker/agent-$id" main
  git -C "$G" worktree add -q "$G/ai/worktrees/agent-$id" "worker/agent-$id"
done
printf 'wip\n' > "$G/ai/worktrees/agent-wdirty/wip.txt"
git -C "$G/ai/worktrees/agent-wdirty" add wip.txt
git -C "$G/ai/worktrees/agent-wunpushed" config user.email test@example.com
git -C "$G/ai/worktrees/agent-wunpushed" config user.name Test
git -C "$G/ai/worktrees/agent-wunpushed" commit -q --allow-empty -m "local only"
LIVE_AGENTS="wlive" WORKTREE_HYGIENE_REPO_ROOT="$G" call step_g_fix_round_worktrees >/dev/null 2>&1
assert "STEP G reaps a finished worker/agent-<id> worktree (clean, nothing unpushed, not live) -- otherwise every completed worker leaves a worktree behind" \
  "$([ ! -d "$G/ai/worktrees/agent-wdone" ] && echo 1 || echo 0)"
assert "STEP G leaves a worker/agent-<id> branch to STEP C's merge and open-PR rules -- deleting it here would bypass them" \
  "$(git -C "$G" rev-parse --verify -q refs/heads/worker/agent-wdone >/dev/null && echo 1 || echo 0)"
assert "STEP G keeps a worker/agent-<id> worktree whose id is live -- reaping pulls the checkout from under a running worker" \
  "$([ -d "$G/ai/worktrees/agent-wlive" ] && echo 1 || echo 0)"
assert "STEP G keeps a dirty worker/agent-<id> worktree -- uncommitted work exists nowhere else" \
  "$([ -d "$G/ai/worktrees/agent-wdirty" ] && echo 1 || echo 0)"
assert "STEP G keeps a worker/agent-<id> worktree with unpushed commits -- reaping destroys unshipped work" \
  "$([ -d "$G/ai/worktrees/agent-wunpushed" ] && echo 1 || echo 0)"

# Closed-unmerged PR whose origin branch STEP F deleted: its commits survive
# only at refs/pull/<N>/head. Branches are never pushed, so `--remotes`
# alone sees nothing.
git -C "$G" config user.email test@example.com
git -C "$G" config user.name Test
git -C "$G" branch pr-base main
git -C "$G" worktree add -q "$G/ai/worktrees/agent-pbase" pr-base
git -C "$G/ai/worktrees/agent-pbase" commit -q --allow-empty -m "pr base"
PR_BASE_SHA=$(git -C "$G/ai/worktrees/agent-pbase" rev-parse HEAD)
git -C "$G/ai/worktrees/agent-pbase" commit -q --allow-empty -m "pr tip"
PR_TIP_SHA=$(git -C "$G/ai/worktrees/agent-pbase" rev-parse HEAD)
git -C "$G" push -q origin "$PR_TIP_SHA:refs/pull/7001/head"
for id in pclosed popen pancestor pdirty pbeyond; do
  git -C "$G" worktree add -q --detach "$G/ai/worktrees/agent-$id" "$PR_TIP_SHA"
  git -C "$G/ai/worktrees/agent-$id" checkout -q -b "local-$id"
done
git -C "$G" worktree remove --force "$G/ai/worktrees/agent-pbase"
git -C "$G" branch -D pr-base >/dev/null
git -C "$G/ai/worktrees/agent-pancestor" reset -q --hard "$PR_BASE_SHA"
printf 'wip\n' > "$G/ai/worktrees/agent-pdirty/wip.txt"
git -C "$G/ai/worktrees/agent-pdirty" add wip.txt
git -C "$G/ai/worktrees/agent-pbeyond" commit -q --allow-empty -m "after the pull ref"

STUB_GH_PULL="$SANDBOX_ROOT/stub-gh-pull"
mkdir -p "$STUB_GH_PULL"
cat > "$STUB_GH_PULL/gh" <<'EOF'
#!/usr/bin/env bash
[ -z "${STUB_OPEN_OID:-}" ] || printf 'unrelated-name %s\n' "$STUB_OPEN_OID"
EOF
chmod +x "$STUB_GH_PULL/gh"

# Open PR: the same tip is now an open PR's head, so only the open-PR
# exclusion protects worktrees reachable from it.
STUB_OPEN_OID="$PR_TIP_SHA" LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$G" PATH="$STUB_GH_PULL:$PATH" \
  call step_g_fix_round_worktrees >/dev/null 2>&1
assert "STEP G keeps a worktree whose HEAD is an open PR's head even though refs/pull/<N>/head holds it -- reaping closes review state under a PR still being worked" \
  "$([ -d "$G/ai/worktrees/agent-popen" ] && echo 1 || echo 0)"
assert "STEP G keeps a worktree whose HEAD is merely an ancestor of an open PR's pull-ref tip -- an open PR's pull ref must not count as a closed-PR safety net" \
  "$([ -d "$G/ai/worktrees/agent-pancestor" ] && echo 1 || echo 0)"

STUB_OPEN_OID="" LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$G" PATH="$STUB_GH_PULL:$PATH" \
  call step_g_fix_round_worktrees >/dev/null 2>&1
assert "STEP G reaps a clean worktree at the pull-ref tip of a closed PR whose origin branch is gone -- GitHub still holds the commits, so keeping it strands the worktree forever" \
  "$([ ! -d "$G/ai/worktrees/agent-pclosed" ] && ! git -C "$G" rev-parse --verify -q refs/heads/local-pclosed >/dev/null && echo 1 || echo 0)"
assert "STEP G reaps a worktree whose HEAD is an ancestor of the closed PR's tip -- a review-fix checkout behind the tip loses nothing" \
  "$([ ! -d "$G/ai/worktrees/agent-pancestor" ] && echo 1 || echo 0)"
assert "STEP G keeps a dirty worktree even when its HEAD is at a closed PR's tip -- uncommitted changes are on no ref" \
  "$([ -d "$G/ai/worktrees/agent-pdirty" ] && echo 1 || echo 0)"
assert "STEP G keeps a worktree with a commit beyond the closed PR's pull-ref tip -- that commit is on no remote and no pull ref" \
  "$([ -d "$G/ai/worktrees/agent-pbeyond" ] && echo 1 || echo 0)"

# Many pull refs: the verdict must cost a bounded number of git calls, not one
# merge-base per ref (a worktree matching no closed PR scanned ~2300 refs per
# run, ~50 min).
B_SHA=$(git -C "$G/ai/worktrees/agent-pbeyond" rev-parse HEAD)
git -C "$G/ai/worktrees/agent-pbeyond" commit -q --allow-empty -m "open-only tip"
C_SHA=$(git -C "$G/ai/worktrees/agent-pbeyond" rev-parse HEAD)
git -C "$G" push -q origin "$C_SHA:refs/pull/9001/head"
git -C "$G" worktree add -q --detach "$G/ai/worktrees/agent-popenonly" "$B_SHA"
git -C "$G/ai/worktrees/agent-popenonly" checkout -q -b local-popenonly
git -C "$G" worktree add -q --detach "$G/ai/worktrees/agent-pnone" "$PR_TIP_SHA"
git -C "$G/ai/worktrees/agent-pnone" checkout -q -b local-pnone
git -C "$G/ai/worktrees/agent-pnone" commit -q --allow-empty -m "on no pull ref"
git -C "$G" worktree add -q --detach "$G/ai/worktrees/agent-pbase2" "$PR_BASE_SHA"
git -C "$G/ai/worktrees/agent-pbase2" checkout -q -b local-pbase2
for n in $(seq 8000 8299); do
  printf 'refs/pull/%s/head\n' "$n"
done | while read -r ref; do
  git -C "$G" push -q origin "$PR_TIP_SHA:$ref"
done
SHIM_DIR="$SANDBOX_ROOT/git-shim"
SHIM_LOG="$SANDBOX_ROOT/git-shim.log"
mkdir -p "$SHIM_DIR"
cat > "$SHIM_DIR/git" <<EOF
#!/usr/bin/env bash
echo "\$*" >> "$SHIM_LOG"
exec "$(command -v git)" "\$@"
EOF
chmod +x "$SHIM_DIR/git"
: > "$SHIM_LOG"
STUB_OPEN_OID="$C_SHA" LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$G" PATH="$SHIM_DIR:$STUB_GH_PULL:$PATH" \
  call step_g_fix_round_worktrees >/dev/null 2>&1
assert "STEP G issues no per-ref merge-base calls across 300 pull refs -- a per-ref ancestry loop made one unmatched worktree cost ~50 minutes" \
  "$([ "$(grep -c 'merge-base' "$SHIM_LOG")" -eq 0 ] && echo 1 || echo 0)"
assert "STEP G total git calls stay far below the pull-ref count -- cost must not scale with refs x worktrees" \
  "$([ "$(wc -l < "$SHIM_LOG")" -lt 300 ] && echo 1 || echo 0)"
assert "STEP G still reaps a worktree reachable from a closed PR when many pull refs exist" \
  "$([ ! -d "$G/ai/worktrees/agent-pbase2" ] && echo 1 || echo 0)"
assert "STEP G keeps a worktree reachable only from an open PR's pull ref -- open PR review state must not count as a closed-PR safety net" \
  "$([ -d "$G/ai/worktrees/agent-popenonly" ] && echo 1 || echo 0)"
assert "STEP G keeps a worktree on a commit no pull ref contains, even with many pull refs -- deleting it loses unpushed work" \
  "$([ -d "$G/ai/worktrees/agent-pnone" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# STEP H: main's audit status. A red main audit is otherwise invisible
# (the audit is non-blocking for PRs), so the verdict and exit code are what
# make the mayor notice.
# ---------------------------------------------------------------------------
FAIL_JSON='[{"databaseId":42,"conclusion":"failure","url":"https://example.test/runs/42"}]'
assert "audit_verdict: a success conclusion is ok" \
  "$([ "$(call audit_verdict '[{"conclusion":"success"}]')" = ok ] && echo 1 || echo 0)"
assert "audit_verdict: a failure conclusion is failing (the whole point: a red main audit must not read as ok)" \
  "$([ "$(call audit_verdict "$FAIL_JSON")" = failing ] && echo 1 || echo 0)"
assert "audit_verdict: a cancelled run is unknown, not failing -- a manual cancel must not raise a false red-audit alert" \
  "$([ "$(call audit_verdict '[{"conclusion":"cancelled"}]')" = unknown ] && echo 1 || echo 0)"
assert "audit_verdict: a skipped run is unknown, not failing" \
  "$([ "$(call audit_verdict '[{"conclusion":"skipped"}]')" = unknown ] && echo 1 || echo 0)"
assert "audit_verdict: a cancelled newest run over an older failure is still failing -- a cancel must not mask a red audit" \
  "$([ "$(call audit_verdict '[{"conclusion":"cancelled"},{"conclusion":"failure"}]')" = failing ] && echo 1 || echo 0)"
assert "audit_verdict: a cancelled newest run over an older success is ok -- a cancel must not raise a false alert" \
  "$([ "$(call audit_verdict '[{"conclusion":"cancelled"},{"conclusion":"success"}]')" = ok ] && echo 1 || echo 0)"
assert "audit_verdict: timed_out is failing -- an audit that cannot complete is as actionable as a red one" \
  "$([ "$(call audit_verdict '[{"conclusion":"timed_out"}]')" = failing ] && echo 1 || echo 0)"
assert "audit_verdict: startup_failure is failing -- a broken audit workflow must not read as healthy" \
  "$([ "$(call audit_verdict '[{"conclusion":"startup_failure"}]')" = failing ] && echo 1 || echo 0)"
assert "audit_verdict: all-cancelled history is unknown, nothing decisive to judge" \
  "$([ "$(call audit_verdict '[{"conclusion":"cancelled"},{"conclusion":"skipped"},{"conclusion":"neutral"}]')" = unknown ] && echo 1 || echo 0)"
assert "audit_verdict: an empty run list is unknown, not failing" \
  "$([ "$(call audit_verdict '[]')" = unknown ] && echo 1 || echo 0)"
assert "audit_verdict: garbage input is unknown, not failing" \
  "$([ "$(call audit_verdict 'not json')" = unknown ] && echo 1 || echo 0)"

STUB_GH_AUDIT="$SANDBOX_ROOT/stub-gh-audit"
mkdir -p "$STUB_GH_AUDIT"
cat > "$STUB_GH_AUDIT/gh" <<'EOF'
#!/usr/bin/env bash
case "$1 $2" in
  "run list")
    [ -n "${STUB_AUDIT_LIST_FAIL:-}" ] && exit 1
    printf '%s' "${STUB_AUDIT_JSON:-}" ;;
  "run view") echo "error: RUSTSEC-2026-0001 found; also GHSA-abcd-1234-wxyz and RUSTSEC-2026-0001" ;;
esac
exit 0
EOF
chmod +x "$STUB_GH_AUDIT/gh"

H_OUT=$(PATH="$STUB_GH_AUDIT:$PATH" STUB_AUDIT_JSON="$FAIL_JSON" bash "$SCRIPT" __call step_h_main_audit 2>&1) && H_RC=0 || H_RC=$?
assert "STEP H returns 4 when main's audit failed, so the mayor tick sees a distinct code" \
  "$([ "$H_RC" -eq 4 ] && echo 1 || echo 0)"
assert "...and the alert carries the run URL and the deduplicated advisory ids" \
  "$(echo "$H_OUT" | drain_grep -q 'https://example.test/runs/42' && echo "$H_OUT" | drain_grep -q 'GHSA-abcd-1234-wxyz' && [ "$(echo "$H_OUT" | grep -o 'RUSTSEC-2026-0001' | wc -l)" -eq 1 ] && echo 1 || echo 0)"

H_OUT=$(PATH="$STUB_GH_AUDIT:$PATH" STUB_AUDIT_JSON='[{"databaseId":50,"conclusion":"cancelled","url":"https://example.test/runs/50"},{"databaseId":42,"conclusion":"timed_out","createdAt":"2026-01-02T03:04:05Z","url":"https://example.test/runs/42"}]' bash "$SCRIPT" __call step_h_main_audit 2>&1) && H_RC=0 || H_RC=$?
assert "STEP H alert names the decisive run (id, conclusion, created time, URL), not the cancelled newest one" \
  "$([ "$H_RC" -eq 4 ] && echo "$H_OUT" | drain_grep -q 'run 42 timed_out at 2026-01-02T03:04:05Z: https://example.test/runs/42' && echo 1 || echo 0)"

H_RC=0
PATH="$STUB_GH_AUDIT:$PATH" STUB_AUDIT_JSON='[{"conclusion":"success"}]' bash "$SCRIPT" __call step_h_main_audit >/dev/null 2>&1 || H_RC=$?
assert "STEP H returns 0 when main's audit is green" \
  "$([ "$H_RC" -eq 0 ] && echo 1 || echo 0)"

H_RC=0
H_OUT=$(PATH="$STUB_GH_AUDIT:$PATH" STUB_AUDIT_LIST_FAIL=1 bash "$SCRIPT" __call step_h_main_audit 2>&1) || H_RC=$?
assert "STEP H returns 0 with a warning when gh errors -- an offline tick must not be reported as a failing audit" \
  "$([ "$H_RC" -eq 0 ] && echo "$H_OUT" | drain_grep -q 'WARNING' && echo 1 || echo 0)"

H_RC=0
PATH="$STUB_GH_AUDIT:$PATH" STUB_AUDIT_JSON='[]' bash "$SCRIPT" __call step_h_main_audit >/dev/null 2>&1 || H_RC=$?
assert "STEP H returns 0 when there is no completed audit run yet" \
  "$([ "$H_RC" -eq 0 ] && echo 1 || echo 0)"

# End to end: the destructive-step guards (the refusal, the live-agent
# sets) must not hide the audit result, in either live-set mode.
H_RC=0
DRY_RUN=1 WORKTREE_HYGIENE_REPO_ROOT="$NLW_MAIN" PATH="$STUB_GH_AUDIT:$PATH" STUB_AUDIT_JSON="$FAIL_JSON" \
  bash "$SCRIPT" --no-live-workers >/dev/null 2>&1 || H_RC=$?
assert "main() exits with the audit bit (4) under --no-live-workers when main's audit failed" \
  "$([ "$H_RC" -eq 4 ] && echo 1 || echo 0)"
H_RC=0
DRY_RUN=1 WORKTREE_HYGIENE_REPO_ROOT="$NLW_MAIN" PATH="$STUB_GH_AUDIT:$PATH" STUB_AUDIT_JSON="$FAIL_JSON" \
  bash "$SCRIPT" --live-agents someagent >/dev/null 2>&1 || H_RC=$?
assert "main() exits with the audit bit (4) under --live-agents when main's audit failed" \
  "$([ "$H_RC" -eq 4 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 11. Open-PR guard on every destructive step, regardless of branch naming.
#     A fix-round worker's PR branch (worker/fix-foo, not agent-<id>) was
#     deleted along with its finished worktree by STEP G while its PR was
#     still open; GitHub then treats the PR head as gone.
# ---------------------------------------------------------------------------

STUB_GH_OPEN_PRS="$SANDBOX_ROOT/stub-gh-open-prs"
mkdir -p "$STUB_GH_OPEN_PRS"
cat > "$STUB_GH_OPEN_PRS/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' worker/fix-foo worker/fix-bar worker/agent-pr1 worker/agent-gone-pr
EOF
chmod +x "$STUB_GH_OPEN_PRS/gh"

BARE_P="$SANDBOX_ROOT/origin-p.git"
git init -q --bare "$BARE_P"
P="$SANDBOX_ROOT/open-pr-repo"
new_sandbox "$P"
printf 'x\n' > "$P/file.txt"
git -C "$P" add -A
git -C "$P" commit -q -m initial
git -C "$P" remote add origin "$BARE_P"
git -C "$P" push -q origin main
mkdir -p "$P/ai/worktrees"
# Finished fix-round worktrees (clean, pushed): one with an open PR, one without.
for pair in a1:worker/fix-foo a2:worker/fix-nopr; do
  id="${pair%%:*}"; br="${pair#*:}"
  git -C "$P" branch "$br" main
  git -C "$P" push -q origin "$br"
  git -C "$P" worktree add -q "$P/ai/worktrees/agent-$id" "$br"
done
LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$P" PATH="$STUB_GH_OPEN_PRS:$PATH" \
  call step_g_fix_round_worktrees >/dev/null 2>&1
assert "STEP G removes the worktree of a non-live open-PR branch (worker/fix-foo) but keeps the branch -- the PR needs only the remote branch, and a kept worktree is what exhausted the disk" \
  "$([ ! -d "$P/ai/worktrees/agent-a1" ] && git -C "$P" rev-parse --verify -q refs/heads/worker/fix-foo >/dev/null && echo 1 || echo 0)"
assert "...while a finished fix-round worktree and branch with no open PR is still reaped" \
  "$([ ! -d "$P/ai/worktrees/agent-a2" ] && ! git -C "$P" rev-parse --verify -q refs/heads/worker/fix-nopr >/dev/null && echo 1 || echo 0)"

# STEP C: agent-<id> branches whose agent is not live, no worktree dir.
for br in worker/agent-pr1 worker/agent-nopr; do
  git -C "$P" branch "$br" main
done
LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$P" PATH="$STUB_GH_OPEN_PRS:$PATH" \
  call step_c_stale_worker_branches >/dev/null 2>&1
assert "STEP C keeps a non-live worker/agent-<id> branch whose PR is open" \
  "$(git -C "$P" rev-parse --verify -q refs/heads/worker/agent-pr1 >/dev/null && echo 1 || echo 0)"
assert "...and deletes one with no open PR" \
  "$(! git -C "$P" rev-parse --verify -q refs/heads/worker/agent-nopr >/dev/null && echo 1 || echo 0)"

# STEP D: gone-upstream branches (including a non-agent one) with open PRs.
for br in worker/fix-bar worker/agent-gone-pr worker/fix-gone-nopr; do
  git -C "$P" branch "$br" main 2>/dev/null || true
  git -C "$P" push -q -u origin "$br"
  git -C "$P" push -q origin --delete "$br"
done
git -C "$P" fetch -q --prune origin
LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$P" PATH="$STUB_GH_OPEN_PRS:$PATH" \
  call step_d_gone_upstream_branches >/dev/null 2>&1
assert "STEP D keeps gone-upstream branches with an open PR (agent- and non-agent-named)" \
  "$(git -C "$P" rev-parse --verify -q refs/heads/worker/agent-gone-pr >/dev/null && git -C "$P" rev-parse --verify -q refs/heads/worker/fix-bar >/dev/null && echo 1 || echo 0)"
assert "...and deletes a gone-upstream branch with no open PR" \
  "$(! git -C "$P" rev-parse --verify -q refs/heads/worker/fix-gone-nopr >/dev/null && echo 1 || echo 0)"

# STEP G: a fix-round worktree whose LOCAL branch name differs from the PR head
# (pr9-fix vs PR head worker/fix-pr9) must survive while that PR is open,
# matched by HEAD sha. Its commit is pushed under another name so the
# "nothing unpushed" guard alone would call it reapable.
git -C "$P" checkout -q -b pr9-fix main
git -C "$P" commit -q --allow-empty -m pr9
PR9_SHA=$(git -C "$P" rev-parse HEAD)
git -C "$P" push -q origin pr9-fix:refs/heads/pr9-remote
git -C "$P" checkout -q main
git -C "$P" worktree add -q "$P/ai/worktrees/agent-a9" pr9-fix
STUB_GH_PR_SHA="$SANDBOX_ROOT/stub-gh-pr-sha"
mkdir -p "$STUB_GH_PR_SHA"
cat > "$STUB_GH_PR_SHA/gh" <<'EOF'
#!/usr/bin/env bash
printf 'worker/fix-pr9 %s\n' "$STUB_PR_SHA"
EOF
chmod +x "$STUB_GH_PR_SHA/gh"
STUB_PR_SHA="$PR9_SHA" LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$P" PATH="$STUB_GH_PR_SHA:$PATH" \
  call step_g_fix_round_worktrees >/dev/null 2>&1
assert "STEP G removes the worktree on local branch pr9-fix but keeps the branch while HEAD's sha is an open PR's head -- local name != PR head name, so a name-only check would delete a PR's only local ref" \
  "$([ ! -d "$P/ai/worktrees/agent-a9" ] && git -C "$P" rev-parse --verify -q refs/heads/pr9-fix >/dev/null && echo 1 || echo 0)"
git -C "$P" worktree add -q "$P/ai/worktrees/agent-a9b" pr9-fix
STUB_PR_SHA="deadbeef" LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$P" PATH="$STUB_GH_PR_SHA:$PATH" \
  call step_g_fix_round_worktrees >/dev/null 2>&1
assert "...and deletes the branch once no open PR head matches its sha (the guard is the sha match, not a blanket keep)" \
  "$([ ! -d "$P/ai/worktrees/agent-a9b" ] && ! git -C "$P" rev-parse --verify -q refs/heads/pr9-fix >/dev/null && echo 1 || echo 0)"

# gh failure: no destructive step may delete on an unknown PR list.
STUB_GH_FAIL="$SANDBOX_ROOT/stub-gh-fail"
mkdir -p "$STUB_GH_FAIL"
printf '#!/usr/bin/env bash\nexit 1\n' > "$STUB_GH_FAIL/gh"
chmod +x "$STUB_GH_FAIL/gh"
git -C "$P" branch worker/agent-failc main
git -C "$P" branch worker/fix-faild main
git -C "$P" push -q -u origin worker/fix-faild
git -C "$P" push -q origin --delete worker/fix-faild
git -C "$P" fetch -q --prune origin
git -C "$P" branch fix-failg main
git -C "$P" push -q origin fix-failg
git -C "$P" worktree add -q "$P/ai/worktrees/agent-a10" fix-failg
git -C "$P" branch worker/agent-failf main
git -C "$P" push -q origin worker/agent-failf
GH_FAIL_RC=0
for step in step_c_stale_worker_branches step_d_gone_upstream_branches step_f_orphaned_origin_branches step_g_fix_round_worktrees; do
  RC=0
  LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$P" PATH="$STUB_GH_FAIL:$PATH" \
    call "$step" >/dev/null 2>&1 || RC=$?
  [ "$RC" -ne 0 ] || GH_FAIL_RC=1
done
assert "C/D/F/G each exit non-zero when gh fails -- a failed PR fetch must never look like 'no open PRs'" \
  "$([ "$GH_FAIL_RC" -eq 0 ] && echo 1 || echo 0)"
assert "...and delete nothing (stale branch, gone-upstream branch, fix-round worktree, origin branch all survive)" \
  "$(git -C "$P" rev-parse --verify -q refs/heads/worker/agent-failc >/dev/null && git -C "$P" rev-parse --verify -q refs/heads/worker/fix-faild >/dev/null && [ -d "$P/ai/worktrees/agent-a10" ] && git -C "$P" ls-remote --exit-code origin refs/heads/worker/agent-failf >/dev/null && echo 1 || echo 0)"

# Step labels make the log attributable to a step.
git -C "$P" branch fix-lbl main
git -C "$P" push -q origin fix-lbl
git -C "$P" worktree add -q "$P/ai/worktrees/agent-a3" fix-lbl
P_OUT=$(DRY_RUN=1 LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$P" call step_g_fix_round_worktrees 2>&1 || true)
assert "destructive steps label their output with the step so the log names what was deleted" \
  "$(printf '%s\n' "$P_OUT" | drain_grep -q 'STEP G: removing worktree .*agent-a3 (branch fix-lbl' && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# STEP I: orphaned self-matching `until ! pgrep -f` wait loops (stubbed ps/pgrep).
# ---------------------------------------------------------------------------
WL_BIN="$SANDBOX_ROOT/wl-bin"
mkdir -p "$WL_BIN"
cat > "$WL_BIN/ps" <<'STUB'
#!/usr/bin/env bash
if [ "${1:-}" = "-o" ]; then  # parent lookup: ps -o command= -p PPID
  printf '%s\n' "${STUB_PARENTS:-}" | awk -v p="${@: -1}" '$1 == p { $1 = ""; print substr($0, 2) }'
else
  printf '%s\n' "$STUB_PS"
fi
STUB
cat > "$WL_BIN/pgrep" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$STUB_PS" | grep -E -- "${@: -1}" | awk '{print $1}'
STUB
chmod +x "$WL_BIN/ps" "$WL_BIN/pgrep"
wl_loop() {  # pid pattern [etime] [ppid] [command prefix]
  echo "$1 ${4:-1} ${3:-01:00:00} ${5:-/bin/zsh -c} until ! pgrep -f \"$2\" >/dev/null; do sleep 15; done"
}
step_i_dry() {  # ps lines -> every "would run:" line of a dry-run STEP I
  local out
  out=$(
    export DRY_RUN=1 WORKTREE_HYGIENE_REPO_ROOT="$SA_REAL" STUB_PS="$1" STUB_PARENTS="${2:-}"
    export PATH="$WL_BIN:$PATH"
    # shellcheck disable=SC1090
    source "$SCRIPT"
    step_i_orphaned_wait_loops 2>&1
  )
  printf '%s\n' "$out" | grep 'would run:' || true
}
WL_TARGET="9001 1 05:00:00 bash scripts/conformance/run-all.sh --vm alpha"
assert "STEP I: a wait loop whose target exited is killed -- it matches only itself and would hang its worker forever" \
  "$([ "$(step_i_dry "$(wl_loop 9100 'run-all.sh --vm alpha')")" = "[dry-run] would run: kill 9100" ] && echo 1 || echo 0)"
assert "STEP I: a wait loop whose target is still running is kept -- killing it would end a legitimate wait early" \
  "$([ -z "$(step_i_dry "$WL_TARGET
$(wl_loop 9100 'run-all.sh --vm alpha')")" ] && echo 1 || echo 0)"
WL_TWO="$(wl_loop 9100 'run-all.sh --vm alpha')
$(wl_loop 9101 'run-all.sh --vm alpha')"
assert "STEP I: a pattern matched only by other wait loops counts as dead -- both loops are killed, not each keeping the other alive" \
  "$([ "$(step_i_dry "$WL_TWO" | sort | tr '\n' ' ')" = "[dry-run] would run: kill 9100 [dry-run] would run: kill 9101 " ] && echo 1 || echo 0)"
assert "STEP I: with two loops on different targets only the dead target's loop is killed" \
  "$([ "$(step_i_dry "$WL_TARGET
$(wl_loop 9100 'run-all.sh --vm alpha')
$(wl_loop 9101 'run-all.sh --vm beta')")" = "[dry-run] would run: kill 9101" ] && echo 1 || echo 0)"
assert "STEP I: a 'while pgrep -f' loop whose target exited is killed -- it self-matches and hangs forever just like the until form" \
  "$([ "$(step_i_dry '9100 1 01:00:00 /bin/zsh -c while pgrep -f "run-all.sh --vm alpha" >/dev/null; do sleep 20; done; echo go')" = "[dry-run] would run: kill 9100" ] && echo 1 || echo 0)"
assert "STEP I: a 'while pgrep -f' loop with a live target is kept" \
  "$([ -z "$(step_i_dry "$WL_TARGET"'
9100 1 01:00:00 /bin/zsh -c while pgrep -f "run-all.sh --vm alpha" >/dev/null; do sleep 20; done; echo go')" ] && echo 1 || echo 0)"
WL_COMPOUND='9100 1 01:00:00 /bin/zsh -c until [ -f /tmp/done ] && ! pgrep -f "run-all.sh --vm alpha" >/dev/null; do sleep 20; done; echo go'
assert "STEP I: an 'until [ -f F ] && ! pgrep -f' loop whose target exited is killed -- the file test can't rescue a self-matching loop" \
  "$([ "$(step_i_dry "$WL_COMPOUND")" = "[dry-run] would run: kill 9100" ] && echo 1 || echo 0)"
assert "STEP I: a compound-condition loop with a live target is kept" \
  "$([ -z "$(step_i_dry "$WL_TARGET
$WL_COMPOUND")" ] && echo 1 || echo 0)"
assert "STEP I: an unquoted pattern is never killed -- the target can't be read, so the loop might be legitimate" \
  "$([ -z "$(step_i_dry "9100 1 01:00:00 /bin/zsh -c until ! pgrep -f run-all.sh >/dev/null; do sleep 15; done")" ] && echo 1 || echo 0)"
assert "STEP I: a bracket-form loop with a live target is kept -- killing it would end a legitimate wait early" \
  "$([ -z "$(step_i_dry "$WL_TARGET
$(wl_loop 9100 '[r]un-all.sh --vm alpha')")" ] && echo 1 || echo 0)"
assert "STEP I: a bracket-form loop with a dead target and old enough is killed" \
  "$([ "$(step_i_dry "$(wl_loop 9100 '[r]un-all.sh --vm alpha')")" = "[dry-run] would run: kill 9100" ] && echo 1 || echo 0)"
assert "STEP I: a non-shell process whose args contain the loop text is never killed -- it could be an editor or gh/bd with a body" \
  "$([ -z "$(step_i_dry "$(wl_loop 9100 'run-all.sh --vm alpha' 01:00:00 1 'gh pr create --body')")" ] && echo 1 || echo 0)"
assert "STEP I: a long-lived zsh -c wrapper that only quotes loop text is never killed -- e.g. a gh pr create body, not a loop" \
  "$([ -z "$(step_i_dry '9100 1 01:00:00 /bin/zsh -c gh pr create --body '"'"'until ! pgrep -f "run-all.sh --vm alpha" >/dev/null; do sleep 15; done'"'"'')" ] && echo 1 || echo 0)"
assert "STEP I: a loop after '&&' starts a statement and is killed when its target exited" \
  "$([ "$(step_i_dry '9100 1 01:00:00 /bin/zsh -c echo go && until ! pgrep -f "run-all.sh --vm alpha" >/dev/null; do sleep 15; done')" = "[dry-run] would run: kill 9100" ] && echo 1 || echo 0)"
WL_UNTIL='until ! pgrep -f "run-all.sh --vm alpha" >/dev/null; do sleep 15; done'
for wl_lead in '{ ' '( ' '(' 'if false; then :; else ' 'if false; then :; elif ' '! '; do
  assert "STEP I: a loop after '$wl_lead' starts a statement and is killed when its target exited -- else a real orphan survives" \
    "$([ "$(step_i_dry "9100 1 01:00:00 /bin/zsh -c $wl_lead$WL_UNTIL")" = "[dry-run] would run: kill 9100" ] && echo 1 || echo 0)"
done
assert "STEP I: a loop after an ANSI-C quote with an escaped quote is killed -- \$'a\\'b' must not leave the scanner inside a quote" \
  "$([ "$(step_i_dry "9100 1 01:00:00 /bin/zsh -c echo \$'a\\'b'; $WL_UNTIL")" = "[dry-run] would run: kill 9100" ] && echo 1 || echo 0)"
assert "STEP I: loop text inside an ANSI-C quote is not a loop" \
  "$([ -z "$(step_i_dry "9100 1 01:00:00 /bin/zsh -c echo \$'x\\'; $WL_UNTIL'")" ] && echo 1 || echo 0)"
assert "STEP I: limactl shell ... until ! pgrep is never killed -- host pgrep can't see the guest target" \
  "$([ -z "$(step_i_dry "$(wl_loop 9100 'run-all.sh --vm alpha' 01:00:00 1 'limactl shell vm -- bash -c')")" ] && echo 1 || echo 0)"
assert "STEP I: a shell bash -c loop containing ssh is never killed -- the target is on a remote host" \
  "$([ -z "$(step_i_dry "$(wl_loop 9100 'run-all.sh --vm alpha' 01:00:00 1 'bash -c ssh host')")" ] && echo 1 || echo 0)"
assert "STEP I: a loop whose parent is limactl is never killed -- the target is in the guest" \
  "$([ -z "$(step_i_dry "$(wl_loop 9100 'run-all.sh --vm alpha' 01:00:00 8000)" "8000 limactl shell vm -- bash -c ...")" ] && echo 1 || echo 0)"
assert "STEP I: a loop younger than the age guard is never killed -- its target may not have started yet" \
  "$([ -z "$(step_i_dry "$(wl_loop 9100 'run-all.sh --vm alpha' 00:09:59)")" ] && echo 1 || echo 0)"
assert "STEP I: a loop at exactly the age guard is killed" \
  "$([ "$(step_i_dry "$(wl_loop 9100 'run-all.sh --vm alpha' 10:00)")" = "[dry-run] would run: kill 9100" ] && echo 1 || echo 0)"
assert "STEP I: a day-prefixed etime parses as old" \
  "$([ "$(step_i_dry "$(wl_loop 9100 'run-all.sh --vm alpha' 2-03:04:05)")" = "[dry-run] would run: kill 9100" ] && echo 1 || echo 0)"
assert "STEP I: a line with a non-numeric pid never kills -- kill must not receive garbage" \
  "$([ -z "$(step_i_dry "$(wl_loop abc 'run-all.sh --vm alpha')")" ] && echo 1 || echo 0)"
assert "STEP I: a line with an unparsable etime never kills -- age is unknown so the loop is kept" \
  "$([ -z "$(step_i_dry "$(wl_loop 9100 'run-all.sh --vm alpha' soon)")" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# STEP J -- guarded bd Dolt GC (stub bd / pgrep; the real store is never touched).
# ---------------------------------------------------------------------------
J_DIR="$SANDBOX_ROOT/step-j"
mkdir -p "$J_DIR/bin" "$J_DIR/repo/.beads/embeddeddolt"
cat > "$J_DIR/bd" <<'STUB'
#!/usr/bin/env bash
# args: -C <dir> export -o <file> | -C <dir> gc ...
shift 2
case "$1" in
  export)
    if [ -f "$J_GC_DONE" ]; then printf '%s\n' "${J_EXPORT_AFTER:-same}" > "$3"; else printf 'same\n' > "$3"; fi ;;
  gc)
    echo "$*" >> "$J_GC_LOG"; touch "$J_GC_DONE"; exit "${J_GC_RC:-0}" ;;
esac
STUB
chmod +x "$J_DIR/bd"
printf '#!/usr/bin/env bash\n[ -n "${J_BD_PIDS:-}" ] && echo "$J_BD_PIDS" && exit 0\nexit 1\n' > "$J_DIR/bin/pgrep"
chmod +x "$J_DIR/bin/pgrep"

step_j_run() {  # LIVE_AGENTS value, then NAME=VALUE env -> stdout+stderr, "rc=N" last line
  local live="$1"; shift
  rm -f "$J_DIR/gc.log" "$J_DIR/gc.done" "$J_DIR/gc-state"
  [ -z "${J_STATE:-}" ] || printf "%s" "$J_STATE" > "$J_DIR/gc-state"
  local rc=0 out
  out=$(env "$@" PATH="$J_DIR/bin:$PATH" HYGIENE_BD="$J_DIR/bd" HYGIENE_GC_STATE="$J_DIR/gc-state" WORKTREE_HYGIENE_REPO_ROOT="$J_DIR/repo" \
    J_GC_LOG="$J_DIR/gc.log" J_GC_DONE="$J_DIR/gc.done" LIVE_AGENTS="$live" bash "$SCRIPT" __call step_j_bd_gc 2>&1) || rc=$?
  printf '%s\nrc=%s\n' "$out" "$rc"
}

J_OUT=$(step_j_run "")
assert "STEP J: with no live workers and no bd process, GC runs with the full flags (else the bloated store is never compacted)" \
  "$([ "$(cat "$J_DIR/gc.log" 2>/dev/null)" = "gc --skip-decay --full --force" ] && echo 1 || echo 0)"
assert "STEP J: a clean GC reports the unchanged export and exits 0 (else every idle tick cries wolf)" \
  "$(grep -q 'export unchanged' <<< "$J_OUT" && grep -qx 'rc=0' <<< "$J_OUT" && echo 1 || echo 0)"

assert "STEP J: a successful GC records the post-GC store size, so later runs can tell whether garbage has accumulated" \
  "$([ -f "$J_DIR/gc-state" ] && echo 1 || echo 0)"

head -c 3000000 /dev/zero > "$J_DIR/repo/.beads/embeddeddolt/blob"
J_OUT=$(J_STATE=2000 step_j_run "")
assert "STEP J: a store below 2x the last post-GC size skips the GC and logs both sizes -- hourly GCs on a mostly-clean store grew it by ~10M each" \
  "$([ ! -f "$J_DIR/gc.log" ] && grep -q 'skipped -- store [0-9]*K is below 2x the last post-GC size (2000K)' <<< "$J_OUT" && grep -qx 'rc=0' <<< "$J_OUT" && echo 1 || echo 0)"
J_OUT=$(J_STATE=1000 step_j_run "")
assert "STEP J: a store at or above 2x the last post-GC size still runs the GC -- real bloat must keep being compacted" \
  "$([ -f "$J_DIR/gc.log" ] && echo 1 || echo 0)"
rm -f "$J_DIR/repo/.beads/embeddeddolt/blob"

J_OUT=$(step_j_run "abc123")
assert "STEP J: live workers (--live-agents) skip the GC -- a worker's bd write would race the file-locked Dolt store" \
  "$([ ! -f "$J_DIR/gc.log" ] && grep -q 'skipped -- live workers' <<< "$J_OUT" && grep -qx 'rc=0' <<< "$J_OUT" && echo 1 || echo 0)"

J_OUT=$(step_j_run "" J_BD_PIDS=4242)
assert "STEP J: a running bd process skips the GC and logs why -- GC under a live writer can corrupt or block the store" \
  "$([ ! -f "$J_DIR/gc.log" ] && grep -q 'bd process is running' <<< "$J_OUT" && grep -qx 'rc=0' <<< "$J_OUT" && echo 1 || echo 0)"

mkdir -p "$J_DIR/errbin"
printf '#!/usr/bin/env bash\nexit 2\n' > "$J_DIR/errbin/pgrep"
chmod +x "$J_DIR/errbin/pgrep"
rm -f "$J_DIR/gc.log" "$J_DIR/gc.done"
J_RC=0
J_OUT=$(PATH="$J_DIR/errbin:$PATH" HYGIENE_BD="$J_DIR/bd" WORKTREE_HYGIENE_REPO_ROOT="$J_DIR/repo" J_GC_LOG="$J_DIR/gc.log" J_GC_DONE="$J_DIR/gc.done" LIVE_AGENTS="" bash "$SCRIPT" __call step_j_bd_gc 2>&1) || J_RC=$?
assert "STEP J: an erroring pgrep skips the GC and logs why -- treating an error as 'no bd running' would GC under a live writer" \
  "$([ ! -f "$J_DIR/gc.log" ] && grep -q 'pgrep failed' <<< "$J_OUT" && [ "$J_RC" = 0 ] && echo 1 || echo 0)"

# PATH holding every tool the step needs except pgrep.
mkdir -p "$J_DIR/nopgrep"
for t in bash env tr sed awk grep cat mktemp du shasum rm date dirname basename id sort uniq head cut wc git; do
  tp=$(command -v "$t" 2>/dev/null) && ln -sf "$tp" "$J_DIR/nopgrep/$t"
done
rm -f "$J_DIR/gc.log" "$J_DIR/gc.done"
J_RC=0
J_OUT=$(PATH="$J_DIR/nopgrep" HYGIENE_BD="$J_DIR/bd" WORKTREE_HYGIENE_REPO_ROOT="$J_DIR/repo" J_GC_LOG="$J_DIR/gc.log" J_GC_DONE="$J_DIR/gc.done" LIVE_AGENTS="" "$J_DIR/nopgrep/bash" "$SCRIPT" __call step_j_bd_gc 2>&1) || J_RC=$?
assert "STEP J: a missing pgrep skips the GC and logs why -- failing open would GC without knowing whether bd is running" \
  "$([ ! -f "$J_DIR/gc.log" ] && grep -q 'pgrep not found' <<< "$J_OUT" && [ "$J_RC" = 0 ] && echo 1 || echo 0)"

J_OUT=$(step_j_run "" DRY_RUN=1)
assert "STEP J: DRY_RUN=1 logs the would-run line and never invokes bd gc -- a dry run must not compact the store" \
  "$([ ! -f "$J_DIR/gc.log" ] && grep -q '\[dry-run\] would run: bd gc' <<< "$J_OUT" && grep -qx 'rc=0' <<< "$J_OUT" && echo 1 || echo 0)"

J_OUT=$(step_j_run "" J_EXPORT_AFTER=different)
assert "STEP J: an export that changes across GC is an anomaly -- exit 1 with both hashes logged, so lost issues are noticed" \
  "$(grep -qx 'rc=1' <<< "$J_OUT" && grep -q 'ALERT: bd export changed' <<< "$J_OUT" && [ "$(grep -oE '[0-9a-f]{64}' <<< "$J_OUT" | sort -u | wc -l)" -eq 2 ] && echo 1 || echo 0)"
J_KEPT=$(grep -oE '\(/[^)]*hygiene-bd-export-[a-z]+\.[A-Za-z0-9]+\)' <<< "$J_OUT" | tr -d '()')
assert "STEP J: the before/after export tmpfiles still exist after a mismatch -- the operator needs them to diff" \
  "$([ "$(wc -l <<< "$J_KEPT")" -eq 2 ] && for f in $J_KEPT; do [ -f "$f" ] || exit 1; done && echo 1 || echo 0)"
rm -f $J_KEPT

J_OUT=$(step_j_run "" J_GC_RC=1)
assert "STEP J: a failing bd gc warns and exits 1 -- the operator must look at a possibly half-compacted store" \
  "$(grep -qx 'rc=1' <<< "$J_OUT" && grep -q "STEP J WARNING: 'bd gc' failed" <<< "$J_OUT" && echo 1 || echo 0)"

# main(): a STEP J failure must not stop the steps around it, and must set exit 1.
J_MAIN_RC=0
J_MAIN=$(HYGIENE_BD="$J_DIR/bd" J_GC_RC=1 J_GC_LOG="$J_DIR/gc.log" J_GC_DONE="$J_DIR/gc.done" WORKTREE_HYGIENE_REPO_ROOT="$J_DIR/repo" PATH="$J_DIR/bin:$PATH" bash -c '
  source "$1"
  step_a_orphaned_processes() { echo ran-A; }
  step_b_prune_worktrees() { echo ran-B; }
  step_l_merged_fix_round_worktrees() { echo ran-L; }
  step_c_stale_worker_branches() { echo ran-C; }
  step_d_gone_upstream_branches() { echo ran-D; }
  step_e_stale_findings() { echo ran-E; }
  step_f_orphaned_origin_branches() { echo ran-F; }
  step_g_fix_round_worktrees() { echo ran-G; }
  step_k_detached_verifier_worktrees() { echo ran-K; }
  step_i_orphaned_wait_loops() { echo ran-I; }
  step_h_main_audit() { echo ran-H; }
  main --no-live-workers
' hygiene "$SCRIPT" 2>&1) || J_MAIN_RC=$?
assert "STEP J: a bd gc failure exits 1 yet every other step (destructive ones before, audit after) still runs" \
  "$(for s in A B L C D E F G K I H; do grep -qx "ran-$s" <<< "$J_MAIN" || exit 1; done; [ "$J_MAIN_RC" = 1 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 10. STEP K -- detached-HEAD verifier worktrees. They have no branch, so
#     STEP C/D/G never reap them and they accumulate after every verification.
# ---------------------------------------------------------------------------

BARE_K="$SANDBOX_ROOT/origin-k.git"
git init -q --bare "$BARE_K"
K="$SANDBOX_ROOT/step-k-repo"
new_sandbox "$K"
printf 'x\n' > "$K/file.txt"
git -C "$K" add -A
git -C "$K" commit -q -m initial
git -C "$K" remote add origin "$BARE_K"
git -C "$K" push -q origin main
mkdir -p "$K/ai/worktrees"
for id in kdone klive kdirty kuntracked koffmain kopenpr; do
  git -C "$K" worktree add -q --detach "$K/ai/worktrees/agent-$id" main
done
git -C "$K" worktree add -q -b worker/agent-kbranch "$K/ai/worktrees/agent-kbranch" main
printf 'wip\n' > "$K/ai/worktrees/agent-kdirty/file.txt"
printf 'new\n' > "$K/ai/worktrees/agent-kuntracked/scratch.txt"
for id in koffmain kopenpr; do
  git -C "$K/ai/worktrees/agent-$id" config user.email test@example.com
  git -C "$K/ai/worktrees/agent-$id" config user.name Test
  git -C "$K/ai/worktrees/agent-$id" commit -q --allow-empty -m "$id tip"
done
K_OPEN_TIP=$(git -C "$K/ai/worktrees/agent-kopenpr" rev-parse HEAD)

STUB_GH_K="$SANDBOX_ROOT/stub-gh-k"
mkdir -p "$STUB_GH_K"
cat > "$STUB_GH_K/gh" <<'EOF'
#!/usr/bin/env bash
printf 'some-pr %s\n' "$STUB_OPEN_OID"
EOF
chmod +x "$STUB_GH_K/gh"

K_RC=0
STUB_OPEN_OID="$K_OPEN_TIP" LIVE_AGENTS="klive" WORKTREE_HYGIENE_REPO_ROOT="$K" PATH="$STUB_GH_K:$PATH" \
  call step_k_detached_verifier_worktrees >"$SANDBOX_ROOT/k.out" 2>&1 || K_RC=$?
assert "STEP K reaps a clean detached worktree whose HEAD is on origin/main -- otherwise every verifier leaves a worktree behind forever" \
  "$([ ! -d "$K/ai/worktrees/agent-kdone" ] && echo 1 || echo 0)"
assert "STEP K reaps a clean detached worktree whose HEAD is only on an open PR's head -- those commits survive on the PR" \
  "$([ ! -d "$K/ai/worktrees/agent-kopenpr" ] && echo 1 || echo 0)"
assert "STEP K keeps a detached worktree whose agent id is live -- reaping pulls the checkout from under a running verifier" \
  "$([ -d "$K/ai/worktrees/agent-klive" ] && echo 1 || echo 0)"
assert "STEP K keeps a detached worktree with tracked changes and never even attempts its removal -- relying on git's refusal alone would break the day someone adds --force, and would raise a false exit-1 anomaly every tick" \
  "$([ -d "$K/ai/worktrees/agent-kdirty" ] && ! grep -q 'agent-kdirty' "$SANDBOX_ROOT/k.out" && echo 1 || echo 0)"
assert "STEP K keeps a detached worktree whose HEAD is on neither origin/main nor an open PR -- reaping destroys unpushed commits" \
  "$([ -d "$K/ai/worktrees/agent-koffmain" ] && echo 1 || echo 0)"
assert "STEP K leaves a branch-checked-out worktree alone -- branch worktrees belong to STEP C/G" \
  "$([ -d "$K/ai/worktrees/agent-kbranch" ] && echo 1 || echo 0)"
assert "STEP K keeps a worktree with untracked files (no --force) and returns nonzero so the mayor sees the failed remove" \
  "$([ -d "$K/ai/worktrees/agent-kuntracked" ] && [ "$K_RC" -ne 0 ] && echo 1 || echo 0)"

STUB_OPEN_OID="$K_OPEN_TIP" LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$K" PATH="$STUB_GH_K:$PATH" \
  call step_k_detached_verifier_worktrees >/dev/null 2>&1 || true
assert "STEP K with an empty live set (--no-live-workers) reaps the formerly live worktree -- idle ticks must not strand verifier worktrees" \
  "$([ ! -d "$K/ai/worktrees/agent-klive" ] && echo 1 || echo 0)"
assert "...but an empty live set still keeps the dirty worktree -- waiving liveness must not waive the uncommitted-work guard" \
  "$([ -d "$K/ai/worktrees/agent-kdirty" ] && echo 1 || echo 0)"

# STEP K hardening: gh failure, live-id spellings, mid-operation worktrees.
for id in kgh kfa kfb kmrebase kmapply kmcherry kmmerge; do
  git -C "$K" worktree add -q --detach "$K/ai/worktrees/agent-$id" main
done
touch_marker() {  # <worktree> <marker>
  local gd
  gd=$(git -C "$1" rev-parse --absolute-git-dir)
  case "$2" in
    rebase-merge|rebase-apply) mkdir "$gd/$2" ;;
    *) printf 'deadbeef\n' > "$gd/$2" ;;
  esac
}
touch_marker "$K/ai/worktrees/agent-kmrebase" rebase-merge
touch_marker "$K/ai/worktrees/agent-kmapply" rebase-apply
touch_marker "$K/ai/worktrees/agent-kmcherry" CHERRY_PICK_HEAD
touch_marker "$K/ai/worktrees/agent-kmmerge" MERGE_HEAD

STUB_GH_FAIL="$SANDBOX_ROOT/stub-gh-fail"
mkdir -p "$STUB_GH_FAIL"
printf '#!/usr/bin/env bash\nexit 1\n' > "$STUB_GH_FAIL/gh"
chmod +x "$STUB_GH_FAIL/gh"
K_GH_RC=0
LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$K" PATH="$STUB_GH_FAIL:$PATH" \
  call step_k_detached_verifier_worktrees >/dev/null 2>&1 || K_GH_RC=$?
assert "STEP K returns 1 and removes nothing when the open-PR query fails -- an empty PR list must never be read as 'no open PRs'" \
  "$([ "$K_GH_RC" = 1 ] && [ -d "$K/ai/worktrees/agent-kgh" ] && [ -d "$K/ai/worktrees/agent-kfa" ] && echo 1 || echo 0)"

LIVE_AGENTS="agent-kfa,worker/agent-kfb" WORKTREE_HYGIENE_REPO_ROOT="$K" PATH="$STUB_GH_K:$PATH" STUB_OPEN_OID="$K_OPEN_TIP" \
  call step_k_detached_verifier_worktrees >/dev/null 2>&1 || true
assert "STEP K protects a live id given as agent-<hex> -- the mayor passes ids in either spelling" \
  "$([ -d "$K/ai/worktrees/agent-kfa" ] && echo 1 || echo 0)"
assert "STEP K protects a live id given as worker/agent-<hex>" \
  "$([ -d "$K/ai/worktrees/agent-kfb" ] && echo 1 || echo 0)"
assert "...while a non-live clean detached worktree in the same run is still reaped (the live checks above are not vacuous)" \
  "$([ ! -d "$K/ai/worktrees/agent-kgh" ] && echo 1 || echo 0)"
assert "STEP K keeps worktrees mid-rebase (rebase-merge/ and rebase-apply/) -- removing them destroys the in-progress rebase state" \
  "$([ -d "$K/ai/worktrees/agent-kmrebase" ] && [ -d "$K/ai/worktrees/agent-kmapply" ] && echo 1 || echo 0)"
assert "STEP K keeps worktrees mid-cherry-pick (CHERRY_PICK_HEAD) and mid-merge (MERGE_HEAD)" \
  "$([ -d "$K/ai/worktrees/agent-kmcherry" ] && [ -d "$K/ai/worktrees/agent-kmmerge" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 11. STEP L -- fix-round worktrees on their own worker/agent-<id> branch.
#     Their branch never has a PR, so without STEP L the worktree (and with it
#     the branch, which STEP C skips while checked out) lives forever.
# ---------------------------------------------------------------------------

BARE_L="$SANDBOX_ROOT/origin-l.git"
git init -q --bare "$BARE_L"
LR="$SANDBOX_ROOT/step-l-repo"
new_sandbox "$LR"
printf 'x\n' > "$LR/file.txt"
git -C "$LR" add -A
git -C "$LR" commit -q -m initial
git -C "$LR" remote add origin "$BARE_L"
git -C "$LR" push -q origin main
mkdir -p "$LR/ai/worktrees"
for id in lmerged llive ldirty lunmerged lopen lmid; do
  git -C "$LR" worktree add -q -b "worker/agent-$id" "$LR/ai/worktrees/agent-$id" main
done
printf 'new\n' > "$LR/ai/worktrees/agent-ldirty/scratch.txt"
git -C "$LR/ai/worktrees/agent-lunmerged" config user.email test@example.com
git -C "$LR/ai/worktrees/agent-lunmerged" config user.name Test
printf 'work\n' > "$LR/ai/worktrees/agent-lunmerged/work.txt"
git -C "$LR/ai/worktrees/agent-lunmerged" add -A
git -C "$LR/ai/worktrees/agent-lunmerged" commit -q -m "unmerged work"
touch_marker "$LR/ai/worktrees/agent-lmid" MERGE_HEAD
git -C "$LR" commit -q --allow-empty -m "main advances"
git -C "$LR" push -q origin main
git -C "$LR" worktree add -q -b worker/agent-lhead "$LR/ai/worktrees/agent-lhead" main
git -C "$LR/ai/worktrees/agent-lhead" config user.email test@example.com
git -C "$LR/ai/worktrees/agent-lhead" config user.name Test
git -C "$LR/ai/worktrees/agent-lhead" commit -q --allow-empty -m "fix-round commit pushed to another branch"
LHEAD_OID=$(git -C "$LR/ai/worktrees/agent-lhead" rev-parse HEAD)
git -C "$LR" merge -q --ff-only worker/agent-lhead
git -C "$LR" commit -q --allow-empty -m "main advances past lhead"
git -C "$LR" push -q origin main
git -C "$LR" worktree add -q -b worker/agent-lfresh "$LR/ai/worktrees/agent-lfresh" main

STUB_GH_L="$SANDBOX_ROOT/stub-gh-l"
mkdir -p "$STUB_GH_L"
printf '#!/usr/bin/env bash\necho "worker/agent-lopen 0000000000000000000000000000000000000001"\necho "fix-pr-branch %s"\n' "$LHEAD_OID" > "$STUB_GH_L/gh"
chmod +x "$STUB_GH_L/gh"

L_RC=0
LIVE_AGENTS="agent-llive" WORKTREE_HYGIENE_REPO_ROOT="$LR" PATH="$STUB_GH_L:$PATH" \
  call step_l_merged_fix_round_worktrees >"$SANDBOX_ROOT/l.out" 2>&1 || L_RC=$?
LIVE_AGENTS="agent-llive" WORKTREE_HYGIENE_REPO_ROOT="$LR" PATH="$STUB_GH_L:$PATH" \
  call step_c_stale_worker_branches >/dev/null 2>&1 || true
assert "STEP L then STEP C reap a merged fix-round worktree AND its branch in one run -- otherwise every fix round strands a worktree and a no-pr-for-branch tick anomaly" \
  "$([ "$L_RC" = 0 ] && [ ! -d "$LR/ai/worktrees/agent-lmerged" ] && ! git -C "$LR" rev-parse -q --verify refs/heads/worker/agent-lmerged >/dev/null && echo 1 || echo 0)"
assert "STEP L keeps a live worker's worktree even though its branch is merged -- reaping pulls the checkout from under a running worker" \
  "$([ -d "$LR/ai/worktrees/agent-llive" ] && echo 1 || echo 0)"
assert "STEP L keeps a worker/agent-<id> worktree whose HEAD is an open PR head under a different branch name -- a fix-round worker pushes HEAD:<pr-branch>, and reaping then branch-deleting would orphan the PR's head" \
  "$([ -d "$LR/ai/worktrees/agent-lhead" ] && echo 1 || echo 0)"
assert "STEP L keeps a worktree with untracked files -- scratch work is not recoverable from git" \
  "$([ -d "$LR/ai/worktrees/agent-ldirty" ] && echo 1 || echo 0)"
assert "STEP L keeps a worktree whose branch has commits not in origin/main -- reaping then branch-deleting loses unmerged work" \
  "$([ -d "$LR/ai/worktrees/agent-lunmerged" ] && echo 1 || echo 0)"
assert "STEP L keeps a worktree whose branch has an open PR -- STEP C deleting that branch would auto-close the PR" \
  "$([ -d "$LR/ai/worktrees/agent-lopen" ] && git -C "$LR" rev-parse -q --verify refs/heads/worker/agent-lopen >/dev/null && echo 1 || echo 0)"
assert "STEP L keeps a worktree stopped mid-merge -- removal destroys the in-progress operation state" \
  "$([ -d "$LR/ai/worktrees/agent-lmid" ] && echo 1 || echo 0)"
assert "STEP L keeps a branch sitting exactly at origin/main -- it looks identical to a worker spawned a moment ago" \
  "$([ -d "$LR/ai/worktrees/agent-lfresh" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 12. STEP G keys on worktree liveness: any non-live clean worktree whose HEAD
#     is on a remote is removed whatever its branch is called; dirty/unpushed
#     ones are salvaged and kept; every non-live worktree loses target/.
# ---------------------------------------------------------------------------

BARE_W="$SANDBOX_ROOT/origin-w.git"
git init -q --bare "$BARE_W"
W="$SANDBOX_ROOT/step-g-liveness-repo"
new_sandbox "$W"
printf 'x\n' > "$W/file.txt"
printf "target/\ntemp/\n" > "$W/.gitignore"
git -C "$W" add -A
git -C "$W" commit -q -m initial
git -C "$W" remote add origin "$BARE_W"
git -C "$W" push -q origin main
mkdir -p "$W/ai/worktrees" "$W/temp/review-scratch"
for pair in wfix:fix-77 wgate:gate-77 wmayor:worker/lead-xyz wpr:worker/pr-branch; do
  id="${pair%%:*}"; br="${pair#*:}"
  git -C "$W" branch "$br" main
  git -C "$W" push -q origin "$br"
  git -C "$W" worktree add -q "$W/ai/worktrees/agent-$id" "$br"
  mkdir -p "$W/ai/worktrees/agent-$id/target"
  echo big > "$W/ai/worktrees/agent-$id/target/blob"
done
git -C "$W" worktree add -q --detach "$W/temp/review-scratch/scratch1" main
for id in wdirty wunpushed wlive; do
  git -C "$W" branch "worker/agent-$id" main
  git -C "$W" push -q origin "worker/agent-$id"
  git -C "$W" worktree add -q "$W/ai/worktrees/agent-$id" "worker/agent-$id"
  mkdir -p "$W/ai/worktrees/agent-$id/target" "$W/ai/worktrees/agent-$id/temp/research"
  echo big > "$W/ai/worktrees/agent-$id/target/blob"
  mkdir -p "$W/ai/worktrees/agent-$id/temp/research/x-target"
done
mkdir -p "$W/ai/worktrees/agent-wdirty/temp/research/y-target"
echo big > "$W/ai/worktrees/agent-wdirty/temp/research/y-target/blob"
rm -rf "$W/ai/worktrees/agent-wdirty/temp/research/x-target"
printf 'edit\n' > "$W/ai/worktrees/agent-wdirty/file.txt"
git -C "$W/ai/worktrees/agent-wunpushed" config user.email test@example.com
git -C "$W/ai/worktrees/agent-wunpushed" config user.name Test
git -C "$W/ai/worktrees/agent-wunpushed" commit -q --allow-empty -m "local only"

STUB_GH_W="$SANDBOX_ROOT/stub-gh-w"
mkdir -p "$STUB_GH_W"
printf '#!/usr/bin/env bash\nprintf "%%s\\n" worker/pr-branch\n' > "$STUB_GH_W/gh"
chmod +x "$STUB_GH_W/gh"
LIVE_AGENTS="wlive" WORKTREE_HYGIENE_REPO_ROOT="$W" PATH="$STUB_GH_W:$PATH" \
  call step_g_fix_round_worktrees >/dev/null 2>&1 || true

assert "STEP G removes clean pushed worktrees on fix-*, gate-* and worker/lead-* branches -- branch-name keyed cleanup leaked every one of these" \
  "$([ ! -d "$W/ai/worktrees/agent-wfix" ] && [ ! -d "$W/ai/worktrees/agent-wgate" ] && [ ! -d "$W/ai/worktrees/agent-wmayor" ] && echo 1 || echo 0)"
assert "STEP G removes a non-live worktree whose branch has an open PR and keeps the branch -- the PR needs only the remote branch" \
  "$([ ! -d "$W/ai/worktrees/agent-wpr" ] && git -C "$W" rev-parse --verify -q refs/heads/worker/pr-branch >/dev/null && echo 1 || echo 0)"
assert "STEP G removes a clean temp/review-scratch worktree -- review scratch space was out of scope and leaked" \
  "$([ ! -d "$W/temp/review-scratch/scratch1" ] && echo 1 || echo 0)"
assert "STEP G keeps a dirty non-live worktree and saves its diff to temp/hygiene-salvage -- uncommitted work must never be lost" \
  "$([ -d "$W/ai/worktrees/agent-wdirty" ] && ls "$W"/temp/hygiene-salvage/wdirty-*.patch >/dev/null 2>&1 && grep -q '^+edit' "$W"/temp/hygiene-salvage/wdirty-*.patch && echo 1 || echo 0)"
assert "STEP G keeps a worktree with unpushed commits and saves a bundle holding them -- they exist on no remote" \
  "$([ -d "$W/ai/worktrees/agent-wunpushed" ] && git -C "$W" bundle verify "$(ls "$W"/temp/hygiene-salvage/wunpushed-*.bundle)" >/dev/null 2>&1 && echo 1 || echo 0)"
assert "STEP G leaves a live worktree entirely alone: no removal, no salvage, no target/ deletion -- a running build would break" \
  "$([ -d "$W/ai/worktrees/agent-wlive/target" ] && [ -d "$W/ai/worktrees/agent-wlive/temp/research" ] && ! ls "$W"/temp/hygiene-salvage/wlive-* >/dev/null 2>&1 && echo 1 || echo 0)"
assert "STEP G reclaims target/ and temp/research/*-target of kept non-live worktrees -- 2.6-23 GB each filled the disk" \
  "$([ ! -e "$W/ai/worktrees/agent-wdirty/target" ] && [ ! -e "$W/ai/worktrees/agent-wdirty/temp/research/y-target" ] && [ ! -e "$W/ai/worktrees/agent-wunpushed/target" ] && [ ! -e "$W/ai/worktrees/agent-wunpushed/temp/research/x-target" ] && echo 1 || echo 0)"

# A worktree whose HEAD is held only by an archive tag is removable too.
git -C "$W" worktree add -q --detach "$W/ai/worktrees/agent-wtag" "$(git -C "$W/ai/worktrees/agent-wunpushed" rev-parse HEAD)"
git -C "$W" tag archive/test-findings "$(git -C "$W/ai/worktrees/agent-wunpushed" rev-parse HEAD)"
LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$W" PATH="$STUB_GH_W:$PATH" \
  call step_g_fix_round_worktrees >/dev/null 2>&1 || true
assert "STEP G removes a worktree whose HEAD is contained in an archive tag -- the commits are preserved there" \
  "$([ ! -d "$W/ai/worktrees/agent-wtag" ] && [ ! -d "$W/ai/worktrees/agent-wunpushed" ] && echo 1 || echo 0)"
assert "STEP G still keeps the dirty worktree when nothing is live -- an empty live set must not waive the uncommitted-work guard" \
  "$([ -d "$W/ai/worktrees/agent-wdirty" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 12b. A worktree that is in use, or whose remote refs / ignored files cannot
#      be trusted, is never removed or reclaimed, whatever --live-agents says.
# ---------------------------------------------------------------------------
BUSY_PIDS=()
cleanup_busy() {
  local p
  for p in ${BUSY_PIDS[@]+"${BUSY_PIDS[@]}"}; do kill -KILL "$p" 2>/dev/null || true; done
  rm -rf "$SANDBOX_ROOT"
}
trap cleanup_busy EXIT

BARE_B="$SANDBOX_ROOT/origin-b.git"
git init -q --bare "$BARE_B"
B="$SANDBOX_ROOT/step-g-busy-repo"
new_sandbox "$B"
printf 'x\n' > "$B/file.txt"
printf "target/\ntemp/\n" > "$B/.gitignore"
git -C "$B" add -A
git -C "$B" commit -q -m initial
git -C "$B" remote add origin "$BARE_B"
git -C "$B" push -q origin main
mkdir -p "$B/ai/worktrees" "$B/temp/review-scratch"
STUB_GH_B="$SANDBOX_ROOT/stub-gh-b"
mkdir -p "$STUB_GH_B"
printf '#!/usr/bin/env bash\n' > "$STUB_GH_B/gh"
chmod +x "$STUB_GH_B/gh"
# df reports STUB_DF_AVAIL_KIB as available space when set; otherwise the real df.
printf '#!/usr/bin/env bash\nif [ -n "${STUB_DF_AVAIL_KIB:-}" ]; then printf "Filesystem 1024-blocks Used Available Capacity Mounted\\nstub 1 1 %%s 1%%%% /\\n" "$STUB_DF_AVAIL_KIB"; else exec /bin/df "$@"; fi\n' > "$STUB_GH_B/df"
chmod +x "$STUB_GH_B/df"

# Pushed clean non-live worktree with target/, every mtime aged past the busy window.
mk_b() {  # id
  git -C "$B" branch "fix-$1" main
  git -C "$B" push -q origin "fix-$1"
  git -C "$B" worktree add -q "$B/ai/worktrees/agent-$1" "fix-$1"
  mkdir -p "$B/ai/worktrees/agent-$1/target"
  echo big > "$B/ai/worktrees/agent-$1/target/blob"
}
age_b() {  # path
  find "$1" -exec touch -t 202001010000 {} +
}
run_b() {  # step [args]; sandbox repo B, nothing live, 30-minute busy window
  REAL_LSOF=1 BUSY_MINUTES=30 LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$B" PATH="$STUB_GH_B:$PATH" call "$@" 2>&1
}

mk_b bidle
mk_b bcwd
mk_b bfresh
mk_b blive
mk_b bcmd
git -C "$B" worktree add -q --detach "$B/temp/review-scratch/sidle" main
git -C "$B" worktree add -q --detach "$B/temp/review-scratch/sbusy" main
for d in bidle bcmd bcwd bfresh blive; do age_b "$B/ai/worktrees/agent-$d"; done
age_b "$B/temp/review-scratch/sidle"
age_b "$B/temp/review-scratch/sbusy"
echo fresh > "$B/ai/worktrees/agent-bfresh/target/blob2"
(cd "$B/ai/worktrees/agent-bcwd" && exec sleep 300) &
BUSY_PIDS+=("$!")
(cd "$B/temp/review-scratch/sbusy" && exec sleep 300) &
BUSY_PIDS+=("$!")
bash -c 'sleep 300; : "$0"' "$B/ai/worktrees/agent-bcmd/Cargo.toml" &
BUSY_PIDS+=("$!")
sleep 1

B_OUT=$(REAL_LSOF=1 LIVE_AGENTS="blive" BUSY_MINUTES=30 WORKTREE_HYGIENE_REPO_ROOT="$B" PATH="$STUB_GH_B:$PATH" call step_g_fix_round_worktrees 2>&1 || true)
assert "STEP G removes an idle aged worktree (control: the busy cases below differ only by the busy signal)" \
  "$([ ! -d "$B/ai/worktrees/agent-bidle" ] && echo 1 || echo 0)"
assert "STEP G keeps a worktree with a process cwd inside it and leaves its target/ -- a 'completed' worker's background build must not be pulled away" \
  "$([ -f "$B/ai/worktrees/agent-bcwd/target/blob" ] && echo 1 || echo 0)"
assert "...and logs BUSY loudly" \
  "$(printf '%s\n' "$B_OUT" | drain_grep -q 'BUSY: .*agent-bcwd' && echo 1 || echo 0)"
assert "STEP G keeps a worktree with a file modified in the last 30 minutes and leaves its target/ -- a cargo build may be writing it" \
  "$([ -f "$B/ai/worktrees/agent-bfresh/target/blob" ] && [ -d "$B/ai/worktrees/agent-bfresh" ] && echo 1 || echo 0)"
assert "STEP G keeps a worktree that only a process command line names (cargo test --manifest-path <worktree>/Cargo.toml has its cwd elsewhere) -- cwd and open-file checks alone miss it" \
  "$([ -f "$B/ai/worktrees/agent-bcmd/target/blob" ] && echo 1 || echo 0)"
assert "STEP G keeps a clean live-id worktree untouched (live-id short-circuit) -- the one guard --live-agents exists for" \
  "$([ -f "$B/ai/worktrees/agent-blive/target/blob" ] && echo 1 || echo 0)"
assert "STEP G removes an idle temp/review-scratch worktree" \
  "$([ ! -d "$B/temp/review-scratch/sidle" ] && echo 1 || echo 0)"
assert "STEP G keeps a temp/review-scratch worktree a process is working in -- its dir name never matches a live agent id, so only the busy check protects it" \
  "$([ -d "$B/temp/review-scratch/sbusy" ] && echo 1 || echo 0)"

# Ignored temp/ files are salvaged before removal; research caches and VM disks are not.
mk_b btemp
mkdir -p "$B/ai/worktrees/agent-btemp/temp/e2e-run1" "$B/ai/worktrees/agent-btemp/temp/u7s" "$B/ai/worktrees/agent-btemp/temp/research/up-target"
echo evidence > "$B/ai/worktrees/agent-btemp/temp/e2e-run1/result.txt"
echo cfg > "$B/ai/worktrees/agent-btemp/temp/u7s/kubeconfig"
echo disk > "$B/ai/worktrees/agent-btemp/temp/u7s/diffdisk"
echo cache > "$B/ai/worktrees/agent-btemp/temp/research/up-target/blob"
age_b "$B/ai/worktrees/agent-btemp"
run_b step_g_fix_round_worktrees >/dev/null || true
B_SALV=$(ls -d "$B"/temp/hygiene-salvage/btemp-*-temp 2>/dev/null | sed -n 1p || true)
assert "STEP G copies a removed worktree's ignored temp/ (e2e archives, workdirs) to temp/hygiene-salvage before removing it -- git worktree remove deletes ignored files silently" \
  "$([ ! -d "$B/ai/worktrees/agent-btemp" ] && [ -f "$B_SALV/e2e-run1/result.txt" ] && [ -f "$B_SALV/u7s/kubeconfig" ] && echo 1 || echo 0)"
assert "...but leaves out temp/research caches and VM disk images -- re-fetchable or too large to keep" \
  "$([ -n "$B_SALV" ] && [ ! -e "$B_SALV/research" ] && [ ! -e "$B_SALV/u7s/diffdisk" ] && echo 1 || echo 0)"

# Failed salvage keeps the worktree: block the salvage dir with a plain file.
mk_b bblock
mkdir -p "$B/ai/worktrees/agent-bblock/temp/e2e-run2"
echo evidence > "$B/ai/worktrees/agent-bblock/temp/e2e-run2/result.txt"
age_b "$B/ai/worktrees/agent-bblock"
mv "$B/temp/hygiene-salvage" "$B/temp/hygiene-salvage.real"
: > "$B/temp/hygiene-salvage"
B_RC=0
B_OUT=$(run_b step_g_fix_round_worktrees) || B_RC=$?
assert "STEP G keeps a worktree whose temp/ could not be salvaged and returns 1 -- removing it would destroy the only copy" \
  "$([ -f "$B/ai/worktrees/agent-bblock/temp/e2e-run2/result.txt" ] && [ "$B_RC" -eq 1 ] && printf '%s\n' "$B_OUT" | drain_grep -q 'SALVAGE FAILED' && echo 1 || echo 0)"
rm -f "$B/temp/hygiene-salvage"
mv "$B/temp/hygiene-salvage.real" "$B/temp/hygiene-salvage"

# A salvage copy that would eat into the free-space floor is skipped and keeps the worktree.
mk_b bspace
mkdir -p "$B/ai/worktrees/agent-bspace/temp/e2e-big"
echo evidence > "$B/ai/worktrees/agent-bspace/temp/e2e-big/result.txt"
age_b "$B/ai/worktrees/agent-bspace"
B_RC=0
B_OUT=$(STUB_DF_AVAIL_KIB=52428800 MIN_FREE_GIB=50 run_b step_g_fix_round_worktrees) || B_RC=$?
assert "STEP G keeps a worktree and skips the temp salvage when the copy would newly cross --min-free-gib -- the copy itself must not fill the disk" \
  "$([ -f "$B/ai/worktrees/agent-bspace/temp/e2e-big/result.txt" ] && [ "$B_RC" -eq 1 ] && printf '%s\n' "$B_OUT" | drain_grep -q 'SALVAGE SKIPPED' && ! ls -d "$B"/temp/hygiene-salvage/bspace-* >/dev/null 2>&1 && echo 1 || echo 0)"
age_b "$B/ai/worktrees/agent-bspace"
run_b step_g_fix_round_worktrees >/dev/null || true
assert "...and salvages and removes it once the floor is satisfiable (the keep above was due to free space)" \
  "$([ ! -d "$B/ai/worktrees/agent-bspace" ] && ls -d "$B"/temp/hygiene-salvage/bspace-*-temp >/dev/null 2>&1 && echo 1 || echo 0)"

# Volume already under the floor: reclaiming must still happen.
mk_b blow
mkdir -p "$B/ai/worktrees/agent-blow/temp/e2e-low"
echo evidence > "$B/ai/worktrees/agent-blow/temp/e2e-low/result.txt"
age_b "$B/ai/worktrees/agent-blow"
STUB_DF_AVAIL_KIB=10485760 MIN_FREE_GIB=50 run_b step_g_fix_round_worktrees >/dev/null || true
assert "STEP G still salvages and removes a stale worktree when the volume is already below --min-free-gib -- otherwise checkouts pile up exactly when disk is short" \
  "$([ ! -d "$B/ai/worktrees/agent-blow" ] && ls -d "$B"/temp/hygiene-salvage/blow-*-temp >/dev/null 2>&1 && echo 1 || echo 0)"

mk_b btiny
mkdir -p "$B/ai/worktrees/agent-btiny/temp/e2e-tiny"
echo evidence > "$B/ai/worktrees/agent-btiny/temp/e2e-tiny/result.txt"
age_b "$B/ai/worktrees/agent-btiny"
B_OUT=$(STUB_DF_AVAIL_KIB=524288 MIN_FREE_GIB=50 run_b step_g_fix_round_worktrees) || true
assert "STEP G still refuses a salvage copy that leaves under 1 GiB free even when already below the floor -- the copy must not fill the disk" \
  "$([ -f "$B/ai/worktrees/agent-btiny/temp/e2e-tiny/result.txt" ] && printf '%s\n' "$B_OUT" | drain_grep -q 'SALVAGE SKIPPED' && echo 1 || echo 0)"

# A failed copy leaves no partial destination, and a worktree that turns busy
# during the copy is neither removed nor stripped of target/.
REAL_TAR=$(command -v tar)
STUB_TAR="$SANDBOX_ROOT/stub-tar"
mkdir -p "$STUB_TAR"
printf '#!/usr/bin/env bash\nif [ "$1" = -C ] && [ "$3" = -xf ]; then touch "$2/partial"; cat >/dev/null; exit 1; fi\nexec %s "$@"\n' "$REAL_TAR" > "$STUB_TAR/tar"
chmod +x "$STUB_TAR/tar"
mk_b bpartial
mkdir -p "$B/ai/worktrees/agent-bpartial/temp/e2e-p"
echo evidence > "$B/ai/worktrees/agent-bpartial/temp/e2e-p/result.txt"
age_b "$B/ai/worktrees/agent-bpartial"
B_RC=0
B_OUT=$(PATH="$STUB_TAR:$PATH" run_b step_g_fix_round_worktrees) || B_RC=$?
assert "STEP G removes the partial destination of a failed temp copy and keeps the worktree -- a half copy left in temp/hygiene-salvage looks like a complete archive" \
  "$([ -d "$B/ai/worktrees/agent-bpartial" ] && [ "$B_RC" -eq 1 ] && ! ls -d "$B"/temp/hygiene-salvage/bpartial-* >/dev/null 2>&1 && echo 1 || echo 0)"

mk_b brace
mkdir -p "$B/ai/worktrees/agent-brace/temp/e2e-r"
echo evidence > "$B/ai/worktrees/agent-brace/temp/e2e-r/result.txt"
age_b "$B/ai/worktrees/agent-brace"
printf '#!/usr/bin/env bash\ntouch %s/late-write\nexec %s "$@"\n' "$B/ai/worktrees/agent-brace" "$REAL_TAR" > "$STUB_TAR/tar"
B_OUT=$(PATH="$STUB_TAR:$PATH" run_b step_g_fix_round_worktrees) || true
assert "STEP G re-checks busy right before removal and keeps the worktree and its target/ when something wrote to it during the salvage copy -- the initial busy snapshot is stale by then" \
  "$([ -d "$B/ai/worktrees/agent-brace" ] && [ -f "$B/ai/worktrees/agent-brace/target/blob" ] && printf '%s\n' "$B_OUT" | drain_grep -q 'became busy' && echo 1 || echo 0)"

# A failed patch write must not claim "saved", and an existing patch is never overwritten.
mk_b bdirty
printf 'edit\n' > "$B/ai/worktrees/agent-bdirty/file.txt"
age_b "$B/ai/worktrees/agent-bdirty"
REAL_DATE=$(command -v date)
STUB_DATE="$SANDBOX_ROOT/stub-date"
mkdir -p "$STUB_DATE"
printf '#!/usr/bin/env bash\nif [ "$*" = "-u +%%Y%%m%%dT%%H%%M%%SZ" ]; then echo 20250101T000000Z; else exec %s "$@"; fi\n' "$REAL_DATE" > "$STUB_DATE/date"
chmod +x "$STUB_DATE/date"
PATH="$STUB_DATE:$PATH" run_b step_g_fix_round_worktrees >/dev/null || true
B_PATCH=$(ls "$B"/temp/hygiene-salvage/bdirty-20250101T000000Z-*.patch 2>/dev/null | sed -n 1p || true)
assert "salvage patch name carries a to-the-second UTC stamp and the short HEAD sha" \
  "$([ -n "$B_PATCH" ] && [ -s "$B_PATCH" ] && echo 1 || echo 0)"
echo sentinel > "$B_PATCH"
age_b "$B/ai/worktrees/agent-bdirty"
B_RC=0
B_OUT=$(PATH="$STUB_DATE:$PATH" run_b step_g_fix_round_worktrees) || B_RC=$?
assert "a colliding salvage name is never overwritten, is reported as failed (no 'patch saved' line) and exits 1 -- a clobbered patch is lost work" \
  "$([ "$(cat "$B_PATCH")" = sentinel ] && [ "$B_RC" -eq 1 ] && printf '%s\n' "$B_OUT" | drain_grep -q 'SALVAGE FAILED' && ! printf '%s\n' "$B_OUT" | drain_grep -q 'patch saved' && echo 1 || echo 0)"

# Bundle reuse must verify the bundle; untracked files are salvaged explicitly.
mk_b bbundle
git -C "$B/ai/worktrees/agent-bbundle" -c user.email=t@example.com -c user.name=T commit -q --allow-empty -m unpushed
printf 'scratch\n' > "$B/ai/worktrees/agent-bbundle/untracked.txt"
age_b "$B/ai/worktrees/agent-bbundle"
PATH="$STUB_DATE:$PATH" run_b step_g_fix_round_worktrees >/dev/null || true
B_BUNDLE=$(ls "$B"/temp/hygiene-salvage/bbundle-20250101T000000Z-*.bundle 2>/dev/null | sed -n 1p || true)
B_UNTR=$(ls "$B"/temp/hygiene-salvage/bbundle-20250101T000000Z-*-untracked.tar 2>/dev/null | sed -n 1p || true)
B_UNTR_LIST=$([ -n "$B_UNTR" ] && tar -tf "$B_UNTR" 2>/dev/null || true)
assert "STEP G salvages untracked non-ignored files of a kept worktree into a tar -- the patch only covers tracked files" \
  "$([[ "$B_UNTR_LIST" == *untracked.txt* ]] && echo 1 || echo 0)"
: > "$B_BUNDLE"
rm -f "$B_UNTR"
age_b "$B/ai/worktrees/agent-bbundle"
B_RC=0
B_OUT=$(PATH="$STUB_DATE:$PATH" run_b step_g_fix_round_worktrees) || B_RC=$?
assert "a pre-existing truncated bundle is not accepted as the salvage -- an unverified bundle would let the unpushed commits be lost" \
  "$([ "$B_RC" -eq 1 ] && printf '%s\n' "$B_OUT" | drain_grep -q 'could not write bundle' && ! printf '%s\n' "$B_OUT" | drain_grep -q 'bundle saved' && echo 1 || echo 0)"

# Stale remote refs: a failed fetch must remove nothing.
mk_b bstale
age_b "$B/ai/worktrees/agent-bstale"
git -C "$B" remote set-url origin "$SANDBOX_ROOT/no-such-origin.git"
B_OUT=$(run_b step_g_fix_round_worktrees || true)
assert "STEP G removes nothing and warns when 'git fetch --prune origin' fails -- stale remote refs can call a commit pushed after the remote deleted it" \
  "$([ -d "$B/ai/worktrees/agent-bstale" ] && printf '%s\n' "$B_OUT" | drain_grep -q 'fetch --prune origin failed' && echo 1 || echo 0)"
age_b "$B/ai/worktrees/agent-bstale"
git -C "$B" remote set-url origin "$BARE_B"
run_b step_g_fix_round_worktrees >/dev/null || true
assert "...and removes it again once the fetch works (the keep above was due to the fetch, not the worktree)" \
  "$([ ! -d "$B/ai/worktrees/agent-bstale" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 13. Free-space exit bit.
# ---------------------------------------------------------------------------
FS_RC=0
MIN_FREE_GIB=999999999 WORKTREE_HYGIENE_REPO_ROOT="$W" call step_free_space >/dev/null 2>&1 || FS_RC=$?
assert "free space below the threshold returns the distinct low-disk bit (8) -- ENOSPC took the whole machine down unnoticed" \
  "$([ "$FS_RC" -eq 8 ] && echo 1 || echo 0)"
FS_RC=0
MIN_FREE_GIB=0 WORKTREE_HYGIENE_REPO_ROOT="$W" call step_free_space >/dev/null 2>&1 || FS_RC=$?
assert "free space above the threshold returns 0 -- a spurious bit on every tick trains the mayor to ignore it" \
  "$([ "$FS_RC" -eq 0 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 14. Archive verifies the tag landed on origin before the branch goes. An
#     origin that hides refs/tags/archive from ls-remote while accepting the
#     push stands in for a push that did not land.
# ---------------------------------------------------------------------------
BARE_V="$SANDBOX_ROOT/origin-v.git"
git init -q --bare "$BARE_V"
git -C "$BARE_V" config uploadpack.hideRefs refs/tags/archive
V="$SANDBOX_ROOT/archive-verify-repo"
new_sandbox "$V"
printf 'x\n' > "$V/file.txt"
git -C "$V" add -A
git -C "$V" commit -q -m initial
git -C "$V" remote add origin "$BARE_V"
git -C "$V" push -q origin main
git -C "$V" checkout -q -b worker/agent-vfind main
mkdir -p "$V/ai/findings"
printf 'Bead: %s\n' "mayo""r-v1" > "$V/ai/findings/f.md"
git -C "$V" add ai/findings
git -C "$V" commit -q -m findings
git -C "$V" push -q origin worker/agent-vfind
git -C "$V" checkout -q main
git -C "$V" branch -D worker/agent-vfind >/dev/null
V_OUT=$(LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$V" call step_f_orphaned_origin_branches 2>&1 || true)
assert "STEP F keeps the origin branch when the archive tag is not visible on origin after the push -- deleting it would destroy the only copy of the findings" \
  "$(git -C "$V" ls-remote --exit-code origin refs/heads/worker/agent-vfind >/dev/null 2>&1 && echo 1 || echo 0)"
assert "...and warns that the tag is not on origin" \
  "$(printf '%s\n' "$V_OUT" | drain_grep -q 'is not on origin after push' && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# STEP M -- orphaned sleeps pinning non-live worktrees. Real sleeps with real
# cwds; only `ps` is stubbed so a test process can present as ppid 1.
# ---------------------------------------------------------------------------
M="$SANDBOX_ROOT/m"
M_BIN="$SANDBOX_ROOT/psbin"
mkdir -p "$M/ai/worktrees/agent-mdead/sub" "$M/ai/worktrees/agent-mlive" "$M/elsewhere" "$M_BIN"
M_PIDS=()
spawn_m() { (cd "$1" && exec sleep 300) & M_PIDS+=("$!"); BUSY_PIDS+=("$!"); }
spawn_m "$M/ai/worktrees/agent-mdead/sub"; P_DEAD=$!
spawn_m "$M/ai/worktrees/agent-mlive"; P_LIVE=$!
spawn_m "$M/ai/worktrees/agent-mdead"; P_CHILD=$!
spawn_m "$M/ai/worktrees/agent-mdead"; P_LIMA=$!
spawn_m "$M/elsewhere"; P_ELSE=$!
spawn_m "$M/ai/worktrees/agent-mdead"; P_OTHER=$!
printf '#!/usr/bin/env bash\ncat "%s/ps.out"\n' "$SANDBOX_ROOT" > "$M_BIN/ps"
chmod +x "$M_BIN/ps"
cat > "$SANDBOX_ROOT/ps.out" <<PS
$P_DEAD 1 sleep 3300
$P_LIVE 1 sleep 3300
$P_CHILD 4242 sleep 3300
$P_LIMA 1 /opt/homebrew/bin/limactl usernet -p /x/y.pid
$P_ELSE 1 sleep 3300
$P_OTHER 1 sleep 3300 --extra
PS
sleep 1
M_OUT=$(LIVE_AGENTS="mlive" WORKTREE_HYGIENE_REPO_ROOT="$M" PATH="$M_BIN:$PATH" call step_m_orphaned_worktree_sleeps 2>&1 || true)
sleep 0.3
alive() { if kill -0 "$1" 2>/dev/null; then echo 1; else echo 0; fi; }
assert "STEP M kills an orphaned sleep whose cwd (even a subdirectory) is a non-live worktree -- it pins the worktree BUSY forever" \
  "$([ "$(alive "$P_DEAD")" = 0 ] && echo 1 || echo 0)"
assert "...and logs the kill" \
  "$(printf '%s\n' "$M_OUT" | drain_grep -q "STEP M: killing.*pid=$P_DEAD" && echo 1 || echo 0)"
assert "STEP M keeps an orphaned sleep in a live-agent worktree -- the live worker may own it" \
  "$(alive "$P_LIVE")"
assert "STEP M keeps a sleep that still has a parent (ppid != 1) -- a running worker's own wait" \
  "$(alive "$P_CHILD")"
assert "STEP M keeps limactl usernet even with cwd in a worktree -- killing it breaks VM networking" \
  "$(alive "$P_LIMA")"
assert "STEP M keeps a ppid-1 sleep outside ai/worktrees -- not ours to reap" \
  "$(alive "$P_ELSE")"
assert "STEP M keeps a ppid-1 command that is not exactly 'sleep <N>'" \
  "$(alive "$P_OTHER")"
kill "${M_PIDS[@]}" 2>/dev/null || true

# Edge fixtures: each runs the step against one ps line for a fresh sleep.
m_run() {  # <repo-root-as-passed> <live-agents> <cwd> -> sets MP (pid) and M_RC; ps shows it as ppid 1
  local root="$1" live="$2" cwd="$3"
  mkdir -p "$cwd"
  spawn_m "$cwd"; MP=$!
  printf '%s 1 sleep 3300\n' "$MP" > "$SANDBOX_ROOT/ps.out"
  sleep 0.5
  M_RC=0
  M_OUT=$(LIVE_AGENTS="$live" WORKTREE_HYGIENE_REPO_ROOT="$root" PATH="$M_BIN:$PATH" call step_m_orphaned_worktree_sleeps 2>&1) || M_RC=$?
  sleep 0.3
}
m_run "$M" "" "$M/ai/worktrees/agent-mspace/dir with space"
assert "STEP M reaps a sleep whose worktree path contains a space -- an unquoted path would skip it and leave the worktree BUSY" \
  "$([ "$(alive "$MP")" = 0 ] && echo 1 || echo 0)"
ln -sfn "$M" "$SANDBOX_ROOT/m-link"
m_run "$SANDBOX_ROOT/m-link" "" "$M/ai/worktrees/agent-mlink"
assert "STEP M reaps when the repo root is passed as a symlink -- lsof reports the real cwd, so an unresolved root would never match" \
  "$([ "$(alive "$MP")" = 0 ] && echo 1 || echo 0)"
m_run "$M" "" "$M/ai/worktrees/agent-mnolive"
assert "STEP M reaps under --no-live-workers (empty live set) -- no worker can own the sleep" \
  "$([ "$(alive "$MP")" = 0 ] && echo 1 || echo 0)"
m_run "$M" "mlive" "$M/ai/worktrees/agent-"
assert "STEP M keeps a sleep whose cwd is 'agent-' with an empty id -- an empty id can't be proven non-live" \
  "$(alive "$MP")"
kill "$MP" 2>/dev/null || true
(cd "$M/ai/worktrees/agent-mdead" && trap '' TERM && exec sleep 300) & M_FAIL_PID=$!
BUSY_PIDS+=("$M_FAIL_PID")
printf '%s 1 sleep 3300\n' "$M_FAIL_PID" > "$SANDBOX_ROOT/ps.out"
sleep 0.5
M_RC=0
M_OUT=$(LIVE_AGENTS="" WORKTREE_HYGIENE_REPO_ROOT="$M" PATH="$M_BIN:$PATH" call step_m_orphaned_worktree_sleeps 2>&1) || M_RC=$?
assert "STEP M exits non-zero and reports kill-FAILED when the sleep survives the kill -- a silent failure would hide the pinned worktree" \
  "$([ "$M_RC" = 1 ] && printf '%s\n' "$M_OUT" | drain_grep -q 'kill-FAILED' && echo 1 || echo 0)"
kill -KILL "$M_FAIL_PID" 2>/dev/null || true

# ---------------------------------------------------------------------------
# STEP N -- review-queue log pruning. The log dir is never rotated otherwise
# (thousands of files); decisions.tsv is what the dispatch hook and its test read.
# ---------------------------------------------------------------------------
N_ROOT="$SANDBOX_ROOT/step-n"
N_LOG="$N_ROOT/.claude/review-queue/log"
mkdir -p "$N_LOG"
for f in old1.jsonl old2.jsonl new.jsonl decisions.tsv decisions.tsv.1 old.txt; do : > "$N_LOG/$f"; done
touch -t 202001010000 "$N_LOG/old1.jsonl" "$N_LOG/old2.jsonl" "$N_LOG/decisions.tsv" "$N_LOG/decisions.tsv.1" "$N_LOG/old.txt"
WORKTREE_HYGIENE_REPO_ROOT="$N_ROOT" DRY_RUN=1 call step_n_prune_review_logs >/dev/null 2>&1
assert "STEP N: dry-run deletes nothing -- a hygiene dry run must stay read-only" \
  "$([ -f "$N_LOG/old1.jsonl" ] && echo 1 || echo 0)"
WORKTREE_HYGIENE_REPO_ROOT="$N_ROOT" call step_n_prune_review_logs >/dev/null 2>&1
assert "STEP N: old jsonl dumps are deleted -- otherwise the log dir grows without bound" \
  "$([ ! -e "$N_LOG/old1.jsonl" ] && [ ! -e "$N_LOG/old2.jsonl" ] && echo 1 || echo 0)"
assert "STEP N: recent jsonl dumps survive -- they are the debugging window" \
  "$([ -f "$N_LOG/new.jsonl" ] && echo 1 || echo 0)"
assert "STEP N: decisions.tsv and its rotation survive however old -- the dispatch audit trail" \
  "$([ -f "$N_LOG/decisions.tsv" ] && [ -f "$N_LOG/decisions.tsv.1" ] && [ -f "$N_LOG/old.txt" ] && echo 1 || echo 0)"
N_RC=0
WORKTREE_HYGIENE_REPO_ROOT="$SANDBOX_ROOT/step-n-absent" call step_n_prune_review_logs >/dev/null 2>&1 || N_RC=$?
assert "STEP N: a missing log dir is a no-op, not an error -- fresh checkouts have none" \
  "$([ "$N_RC" = 0 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
if [ "$FAIL" -gt 0 ]; then
  exit 1
fi
