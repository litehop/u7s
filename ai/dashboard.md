---
updated: 2026-12-12T03:26 JST
---
# Dashboard — 2026-12-12 (handoff snapshot)
**Stance:** alpha; correctness > security > perf > features; match upstream unless a significant security/perf gain keeps API compat; timeouts minimal and measured; pre-existing is no mitigation; queue on green, never `--admin`; to operator: divergences, security, component-fit changes. HPA and the KCM port first.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd recall mayor-session-lessons-2026-12-11` (and `-2026-12-10b`), `hold-pr-by-draft-mayor-tick-auto-enqueues`, `field-error-values-print-json-first-like-errorbody`, `ssa-expectations-require-real-apiserver-oracle-run`.

## 🎯 Operator
- Decide `5eqi2`: CHANGELOG `[Unreleased]` conflicts make every merge DIRTY the rest of the queue (fragments / union driver / write at release). Changes the release flow.
- Decided: Rust KCM ships "properly, soon, not rushed": :10257 parity, port CSR cleaner, PCR cleaner, VAP status, resourceclaim, CTB publisher; delta audits not full re-runs; releases by tag push only (`--verify-tag`); `lei79` deferred; Breaking = "worked in v0.5.0, now fails or acts differently".

## ▶ Queued at handoff (approved, auto-merge on green)
- #2660 `n7uz3` PV/PVC/VolumeAttachment validation. #2665 `rq5k7.17` KCM :10257 serving. #2666 `2jqrs`+`smnpk`+`x9q7l` Service status subresource (supersedes closed #2663).
- If one goes DIRTY: worker merges main (keep every `[Unreleased]` entry, one heading per section), then haiku merge-only review on the new head, then the tick re-queues.

## Next
- **Rust KCM switch** (#2657 `rq5k7.13`, DRAFT on purpose). Remaining blockers: `rq5k7.20` VAP status (k3s oracle for typeChecking text first), `rq5k7.21` resourceclaim. Then #2657: merge main, add the #2665 flags (`--bind-address=127.0.0.1 --authentication-kubeconfig --authorization-kubeconfig`), add controller names for .18/.19/.22, re-review; then delta audits `rq5k7.14`/`.15`/`.16` + full 2-node conformance. Follow-ons: `jdxx6` metric gaps, `rq5k7.23` cleaner black-box test, `vdxcj` stale Go-KCM tooling.
- **SSA** (oracle `ai/findings/2026-12-11-mayor-lzetu-ssa-oracle-wave.md`, serial in field_manager.rs): `409zz` omitempty-driven strip table first, then `4y3by`, `fe7pd`, re-scoped `onz07` and `a6611`.
- **Validation:** `jabsp` remaining slices (HPA v1/v2, LeaseCandidate, MAP/MAPB, VAP/VAPB, ResourceSlice); `68e0j` persist flowcontrol/APIService defaults; `9l0xt`, `axpfd` storage immutability; `x2gsa` DaemonSet selector values; `mu9le` /scale edges (oracle first).
- **Bugs:** `hk901` PV/PVC lifecycle conformance spec hangs on main; flakes `87f7g` (apiserver proxy wall-clock tests), `2jl3a` (kcm quota test).
- Needs split first: `rxse8`. Held: `n6njd`.

## ✅ Merged this session
- v0.5.0 released (`a2c3a4c7`); #2650 capacity benchmark; #2654 `--target` dropped + `--verify-tag`, tag-push-only releases.
- Validation: #2652 Service type-flip drops; #2653 workload templates/DaemonSet selector/pod container set; #2662 FlowSchema/PLC/APIService.
- SSA: #2651 oracle wave findings; #2656 `lzetu`+`wmpve` empty-manager prune.
- KCM: #2658 Retry-After (politeia v0.7.0); #2661 CSR + PCR cleaners; #2664 CTB publisher.
- Earlier this session: #2632–#2649 (see git log).

<!-- BEGIN AUTO: open-prs -->
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
<!-- END AUTO: review-queue -->
