---
updated: 2026-12-02T13:40 JST
---
# Dashboard — session 2026-12-02 CLOSED, main `9de8907a`
**Stance:** alpha (no compat); correctness > security > perf > features; upstream **1.37.3**; merge queue on green, never `--admin`; security/API PRs drafted for operator.
**Resume:** paste `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd show mayor-b6c59 mayor-x3pt9`.

## 🎯 Operator first
- **Merge on restart:** #2404 and #2407 are reviewed, green, and operator-OK; the classifier blocked undraft+queue. `gh pr ready N && gh pr merge N`.
- **Open:** the `v*` tags are protected, so the mayor proposes a pre-release LTO memory gate on `vX.Y.Z-rc.N` (a new tag per retry). Detail in `b6c59.1`.
- **12-18:** chrono audit ignores expire (`m4t4x`). **12-29:** pkgs.k8s.io key expires (`vs7af`).
- Decisions: `ffgal` `fgxnm` `lewl1.4` `31bz8` `5b58c` `yq84v` `p5zdv` `44jyu` `b6c59.9` `l99tl`.

## ▶ In flight
- **#2408** bot 422 fix merged (`z9zy3` closed).
- **CI `b6c59`:** #2403 merged. #2406 merged. Next: `.1` CI profile + `.8` PKI build reuse.
- **#2407 Job port** (`x3pt9.14`): re-reviewed APPROVE incl. apiserver default fix; merge on restart. Next: StatefulSet.
- **#2404** pod grace-0: reviewed, green; merge on restart.
- **#2405** install.sh (security, draft): fix round 2 pushed @7e92c777 → needs critical re-review, then operator approval.
- Held: `x3pt9.10` `3l1se` `oyjd6.9` `lxvxm`; `lima-node-5` down.

## ✅ merged this session (12)
#2399 DaemonSet · #2392 · #2393 · #2381 · #2398 · deps · #2401 snapshot · #2402 port race · #2403 cache GC · #2406 flakes · #2408 bot 422.

<!-- BEGIN AUTO: open-prs -->
- #2407 feat(kcm): port job controller (mayor-x3pt9.14) (`worker/agent-a827f4f29d4d26024`, DIRTY)
- #2405 fix(install): worker CA refresh, write_private failure tests, --tarball for unsigned gate tarballs (mayor-0yedy, mayor-i9qt1, mayor-xdw6u.13) (`worker/agent-a66c471c797d37196`, BLOCKED)
- #2404 fix(apiserver): delete unscheduled pods with grace 0 like upstream (mayor-x3pt9.13) (`worker/agent-a8748166239f644c2`, CLEAN)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a054ac5e0adb76a9d` (`fix-2404b`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a36f5f0a44a5c4b36` (`fix-2406`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a38db9c9185b46d5e` (`fix-2407`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a66c471c797d37196` (`worker/agent-a66c471c797d37196`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a827f4f29d4d26024` (`worker/agent-a827f4f29d4d26024`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a8748166239f644c2` (`worker/agent-a8748166239f644c2`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-acafae73d74086745` (`fix-2405`)
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-02T04:06:04Z (last tick) — Branch `main` @ `9de8907a`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
3 pending review-queue entries.
<!-- END AUTO: review-queue -->
