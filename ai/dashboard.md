---
updated: 2026-12-08T23:24 JST
---
# Dashboard — 2026-12-08 (session closed)
**Stance:** alpha; correctness > security > perf > features; match upstream unless a recorded reason; pre-existing is no mitigation; queue on green, never `--admin`; to operator: upstream divergences, security, and changes to how components fit together (upstream-parity API changes merge on green); conformance-pinned files: only loosening a target needs the operator; guard-loosening-check stays non-required.
**Resume:** `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd recall mayor-session-lessons-2026-12-08-evening`.

## 🎯 Operator
- **HPA v1↔v2 under matchPolicy Equivalent (`ih860` item 2, reviewer MED, pre-existing):** a VAP or webhook on `autoscaling/v1` HPAs is bypassed by a v2 write, because u7s has no HPA conversion. Upstream's conversion is lossy (it uses annotations). Build HPA v1↔v2 conversion (recommended), or accept and document the gap?
- FYI: since #2539, upgrading an existing install turns the 12 trimmed KCM controllers off by default; `install.sh --enable-controller <name>` (persisted) turns them back on.

## State at close
- main @ `5014b00a`; no open worker PRs, no running agents, no worker worktrees, no loops. Bead snapshot PR opened at close.
- Fleet: `lima-golden` stamp c1f1de1c1c1bf08a; all 6 slots stopped and ready. Disk ~240 GiB free (dipped to 32 mid-session; run hygiene early on heavy days).
- Owed: confirm live head-moved refusal on first occurrence (`9cdfz` notes).

## Queue (next session)
- **First:** P1 VERIFY `cub9w` (are nullable CR nulls lost in storage? the #2551 live run looked like it; needs a VM) · P2 `xd8rd` (KCM VAC deleted while a claim references it: possible informer race; fix the controller).
- Partial beads still open: `3eeuy` (finalizer removal on /status), `vjlow`/`v1ww2` (/spec ops on /status, grace period on terminating objects), `hx868` (event hostname via gethostname, live 3-pass check).
- Follow-ons: `cifv9`, `t3cl6`, `rzjet`, `l9ji5`, `hnju9`, `8e932`, `5q540`, `krx7h`, `ovvnc`-leftover `8e932`; cel_runtime `yw312`/`lc737`. Needs operator: `qap3i.59` (security, LOW).

## ✅ Merged this session (28)
API parity: #2533 status validation for 18 kinds · #2550 status/metadata parity · #2541 409/410 text · #2530 413 text + YAML error Status · #2548 YAML quoting matches go-yaml · #2529 discovery categories · #2536 discovery ETag + 304 · #2537 int32 validation · #2544 CR null defaulting · #2551 CRD `nullable` · #2542 namespace guard · #2549 metadata-erasing patches. Security (operator-cleared): #2531 watch tombstones · #2532 SAR re-checks · #2535 VAP matchPolicy · #2538 NodeRestriction. KCM/install: #2539 12-controller trim + `--enable-controller` · #2547 follow-ups. Service repair: #2543 periodic · #2546 Events. CEL: #2528 · #2534. Tooling: #2545 watchdog sleeps + hygiene STEP M · #2552 sonobuoy run_bounded race + deflakes · #2540 proxy test deflake. Renovate: #2509 #2510 #2511 #2517. Closed without PR: `0k4i8`, `u9ymo`.

<!-- BEGIN AUTO: open-prs -->
None open.
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
None (no active worker worktrees).
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
none (session closed)
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
<!-- END AUTO: review-queue -->
