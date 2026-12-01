---
updated: 2026-12-02T00:18 JST
---
# Dashboard — session 2026-12-01 (2nd) CLOSED, main `05b9dec4`
**Stance:** alpha (no compat); correctness > security > perf > features; upstream **1.37.3**; merge queue on green, never `--admin`; security/API PRs drafted for operator.
**Resume:** paste `ai/prompts/mayor-bootstrap.md`; `bd prime`; re-register crons; `bd show mayor-x3pt9 mayor-x3pt9.12`.

## 🎯 Operator first
- **Approve leaving draft:** #2393 (empty-CN auth, CTB attest at the admission convergence point, kubelet-serving SAN limits per D-e; LGTM, CLEAN) and #2392 (CRD names/versions/categories validated on every write path; LGTM, CLEAN). After that: `gh pr ready <N>` then `gh pr merge <N>`.
- **Deadline 12-18:** the `chrono`/`chrono-tz` audit ignores expire (`m4t4x`). The KCM CronJob added no chrono.
- 10 beads await decisions: `ffgal` `fgxnm` `lewl1.4` `31bz8` `5b58c` `yq84v` `p5zdv` `44jyu` `b6c59.9` `l99tl`.
- A stale 11-28 dashboard autostash (`stash@{0}`) could not be dropped: the guard hook blocks it in the mayor checkout. Drop it by hand if you like.

## ▶ In flight
- **#2381** install.sh (operator-approved; CI-fix 98861fbd re-reviewed LGTM): auto-merge on, waiting on ubuntu script-tests. **After it merges, dispatch** `xdw6u.13` (worker CA refresh, D-b = option A: `install.sh --refresh-ca` + timer, overlap-only trust, fail loud) and `i9qt1`.
- No workers are running.

## ⏭ KCM Phase 3
Done: PR0 #2377 · RS+RC #2383/#2386 · Deployment #2388 · CronJob #2394. **Next: DaemonSet `mayor-x3pt9.12`** (2-node topology; reuse the generated template table), then StatefulSet and Job. Follow-ups: `x3pt9.7` (parity gaps/Events), `x3pt9.10` (template table), `i64pk` (apiserver CronJob defaulting/validation).
- **Ship gate** `mayor-rq5k7`: measured benefit + full 2-node conformance + security, perf and code-quality audits.

## ✅ merged this session (15)
- **KCM:** #2383 RS/RC · #2386 adopt-error fix · #2388 Deployment (generated typed template table) · #2394 CronJob (croner + jiff, robfig differential fixture + committed Go generator).
- **apiserver:** #2382 LIST selectors/pagination · #2385 security batch · #2389 CR subresource SMP 415 + single conversion per item.
- **Tooling:** #2379 #2380 #2384 #2387 #2390 #2391 #2395.
- **Decisions:** D-b worker CA refresh = option A · D-c keep the webhook URL rejects · D-d one `--unsafe-focus` gate (passed) · D-e keep hardened kubelet-serving auto-approval.
- **Lessons (bd memories):** check shell on Linux too · convert a PR to draft before a fix round (the tick auto-merges LGTM) · KCM template equality needs a generated typed table.

<!-- BEGIN AUTO: open-prs -->
<!-- END AUTO: open-prs -->
<!-- BEGIN AUTO: worktrees -->
<!-- END AUTO: worktrees -->
<!-- BEGIN AUTO: cron-loops -->
Session ended; no cron loops registered.
<!-- END AUTO: cron-loops -->
<!-- BEGIN AUTO: repo-state -->
<!-- END AUTO: repo-state -->
<!-- BEGIN AUTO: review-queue -->
<!-- END AUTO: review-queue -->
