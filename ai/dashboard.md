---
updated: 2026-12-02T10:05 JST
---
# Dashboard — session 2026-12-02 LIVE, main `2ae7113f`
**Stance:** alpha (no compat); correctness > security > perf > features; upstream **1.37.3**; merge queue on green, never `--admin`; security/API PRs drafted for operator.
**Resume:** paste `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd show mayor-x3pt9`.

## 🎯 Operator first
- **12-18:** chrono audit ignores expire (`m4t4x`; renew). **12-29:** pkgs.k8s.io key expires (`vs7af`).
- Awaiting decisions: `ffgal` `fgxnm` `lewl1.4` `31bz8` `5b58c` `yq84v` `p5zdv` `44jyu` `b6c59.9` `l99tl`.

## ▶ In flight
- **install.sh cluster** `0yedy`→`i9qt1`→`xdw6u.13` on `lima-node-4`; draft PR expected. Decision: unsigned gate tarballs use `--tarball`.
- **DaemonSet** `x3pt9.12`, PR #2399, on `lima-node-2`+`-3`; review held until conformance evidence returns.
- Held (collide with DaemonSet): `x3pt9.10` `3l1se` `oyjd6.9`. `lima-node-5` unusable (`fb1r4`).
- Verify-then-close: `478b6` `n6njd`; dupes `0k4i8`/`fb1r4`, `8k4pl`/`2y2xz`.

## ⏭ KCM Phase 3
Done: RS/RC, Deployment, CronJob. Now DaemonSet; next StatefulSet, Job. Ship gate `rq5k7`.

## ✅ merged this session (4)
- #2392 CRD validation · #2393 cert/authn hardening (both operator-approved) · #2381 install.sh hygiene · #2398 KCM test flake (`1elte`; follow-up `au405`). #2396 Renovate is queued.

<!-- BEGIN AUTO: open-prs -->
- #2399 feat(kcm): port daemonset controller (mayor-x3pt9.12) (`worker/agent-aef589be6b258e4ac`, BLOCKED)
- #2397 chore(beads): session snapshot 2026-12-01 #2 (KCM Phase 3: RS/RC, Deployment, CronJob landed; 15 PRs merged) (`session-snapshot-2026-12-01-2`, BLOCKED)
- #2396 chore(deps): update taiki-e/install-action action to v2.90.12 (`renovate/taiki-e-install-action-2.x`, CLEAN)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-aef589be6b258e4ac` (`worker/agent-aef589be6b258e4ac`)
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-02T00:51:08Z (last tick) — Branch `main` @ `2ae7113f`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
