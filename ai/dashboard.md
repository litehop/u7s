---
updated: 2026-12-09T09:23 JST
---
# Dashboard — 2026-12-09
**Stance:** alpha; correctness > security > perf > features; match upstream unless a recorded reason; pre-existing is no mitigation; queue on green, never `--admin`; to operator: upstream divergences, security, and changes to how components fit together (upstream-parity API changes merge on green); conformance-pinned files: only loosening a target needs the operator; guard-loosening-check stays non-required.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd recall mayor-session-lessons-2026-12-08-evening`.

## 🎯 Operator
- **HPA v1↔v2 under matchPolicy Equivalent (`ih860` item 2, reviewer MED, pre-existing):** a VAP or webhook on `autoscaling/v1` HPAs is bypassed by a v2 write, because u7s has no HPA conversion. Build HPA v1↔v2 conversion (recommended), or accept and document the gap?
- **Bead snapshot:** #2553 was closed unmerged. The local `.beads/issues.jsonl` (+ dashboard) is uncommitted and ahead of main. Should I open a fresh snapshot PR, or are you handling it?
- FYI: since #2539, upgrading turns the 12 trimmed KCM controllers off; `install.sh --enable-controller <name>` turns them back on.

## In flight
- None yet. Next up: P1 VERIFY `cub9w` (nullable CR nulls lost in storage? needs a VM) · P2 `xd8rd` (KCM VAC deleted while referenced: possible informer race).
- Partial beads still open: `3eeuy`, `vjlow`/`v1ww2`, `hx868`. Follow-ons: `cifv9`, `t3cl6`, `rzjet`, `l9ji5`, `hnju9`, `8e932`, `5q540`, `krx7h`; cel_runtime `yw312`/`lc737`. Needs operator: `qap3i.59` (security, LOW).
- Fleet: 6 slots stopped and ready. Owed: confirm the live head-moved refusal on first occurrence (`9cdfz`).

## ✅ Merged this session
None yet. (Previous session: 28 PRs, #2528–#2552.)

<!-- BEGIN AUTO: open-prs -->
None open.
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
None (no active worker worktrees).
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
tick 15m (b07e5c09) · hygiene 60m :43 (28d1b9b1) · reread 60m :13 (cff947f6)
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
<!-- END AUTO: review-queue -->
