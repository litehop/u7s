---
updated: 2026-12-03T14:55 JST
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
`87kue` disruption comparator audit · `n459w` deletion-order test tightening · `36hiq` decode-class leftovers (SSA apply rv, finalize) · `2h7kd` timestamp-guard regex · `5unnn` CR scale test · `1qug1` · `aq6ho` · `992oo` · `uc7i5` · `50c05` release gate/promotion · `3vwxm` · `ve5su` · `gizwy` · `830eh` · `rq5k7.5` per-controller KCM identity (needs operator design) · `sxkij`. ⚠ `lima-node-4` rootfs read-only — rebuild before reuse.

## ✅ this session
- Merged: #2429 · #2437 unyank pin-project-lite · #2438 informer death fatal · #2439 STS OOM (HIGH) · #2440/#2448 eviction canIgnorePDB + RV retry · #2441 NUL ownerRef · #2442/#2451 THP off all binaries · #2443/#2452/#2454 strict request metadata (class closed) · #2444 CI profile (e2e −20%, PKI −37%) · #2445/#2450 kcm test determinism + harness · #2446 hygiene rewrite · #2447 KCM refactor · #2453 disruption port · #2455 scale-down crash loop (was on main) · #2456 dashboard timestamps hook-owned · politeia #40/#41
- Decided: GC follows upstream per-GVR informers (#2435 closed, D2 revised); LTO gate = snapshot/rc + workflow_dispatch promotion (`b6c59.1`, follow-on `50c05`); operator tags politeia.

<!-- BEGIN AUTO: open-prs -->
- #2449 feat(kcm): shared HTTP/2 connection via politeia; metadata-only informer mode (`worker/agent-a5a7d8bcec8cd8e43`, DIRTY)
- #2422 fix(apiserver): stream proxied request bodies with bounded memory (mayor-qap3i.41) (`worker/agent-aafa50190c6ca09fc`, CLEAN)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a5a7d8bcec8cd8e43` (`worker/agent-a5a7d8bcec8cd8e43`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-ac7d8caaa931e2818` (`worker/agent-ac7d8caaa931e2818`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-aecffe3c496423599` (`worker/agent-aecffe3c496423599`)
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-03T05:54:30Z (last tick) — Branch `main` @ `a798a1a3`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
