---
updated: 2026-12-11T04:29 JST
---
# Dashboard — 2026-12-11 (handoff)
**Stance:** alpha; correctness > security > perf > features; match upstream unless a significant security/perf gain keeps API compat; timeouts minimal and measured; pre-existing is no mitigation; queue on green, never `--admin`; to operator: divergences, security, component-fit changes. HPA and the KCM port first.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd recall mayor-session-lessons-2026-12-10b` (and `-2026-12-10`), `ssa-expectations-require-real-apiserver-oracle-run`.

## 🎯 Operator
- **Release gates green, so the operator can cut the release** (operator-only): Conformance 460/460 + 2/2 (`d474926a`); burst gate with beep 4/4 EXPERIMENT (`144d9880`); `xdw6u` not a blocker. Rust HPA, SSA, null-list and Table merges landed after both runs.
- Decided this session: no install-time add-on opt-out (`mccuj`); bundle beep like flannel.

## Next (in order)
- P2: `rnkor` merge-patch null stores null; `ov58a` spec-less Pod/RC accepted (upstream 422); `rxse8` Rust quantity parsers must not panic; `jvkdb` experiment tarball lacks kubectl + CNI.
- SSA: `lzetu`, `wmpve`, `fe7pd`, `onz07`, `4y3by`, `a6611` (oracle first).
- Small: `3zrbj` AGE format, `9v703`, `07a28`, `si6ei`, `m8koo`, `ygd6s`. Held: `n6njd`.

## ✅ Merged this session (#2611-#2630)
- HPA: #2613, #2617, #2622 **Rust HPA 29/29**.
- Correctness: #2611 APF watches; #2618 SSA atomic maps; #2619 + #2629 no autovivified nulls; #2626 SSA `.` marker; #2628 + #2630 Table columns (38 kinds).
- Gates/docs: #2624, #2627; #2615 CRI-O pin guard.
- Tooling/deps: #2616, #2621, #2620, #2623, #2625.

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
