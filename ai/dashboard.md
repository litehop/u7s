---
updated: 2026-12-10T00:47 JST
---
# Dashboard — 2026-12-10 (handoff)
**Stance:** alpha; correctness > security > perf > features; match upstream, diverging only for a significant security or perf gain that keeps API compatibility; test timeouts at the minimum feasible, sized from measurement (memory `upstream-test-timeouts-are-ceilings-not-targets`); pre-existing is no mitigation; queue on green, never `--admin`; to operator: upstream divergences, security, and changes to how components fit together. Small follow-up beads may fill spare capacity, but HPA and the KCM port come first.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd recall mayor-session-lessons-2026-12-09-evening`.

## 🎯 Operator
- Nothing is waiting on the operator.

## Decisions (details in bead notes and PR bodies)
- Match upstream unless there's a significant security/perf gain with API compat (`operator-match-upstream-default-divergence-bar`).
- Test timeouts: minimum feasible, sized from measurement, slimmed once runs stabilize; a long run is a bug unless the wait is what's under test.
- KCM uses per-controller service accounts (already shipped by `x65t2.36`; `rq5k7.5` closed as a duplicate).

## Next (in order)
- `gwg5v` (blocks `x65t2.33`, the HPA controller port): [Feature:HPA] can't complete. procs=16 over-commits the 8-vCPU node, and the 10-min watchdog kills [Slow] HPA specs. Checkpoint commit `9a51d771` (branch `worker/agent-a66fb7edfd9636fb4`, no PR) lowers procs (OK) but raises the watchdog to 45-60 min. **Do not merge as is**: first list each spec's inherent wait from upstream source (e.g. the 5-min downscale stabilization), raise only by that, and treat anything more as a bug. Then record the Go-KCM HPA baseline.
- `4hg91` (**P1**, do this first): an intermittent hang in the konnectivity tunnel proxy, reproduced on Linux at ~0.2-1% per iteration under load. `sender.send_request` (proxy.rs ~3374, hyper over tokio-rustls) never returns after the backend has received the full body and replied, which looks like a lost wakeup in PRODUCTION code. A real streamed upload through the tunnel can hang. The bd note has next steps; gdb fails on aarch64 Lima, so use lldb or the x86_64 `lima-workload`.
- #2590 (`jzy1z` follow-up, LGTM): 10 s large-body bound. Queues on green.
- Follow-ons: `z7yaa` (SSA v2-to-v1 dropped-default prune), `lr7m4`, `ypbvb` (PVC /status quota), `phxr2` (shrink the remaining 60 s proxy bounds), `3rjou`, `uotjl`, `pdfh3`, `89mdg`, `yf1ds`, `lwrjq`. `rq5k7.11` is blocked on politeia exposing headers.
- KCM ship gate: 2-node conformance + delta audits, `36orq.11`.

## ✅ This session (18 PRs, #2573-#2589)
- HPA/hub codec: #2576 `w2igc` SSA managedFields across versions, a faithful structured-merge-diff port (3 rounds); #2577/#2586 watch ERROR / silent close as upstream; #2588 hub writes restamp, corrupt rows 500.
- Quota: #2584 scopes immutable plus VolumeAttributesClass PVC quota; #2589 PVC storage quota on create/resize; #2580 KCM resourcequota verified not-a-gap.
- KCM: #2574 ApiClient no Deref; #2578 CSR guard tests; #2582 SA-credentials flag-off.
- Test reliability: #2583/#2587 proxy hangs bounded (`ituxr`, found via macOS `sample`); #2579 small follow-ups; #2575/#2585 workspace doctests.
- Tooling: #2581 tick survives already-merged; #2573 release-gate Lima neutral cwd.

<!-- BEGIN AUTO: open-prs -->
- #2590 test(apiserver): bound the large-body proxy test at 10 s from measured timings (mayor-jzy1z) (`worker/agent-a4ae6fe9caaeabcf6`, BLOCKED)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a4ae6fe9caaeabcf6` (`worker/agent-a4ae6fe9caaeabcf6`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a66fb7edfd9636fb4` (`worker/agent-a66fb7edfd9636fb4`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-adc96122c0316e372` (`worker/agent-adc96122c0316e372`)
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-09T15:42:39Z (last tick) — Branch `main` @ `44c45fa5`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
