---
as_of: 2026-11-30
kind: operational-lessons
---

# Mayor and worker operational lessons

- Long VM runs: workers wait by launching with `run_in_background` and ending
  their turn. If a worker hands back "blocked on waiting", SendMessage-resume
  it; do not redispatch, because its stack is live.
- Pipe `run-all.sh` output through `tee`. The `Namespace "sonobuoy" has been
  deleted` line is console-only and is not in the archive.
- Never run bare `reset.sh`: it deletes the VM. A deleted slot VM
  re-provisions on a plain `run-all.sh --stack-only` (clone from lima-golden)
  with no `--reset`.
- Reviewers' upstream-parity claims must cite fetched upstream source; on
  2026-11-30 a from-memory restartPolicy claim was wrong.
- "completed" in ListAgents with background work pending is not done; pass it
  to `--live-agents`.
- A late SubagentStop can leave stale review-queue entries for an
  already-reviewed head; remove them if the head has not changed.
- politeia (sibling repo) owns `HyperApiClient`. The operator merges and tags
  it; pins move via one u7s PR across all crates.
