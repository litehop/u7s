---
updated: 2026-11-30T21:55 JST
---
# Dashboard — session 2026-11-30 closed, main `19c40879`
**Stance:** alpha (no compat); correctness > security > perf > features; upstream **1.37.3**; merge queue on green, never `--admin`; security PRs drafted for operator; no advisories while zero users.
**Resume:** paste `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd show mayor-36orq mayor-oyjd6`.

## 🎯 Next session, operator first
- **Focus (operator 11-30): KCM port, implement + optimize thoroughly.** Other drain areas parked.
- Phase 2 decisions (operator): shared registry (done) · replay tests only where upstream e2e is silent · gate ≤ 8 MiB Pss_Anon at idle, 100 stabilized pods, restart with 100 pods.
- politeia (sibling repo) is changeable by workers; operator merges + tags releases. No release needed for test-only #37.

## ⏭ KCM queue, in order (epic `mayor-36orq`)
1. `36orq.7` concurrent per-key workers on current_thread (endpointslice 5) + 1000-pod / 100-Service benchmark; absorbs `.6` timer race.
2. `36orq.3` endpoints ∥ `36orq.4` mirroring → Phase 2 done.
3. `f3lzz` empty `resourceVersion=` may be rejected (P2) · `oyjd6.9` remaining hygiene · `oyjd6.13` rotation-check false passes.
- Tooling: `h6wpp` hygiene STEP A kills under live worktrees · `mnayl` tighten kill-scope static check.
- Parked: `31j5i` · `k48qg` · `2o546` · `c0wwu` · `nxiev` · `7s6az`.

## ✅ merged 2026-11-30 (18 u7s PRs + politeia #35/#36/#37, v0.4.0)
- **KCM:** Phase 1 done (root-ca #2335, ttl #2336, pod-gc #2338, serviceaccount #2337); shared registry #2345; endpointslice #2349; ttl parity #2348. **5 controllers, ≤ 5 MiB at 100 pods; Go KCM ~45 MiB.** Phase 0 closed.
- **Client:** politeia 0.4 connection reuse + timeouts #2342; watch bookmark/resume tests #2344; bad-RV 504/422 + informer relist bound #2350; rotation tests #2343.
- **Other:** boon → jsonschema #2325; node slice GET #2328; tick gh timeouts #2334 #2339; hygiene STEP G #2333; script suite no longer kills live stacks #2346; CI cost #2347.
- Lessons: `ai/extended-context/kcm-rust-port-state.md`, `ai/extended-context/mayor-worker-operational-lessons.md` + bd memories.

<!-- BEGIN AUTO: open-prs -->
None open.
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-11-30T12:53:39Z (last tick) — Branch `main` @ `19c40879`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
