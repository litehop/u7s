---
updated: 2026-12-04T13:49 JST
---
# Dashboard — 2026-12-04, main `16ef855a`
**Stance:** alpha; correctness (incl. conformance) > security > perf > features; upstream 1.37.3, test last two minors; queue on green, never `--admin`; security/API PRs drafted. KCM gates need `--rust-kcm`.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd show mayor-lmmqf mayor-x65t2.9`.

## 🎯 Operator
- `82vn8` audit (`archive`: `worker/agent-a29f6974ec97215ce` @ `8571741f`): h2 pre-auth stream window missing from the 102 MiB worst case. `lmmqf` measures it (approved, next free VM); then `aixva`, `ujv4e`. Design decisions wait for the numbers.
- `uen0i` smoke VM reprovision; `lima-node-4` rootfs read-only.

## ▶ In flight
- `x65t2.9` node-lifecycle port (lima-node-2+3).
- `lstj4` uid/creationTimestamp on every stored object (lima-node).
- `x65t2.20` KCM hybrid-kx test.
- Renovate #2463/#2464 queue on green (memory `renovate-prs-merge-on-green`).

## Queue
- KCM: `x65t2.10` gate; `x65t2.22`, `.21`, `.17`, `.18`, `.15`, `.16`, `.14`; `lcz8x`.
- LOWs `bzjpv`, `emiw5`, `d10b3`. PQ: `9wdx6`, `l8xt6`; deferred `e9tfq`, `etprs`.
- Parked: P1 `0wvbv`, `ge5do`, `50c05`; `rq5k7.5` needs design.

## ✅ Merged
#2422 bounded proxied bodies, caps 64/128 · #2465 Rust GC · #2469 TLS 1.3 hybrid-preferred · #2467 ML-DSA option · #2466 + #2461 namespace controller · #2468 conn gauges · #2470 flake fixes.

<!-- BEGIN AUTO: open-prs -->
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
<!-- END AUTO: review-queue -->
