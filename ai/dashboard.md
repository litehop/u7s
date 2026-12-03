---
updated: 2026-12-03T15:25 JST
---
# Dashboard — session closed 2026-12-03, main `a798a1a3`
**Stance:** alpha (no compat); correctness > security > perf > features; upstream **1.37.3**; merge queue on green, never `--admin`; security/API PRs drafted for operator.
**Resume:** paste `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd show mayor-a3y76 mayor-x65t2`.

## 🎯 Operator first
- **Tag politeia v0.5.0** on politeia main `16b8060f` (bump #41 merged; operator owns politeia tags — memory `politeia-release-operator-tags`).

## ▶ Next session, first
- **#2449** (`a3y76`+`chjia`, draft, DIRTY vs main): after the tag — merge main, re-pin `crates/kcm/Cargo.toml` politeia to `tag = "v0.5.0"`, re-run gates, un-draft. Reviewed LGTM ×2; VM gate PASS (1 conn, reconnect OK). Then bump apiserver/scheduler/migrate off politeia v0.4.0.
- Unblocked by #2449: `rq5k7.6` (burst re-measure, P3), GC port `x65t2.8` (upstream per-GVR metadata informers; measure cache + LIST first).
- Phase 4 next: `x65t2.5` resourcequota (disruption PR2 landed).
- P1: `0wvbv` hygiene salvage size bound (+ review notes on bead).

## Queue
`87kue` `n459w` `36hiq` `2h7kd` `5unnn` `1qug1` `aq6ho` `992oo` `uc7i5` `50c05` `3vwxm` `ve5su` `gizwy` `830eh` `sxkij`; `rq5k7.5` needs operator design. ⚠ `lima-node-4` rootfs read-only.

## ✅ this session
- Merged #2429–#2456 (KCM audits' HIGHs, disruption port, strict request metadata, THP off, CI profile, hygiene rewrite, hook-owned dashboard timestamps) + politeia #40/#41.
- Decided: GC follows upstream per-GVR informers (#2435 closed, D2 revised); LTO gate = snapshot/rc + workflow_dispatch promotion (`b6c59.1`, follow-on `50c05`); operator tags politeia.

<!-- BEGIN AUTO: open-prs -->
- #2457 chore: bead snapshot and dashboard at session close (2026-12-03) (`chore/bead-snapshot-2026-12-03b`, BLOCKED)
- #2449 feat(kcm): shared HTTP/2 connection via politeia; metadata-only informer mode (`worker/agent-a5a7d8bcec8cd8e43`, DIRTY)
- #2422 fix(apiserver): stream proxied request bodies with bounded memory (mayor-qap3i.41) (`worker/agent-aafa50190c6ca09fc`, CLEAN)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a5a7d8bcec8cd8e43` (`worker/agent-a5a7d8bcec8cd8e43`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-ac7d8caaa931e2818` (`worker/agent-ac7d8caaa931e2818`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-aecffe3c496423599` (`worker/agent-aecffe3c496423599`)
- `/Users/balint.erdos/litehop/u7s/temp/review-scratch/snapshot-1203b` (`chore/bead-snapshot-2026-12-03b`)
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-03T06:24:26Z (last tick) — Branch `main` @ `a798a1a3`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
