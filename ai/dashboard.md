---
updated: 2026-12-01T14:50 JST
---
# Dashboard — session 2026-12-01 CLOSED, main `c97b476e`
**Stance:** alpha (no compat); correctness > security > perf > features; upstream **1.37.3**; merge queue on green, never `--admin`; security/API PRs drafted for operator.
**Resume:** paste `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd show mayor-x3pt9 mayor-rq5k7`.

## 🎯 Next session, operator first
- **Focus: KCM Phase 3** (epic `mayor-x3pt9`), implement + optimize thoroughly.
- **Deadline 12-18:** `chrono`/`chrono-tz` audit ignores expire — renew, or land `m4t4x` once `cel` drops chrono.

## ⏭ KCM Phase 3, in order
1. Done: PR0 #2377 — Pod cache 708 B/pod (was 2355), budget N = 896.
2. Next: ReplicaSet + ReplicationController, then Deployment, CronJob, DaemonSet, StatefulSet, Job. Each PR extends the bytes/pod fixture and re-measures.
3. Decisions D1-D6 in `x3pt9` notes (CronJob = `jiff` + `croner`; informers like upstream; no Go-revision compat). Design: tag `archive/mayor-x3pt9.1-findings`.
- **Ship gate** `mayor-rq5k7`: measured benefit + full 2-node conformance + security, perf and code-quality audits.

## 🧰 Small, ready
- Hygiene cluster, one PR: `h6wpp` (P3, STEP A can kill live-worker processes) · `cjj58` · `ak8e4` · `gk4z2` (kcm tests leak apiserver children).
- `b7hxg` · `6dw0q` · `mnayl`. Parked: apiserver `bbgr6` `rfc2m` `h629u` `rnr5q`.

## ✅ merged 2026-12-01 (15 PRs)
- **KCM:** #2363 #2365 #2366 #2368 · #2369 2-node baseline, Go = Rust · #2370 + #2374 Rust KCM in required `e2e-focus` · #2373 + #2375 docs · #2377 PR0. Epic `36orq` closed.
- **apiserver:** #2367 list pagination · #2372 kubelet watch cap 128.
- **Tooling/deps:** #2376 · #2371 · #2364.

<!-- BEGIN AUTO: open-prs -->
None open.
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
None (no active worker worktrees).
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-01T05:40:31Z (last tick) — Branch `main` @ `c97b476e`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
