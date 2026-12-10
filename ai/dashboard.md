---
updated: 2026-12-10T19:24 JST
---
# Dashboard — 2026-12-10 (handoff)
**Stance:** alpha; correctness > security > perf > features; match upstream unless a significant security/perf gain keeps API compat; timeouts minimal and measured; pre-existing is no mitigation; queue on green, never `--admin`; to operator: divergences, security, component-fit changes. HPA and the KCM port first.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd recall mayor-session-lessons-2026-12-10`, `ssa-expectations-require-real-apiserver-oracle-run`, `ssa-ports-copy-mechanism-not-approximate`.

## 🎯 Operator
- #2613 `.7` heavy-spec pass: operator OK; merges on green after review LGTM. #2611 `qap3i.2`: operator OK (cap 16), in queue.
- Pick the u7s release that ships beep v0.9.0 (#2610 merged); that unblocks beep-903.7 run 2 (`fpvxx`).

## Next (in order)
- `x65t2.33.4`: `[Feature:HPA]` with the Rust controller vs the Go-KCM bar (29/29 with heavy specs in their own pass, #2613).
- `nn6b6` (P2) SSA atomic maps (missed `nodeSelector` conflict; `nullable` cell). `bvwhh` re-scoped by oracle. Both oracle first.
- Small: `7akcx` printer columns, `hk0b5` null-vs-omitted lists, `4iqy6`, `cp9b6`, `x65t2.33.5` metrics. Resolve `hjwdo.2` vs `g06uz` first.

## ✅ Merged this session (#2591-#2612)
- HPA: rig 29/29, `.1` logic, `.2` clients, `.6` follow-ups, `.3` wiring (#2608).
- #2597 P1 production TLS flush. SSA matches a real 1.37 apiserver (#2601, #2606, #2609). #2600 token entropy. #2610 beep v0.9.0. #2604 wg0 harness. Scripts #2603, #2607, #2612.

<!-- BEGIN AUTO: open-prs -->
- #2613 fix(conformance): HPA heavy specs run in their own pass so the bar can't flake on node CPU (mayor-x65t2.33.7) (`worker/agent-a736e00cb91e893a8`, BLOCKED)
- #2611 fix(apiserver): reserve watches by APF priority level so tenants can't starve system components; jitter the default watch timeout (mayor-qap3i.2) (`worker/agent-ae8da6e8e608b41e8`, CLEAN)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a4e3553723e096795` (`worker/agent-a4e3553723e096795`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a6e719494429f76d5` (`worker/agent-a6e719494429f76d5`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a736e00cb91e893a8` (`worker/agent-a736e00cb91e893a8`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a9085a14e205cb7eb` (`worker/agent-a9085a14e205cb7eb`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-ab8dd41eee90cdc1e` (`worker/agent-ab8dd41eee90cdc1e`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-ac402acad9d5a41f5` (`worker/agent-ac402acad9d5a41f5`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-ae8da6e8e608b41e8` (`worker/agent-ae8da6e8e608b41e8`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-aff8fade92c04c91c` (`worker/agent-aff8fade92c04c91c`)
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-10T11:24:12Z (last tick) — Branch `main` @ `e2d7afe8`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
