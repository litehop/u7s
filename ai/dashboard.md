---
updated: 2026-12-05T02:30 JST
---
# Dashboard — 2026-12-05 (SESSION CLOSED), main `be61854f`
**Stance:** alpha; correctness (incl. conformance) > security > perf > features; upstream 1.37.3, test last two minors; queue on green, never `--admin`; security/API PRs drafted. KCM gates need `--rust-kcm`.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd show mayor-x65t2.37 mayor-x65t2.36 mayor-9s0jk`.

## 🎯 Operator
- **Draft #2485 KCM join-path (`x65t2.26`, `.27`, `.25`, `.24`): mark ready?** 2-node join OK; CSR API spec 1/1; security re-review LGTM-with-suggestions (6192484178). Runs only under `--rust-kcm`. LOW follow-up `x65t2.38`.

## ▶ Next session first
- **Every VM slot except `lima-node-smoke` predates the pin stamp: `run-all.sh --reset --vm <VM>` once before use** (memory `lima-golden-is-single-source-reset-slots-after-stamp`). Rebake on a pin bump: `scripts/conformance/lima-golden-bake.sh --force`.
- Draft #2484 KCM storage (`x65t2.32`, `.31`, `.30`, `.35`, `.28`, `.29`): held. Land the P1 double-attach fix `x65t2.37` IN this PR (Shape 7), plus a live VolumeAttachment test (no csi-hostpath yet). VAC lifecycle PASS; PVC protection kubectl-verified. Ephemeral pod blocked by node-authorizer gap `9s0jk` (P2).
- `x65t2.36` (P2): seeded KCM role is list/watch only; blocks shipping the Rust KCM.

## Queue
- Follow-ups from this session: `ehumn` (504 sweep), `2dgzj` (reset.sh stamp check), `h88ef` (hygiene floor), `59b3v`, `dqybb`, `dc3mk`.
- KCM: `.21`, `.15`, `.16`, `.14`; `.34` disable-12 (2-node conformance gate); `.33` HPA last. Then clusters: install.sh ×16, admission ×9, CEL ×7, kcm tests ×8.
- Parked: `50c05` (RC gate); `rq5k7.5` needs design.

## ✅ Merged
#2487 golden image is the single VM source: pin stamp, stale golden refused pre-boot, no post-clone provisioning (`4mh3f`) · #2486 store: nodeName key range, put() peak 2.07x→1.07x, LIST scan budget → 504, focus gate 4/4 (`g0tmt`, `3wow5`, `d3xjm`, `nxep6`, `3y5ja`; `qap3i.39` partial; follow-ups `ehumn`) · #2481 hygiene: free-space-bounded salvage, bundle verify, TOCTOU re-check (`0wvbv`; leftovers `h88ef`) · #2483 mayor-tick: dedupe pull-blocked, gh-failure warnings, AUTO-only dashboard pull, batched bd/gh (`01wat`, `iragj`, `7s6az`, `ge5do`, `7xqw6`) · #2482 Lima fleet repaired (all 6 slots), atomic sonobuoy install, slot table resynced (`qojtm`, `uen0i`, `ex89s`) · #2477 h2 256 KiB conn window + small-frame/pre-admission terms documented (`ai8vr`, `02bxh`; decision A) · #2480 KCM Phase 4 gate results (`x65t2.10`) · #2478 namespace controller on shared aggregated discovery; unavailable APIService is Stale (`x65t2.22`, `85xap`) · #2471 Rust node-lifecycle + taint-eviction · #2474 store-level uid/creationTimestamp · #2473 KCM hybrid-kx test · #2475 h2 bench · #2472 bead snapshot · #2422 bounded proxied bodies · #2465 Rust GC · #2469 TLS 1.3 hybrid-preferred · #2467 ML-DSA option · #2466 + #2461 namespace controller · #2468 conn gauges · #2470 flake fixes.

<!-- BEGIN AUTO: open-prs -->
- #2485 feat(kcm): Rust bootstrap-signer, token-cleaner, CSR approving and signing controllers (mayor-x65t2.26, mayor-x65t2.27, mayor-x65t2.25, mayor-x65t2.24) (`worker/agent-a4a19a5b9b8d497b8`, BLOCKED)
- #2484 feat(kcm): Rust storage controllers: PV/PVC/VAC protection, ephemeral-volume, PV binder, attach-detach (mayor-x65t2.32, mayor-x65t2.31, mayor-x65t2.30, mayor-x65t2.35, mayor-x65t2.28, mayor-x65t2.29) (`worker/agent-a4c5880697cf94ee7`, BLOCKED)
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-a543995f781119c9a` (`worker/agent-a543995f781119c9a`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-ac7d8caaa931e2818` (`worker/agent-ac7d8caaa931e2818`)
- `/Users/balint.erdos/litehop/u7s/ai/worktrees/agent-ae7c3d2064afaf4ff` (`worker/agent-ae7c3d2064afaf4ff`)
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
15m mayor tick (`scripts/mayor-tick.sh`) · 60m reread posture · 60m worktree hygiene
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
As of 2026-12-04T17:29:14Z (last tick) — Branch `main` @ `be61854f`, dirty, up to date with origin/main.
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
0 pending review-queue entries.
<!-- END AUTO: review-queue -->
