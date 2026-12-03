---
updated: 2026-12-03T23:30 JST
---
# Dashboard — session closed 2026-12-03, main `9489b955`
**Stance:** alpha (no compat); correctness > security > perf > features; upstream **1.37.3**; merge queue on green, never `--admin`; security/API PRs drafted for operator.
**Resume:** paste `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd show mayor-x65t2 mayor-qap3i.41 mayor-5iz9d`.

## 🎯 Operator first
- **#2422 ceiling** (158 MiB adversarial vs 128 MiB target): deferred until `5iz9d` connection numbers. Then choose: raise the ceiling, a per-identity connection cap, or tighter per-IP caps.
- `uen0i`: `lima-node-smoke` needs a reprovision (truncated in-VM sonobuoy; worker `--reset` was denied there). Don't assign that slot until fixed.

## ▶ Next session, first
1. **#2461** (namespace controller, `x65t2.6`) was in the merge queue at close. Confirm the merge and that the tick closed the bead.
2. **`x65t2.19`** (P2): namespace discovery reads only preferred versions, so it can orphan objects (MED, review 6171400007). Fix before CRD-heavy suites.
3. **#2422 round 6** (`qap3i.41`, draft `dfe1c9e9`): budget mirrors the `inflight.rs` exempt/reserved partitions (operator-decided), plus the exec/attach/portforward/log LOW; re-run the gate with `Namespaces should ensure that all pods are removed...` (no leading `[Serial]`). Brief is on the bead.
4. **`5iz9d`** (P2): per-identity connection gauges, then an e2e stress `--focus` set (plan on bead).
5. KCM chain: GC `x65t2.8` (per-GVR metadata informers; measure cache + LIST first; F8 security reqs; absorbs `chjia`) → `x65t2.9` node-lifecycle (2-node rig) → `x65t2.10` gate.

## Queue
KCM follow-ons: `x65t2.17` (quota non-Pod replenish/scopes/retry), `x65t2.18`, `x65t2.15`, `x65t2.16`, `x65t2.20` (kcm PQ kx test), `x65t2.14`. Infra: `5ip06` (reaper misses renamed binaries), `rq5k7.6`. Parked non-KCM: P1 `0wvbv`, `ge5do`, `50c05`. `rq5k7.5` needs operator design. ⚠ `lima-node-4` rootfs read-only.

## ✅ this session
- #2459 `9489b955` resourcequota in Rust; quota math shared with admission (`crates/quota`); `38y3t` fixed.
- #2460 `aa993be4` scheduler+migrate on politeia v0.5.0; `a3y76` closed.
- #2449 `aa9d10bf` kcm on one shared h2 connection (was ~20) + metadata-only informers.
- #2458 `c6a10ed4` node-ipam event bounding and CIDR leak fixes (`x65t2.11`).
- Decided: #2422 option B (global unread-byte budget, ~6.4 MiB conn window; drain-paced infeasible in h2) with inflight-style fairness partitions.
- Learned: 1.37.3 puts `[Serial]`/`[Conformance]` tags at the END of spec names, so anchor focus regexes on spec text. PQ: TLS key exchange is hybrid X25519MLKEM768 by default; signatures stay ECDSA P-256 until `452pq`.

<!-- BEGIN AUTO: open-prs -->
- #2461 feat(kcm): port namespace controller (mayor-x65t2.6) (`worker/agent-a55e867adac9b71bc`, CLEAN)
- #2422 fix(apiserver): stream proxied request bodies with bounded memory (mayor-qap3i.41) (`worker/agent-aafa50190c6ca09fc`, CLEAN)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a461e512ab79d8920` (`worker/agent-a461e512ab79d8920`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a55e867adac9b71bc` (`worker/agent-a55e867adac9b71bc`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-ac7d8caaa931e2818` (`worker/agent-ac7d8caaa931e2818`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-af4c290d3492ff25a` (`worker/agent-af4c290d3492ff25a`)
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-03T14:23:20Z (last tick) — Branch `main` @ `9489b955`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
