---
updated: 2026-12-13T18:21 JST
---
# Dashboard — 2026-12-13 (handoff snapshot)
**Stance:** alpha; correctness > security > perf > features; match upstream unless a significant security/perf gain keeps API compat; timeouts minimal and measured; pre-existing is no mitigation; queue on green, never `--admin`; to operator: divergences, security, component-fit changes. HPA and the KCM port first.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd recall mayor-session-lessons-2026-12-13` (and `-2026-12-10b`), `verify-absence-claims-before-operator-decision`, `hold-pr-by-draft-mayor-tick-auto-enqueues`, `ssa-expectations-require-real-apiserver-oracle-run`.

## 🎯 Operator
- `m4t4x` chrono: upstream cel-rust#482 open; audit ignores expire 2026-12-18 (`8leyz`).
- At next ship-gate run: `8c3li` VAP heuristic typeChecking emits false warnings on valid policies (fix narrowly vs accept as best-effort?).

## ▶ Rust KCM switch — #2657 DRAFT, gate NOT met @36faae93
- Blockers: `04h2m` (P1, HPA `metric_type` label unbounded → KCM OOM crash-loop; fix = upstream HPA v2 type validation in apiserver + bounded label); `ot0br` (P1, namespace-controller saturation → 4 NEW load-dependent failures, full 2-node 456/460).
- Also before ship: `w7ahn` unescaped resourceclaim request paths; review 6318708701 doc fixes (install.md controller list, changelog fragment, auth-configmap retry check).
- Passed: perf audit (idle 4 MiB vs Go 35), code-quality audit (ship), :10257 authn/authz live, 37 controllers, no Go KCM.
- Then: re-run full 2-node gate on the new candidate; close `rq5k7.14`/`.15`/`.16` with #2657.

## Next
- Renovate #2667 socket2 / #2670 tokio: still retarget windows-sys 0.61→0.52 after rebase — check whether the new versions require it, then review + bare `gh pr merge`.
- Quota: `640vp` delete-path undercount; `ejuyl` CAS adjustment + terminal-phase check; `8sapr` PVC PATCH ordering test.
- SSA: `2a3v8` stripped-map conflict semantics; `ln3ns` missing `.` markers; then `4y3by`, `fe7pd`, `onz07`, `a6611`.
- Validation: `9l0xt`→`axpfd`, `e11kb`, `jabsp` slices (HPA v2 ties into `04h2m`), `mu9le`.
- Tooling: `pddzp` tick misses bead closes; `dx1ew` stale wait loops; `sxhf8` fragment lint; `s15fb` proxy 504 flake; `vdxcj` stale Go-KCM bench tooling (perf audit added `kcm-hth-run.sh --mode U` on its branch).
- KCM follow-ons: `40h72` HPA full pod list per HPA, `574iw`, `v00tp`, `jdxx6`, `rq5k7.23`. Held: `n6njd`; needs split: `rxse8`.

## ✅ Merged this session
- KCM: #2665 :10257 secure serving; #2679 resourceclaim controller; #2680 VAP status owned by KCM.
- Apiserver: #2666 Service status; #2675 DaemonSet selector; #2676 SSA omitempty; #2677 CR typeless null; #2678/#2682 quota races; #2681 endpoint IP validation (security); #2683 PVC finalizer deadlock; #2684 flowcontrol/APIService defaults; #2685 advertise default-route IP.
- Process: #2673 changelog fragments (`changelog.d/`); #2674 proxy tests memory-bound. Renovate: #2659, #2668 rustls, #2671, #2672.

<!-- BEGIN AUTO: open-prs -->
- #2670 chore(deps): update rust crate tokio to v1.54.2 (`renovate/tokio-1.x-lockfile`, CLEAN)
- #2667 chore(deps): update rust crate socket2 to v0.6.7 (`renovate/socket2-0.x-lockfile`, CLEAN)
- #2657 feat(install): ship the Rust KCM (u7s-kcm) in install.sh (mayor-rq5k7.13) (`worker/agent-a1a9093cfda31957e`, CLEAN)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
none (session ended)
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-13T09:08:44Z (last tick) — Branch `main` @ `c8416991`.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
