---
updated: 2026-12-10T09:25 JST
---
# Dashboard — 2026-12-10
**Stance:** alpha; correctness > security > perf > features; match upstream unless a significant security/perf gain keeps API compat (`operator-match-upstream-default-divergence-bar`); test timeouts minimal and measured (`upstream-test-timeouts-are-ceilings-not-targets`); pre-existing is no mitigation; queue on green, never `--admin`; to operator: upstream divergences, security, component-fit changes. HPA and the KCM port come first.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd recall mayor-session-lessons-2026-12-09-evening`.

## 🎯 Operator
- Nothing waiting.

## Next (in order)
- `4hg91` **P1**: konnectivity tunnel proxy hang (~0.2-1%/iter under load); `send_request` (proxy.rs ~3374) never returns after the backend replied — production code. Next steps in bd notes; gdb fails on aarch64 Lima, use lldb or x86_64 `lima-workload`.
- `gwg5v` (blocks `x65t2.33` HPA port): checkpoint `9a51d771` on `worker/agent-a66fb7edfd9636fb4`, no PR. Lowering procs is OK; the 45-60 min watchdog is not — raise only by each spec's inherent upstream wait, then record the Go-KCM HPA baseline.
- Follow-ons: `z7yaa`, `lr7m4`, `ypbvb`, `phxr2`, `3rjou`, `uotjl`, `pdfh3`, `89mdg`, `yf1ds`, `lwrjq`; `rq5k7.11` blocked on politeia. KCM ship gate: `36orq.11`.

## ✅ Merged last session (#2573-#2590)
- Hub codec / SSA across versions (#2576, #2577, #2586, #2588); quota (#2584, #2589); KCM (#2574, #2578, #2582); proxy test bounds (#2583, #2587, #2590); tooling (#2573, #2581).

<!-- BEGIN AUTO: open-prs -->
- #2591 chore: bead snapshot and dashboard at session handoff (2026-12-10) (`mayor/handoff-2026-12-10`, BLOCKED)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a66fb7edfd9636fb4` (`worker/agent-a66fb7edfd9636fb4`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-adc96122c0316e372` (`worker/agent-adc96122c0316e372`)
- `/Users/balint.erdos/litehop/u7s/temp/review-scratch/handoff-2026-12-10` (`?`)
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-10T00:23:47Z (last tick) — Branch `main` @ `12f15147`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
