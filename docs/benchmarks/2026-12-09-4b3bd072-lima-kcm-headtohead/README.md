# Rust vs Go KCM head-to-head (lima-node-4, 2026-12-09)

**Answer: with the ported controllers in u7s-kcm and only the unported ones left in the Go KCM (RS), the KCM side uses 26-50% less Pss_Anon (idle 17.3 vs 34.8 MiB, 2000 pods 45.5 vs 61.8 MiB) and 35-69% less CPU than the shipped Go KCM alone (G), but it sends 1.7-4.1x more apiserver requests and keeps ~10 MiB more file-backed pages.**

Measured at harness commit `4b3bd072` (crates identical to main `3a185827`). The Rust leg is measured before PR #2559 (delayed `malloc_trim`), at `4b3bd072`.

## Method

- One Lima VM (lima-node-4, 8 vCPU, 8 GiB, kernel 7.0.0-44, aarch64, 1 node), install topology: a fresh `install.sh` from a tarball built at this commit for every run (`install-teardown.sh` + `install-bringup.sh`). THP off (`never`, asserted per run). 3 runs per mode, interleaved R,H,R,H,R,H (`scripts/bench/kcm-hth-ab.sh`, `kcm-hth-run.sh`); every figure below is the median with (min-max) over the 3 runs.
- **G** (mode R) = `u7s-kcm.service` running the Go `kube-controller-manager` exactly as install.sh ships it (12-controller trim from #2539, HPA kept).
- **RS** (mode H) = `install-rust-kcm.sh`: the 31 controllers in `scripts/conformance/kcm-ported-controllers.txt` run in u7s-kcm (Rust), excluded from the Go KCM. The Go KCM is still running as a separate process. "KCM-side" = Go + Rust summed.
- Each cell starts with a KCM restart (both units in RS) plus 60 s settle. Baselines for CPU/requests are taken after that settle, except restart cells (whole process life: start + settle, requests from just before the restart).
  - `idle`: 60 s window. `dep250` / `sts250`: 250-replica Deployment / Parallel StatefulSet of pause pods, window ends 60 s + 3 samples after the controller reports 250 pods created. `restart1/2`: KCM restarted with a 100-pod Deployment present (the install-mode equivalent of `--keep-store`; the DB persists across the restart). `sts2000`: 2000-pod Parallel StatefulSet.
  - The node runs ~110 pods; the rest stay Pending (scheduler-unschedulable), which does not matter to the KCM side.
- Per process (Go KCM = comm `kube-controller`, u7s-kcm, `u7s-apiserver`): `Pss_Anon`, `AnonHugePages`, `Pss_File` from `/proc/<pid>/smaps_rollup` (median of the last 3 samples 10 s apart; "peak" = max over all samples in the cell), fd count from `/proc/<pid>/fd`, CPU = utime+stime ticks / 100 from `/proc/<pid>/stat`.
- Requests: delta of `apiserver_request_total` summed over the `user` labels of the KCM identities (`system:kube-controller-manager` and the per-controller ServiceAccount names; `other`, `unauthenticated` and the scheduler excluded). Both Go and Rust use `--use-service-account-credentials`. In single-run smoke checks `other` carried 974 (G) and 906 (RS) requests in `sts2000`, so no Rust-only identity is hiding in it (not re-checked for the 6 sweep runs).
- Raw per-run data: `run-<i>-<R|H>/hth.json`; aggregate: `summary.json`, `summary.md` (all metrics for every cell).

## Headline (KCM-side totals, median of 3)

| cell | Pss_Anon G | Pss_Anon RS | CPU s G | CPU s RS | requests G | requests RS | RS/G requests |
|---|---|---|---|---|---|---|---|
| idle | 34.79 | 17.28 | 0.49 | 0.15 | 12 | 6 | 0.5x |
| dep250 | 38.81 | 21.36 | 1.16 | 0.68 | 304 | 735 | 2.4x |
| sts250 | 39.70 | 22.90 | 1.32 | 0.76 | 296 | 516 | 1.7x |
| restart1 (100 pods) | 35.43 | 19.66 | 1.00 | 0.65 | 226 | 658 | 2.9x |
| restart2 (100 pods) | 32.99 | 18.85 | 1.17 | 0.43 | 141 | 260 | 1.8x |
| sts2000 | 61.79 | 45.46 | 6.47 | 2.39 | 2058 | 8439 | 4.1x |

Request totals are the comparison. The windows differ between modes because G is paced by its client rate limit and takes longer to create the pods (sts2000: G 181 s vs RS 92 s), so rates over the window overstate the gap; they are secondary:

| cell | window s G / RS | requests/s G | requests/s RS |
|---|---|---|---|
| idle | 61 / 61 | 0.20 | 0.10 |
| dep250 | 94 / 83 | 3.2 | 8.9 |
| sts250 | 93 / 83 | 3.2 | 6.2 |
| restart1 | 81 / 81 | 2.8 | 8.1 |
| restart2 | 80 / 81 | 1.8 | 3.2 |
| sts2000 | 181 / 92 | 11.4 | 91.7 |

Rust process alone (u7s-kcm Pss_Anon MiB / CPU s): idle 3.64 / 0.09; dep250 4.57 / 0.34; sts250 5.79 / 0.40; restart1 3.62 / 0.25; restart2 3.44 / 0.17; sts2000 17.50 / 1.05. Residual Go KCM in RS (Pss_Anon / CPU): idle 13.66 / 0.06; dep250 16.79 / 0.34; sts250 17.11 / 0.36; restart1 16.04 / 0.39; restart2 15.41 / 0.26; sts2000 27.96 / 1.34.

Other columns, medians (G -> RS):
- AnonHugePages: 0 in every cell (THP off).
- Pss_File, KCM-side: 59.5-60.0 -> 68.7-70.1 MiB (the extra ~10 MiB is the u7s-kcm binary; file-backed pages are shared and reclaimable, but they count in PSS).
- fds (final / peak): G 15 / 15 in every cell; RS 22-25 / 22-28 (sts2000 25 / 27).
- apiserver Pss_Anon (MiB): idle 19.4 -> 19.6; dep250 36.3 -> 47.7; sts250 46.7 -> 51.1; restart 48.0 -> 51.4; sts2000 334 -> 207 (noisy, see below). apiserver CPU is within ±13% of G in every cell (sts2000 31.3 -> 29.9 s).
- Time until the controller has created all pods: dep250 13 s -> 3 s, sts250 13 -> 2 s, sts2000 101 -> 11 s. The Go KCM is paced by its client rate limit (about 20 requests/s); u7s-kcm is not.

## What still runs in Go under RS

Go `--controllers` in RS is `*` minus the 14 install.sh exclusions (the `kcm_controllers` flag recorded in `hth.json`) minus the 31 ported names. By arithmetic against the upstream controller list in `kcm-mem-loo.sh` that leaves `horizontal-pod-autoscaler-controller`, `resourcepoolstatusrequest-controller` and `selinux-warning-controller`; `serviceaccount-token-controller` also runs in Go (it is outside the upstream list and the flag). These Go-only controllers run in both modes (G and RS), so their cost is in both columns and cancels out of the difference. The residual-Go list beyond HPA is derived from flag arithmetic only: just HPA is confirmed from the Go journal ("Starting HPA controller"), and the other controllers were not checked for feature-gate state. The Go process is therefore always present in RS, which is why the residual Go KCM still costs 13.7 MiB at idle.

## Noise

Across 3 runs the KCM-side Pss_Anon range is <= 4.2 MiB for G (sts2000 59.5-63.7) and <= 1 MiB for RS (G idle 33.9-35.2, RS idle 17.2-18.1; RS/G is <= 0.74 in every cell, far outside the noise). CPU of one process is ~0.01-0.1 s at idle, so CPU ratios in the idle and restart cells have wide relative noise (restart1 G CPU 0.99-1.96). The apiserver Pss_Anon of sts2000 RS ranges 199-338 MiB; apiserver Pss_Anon rows are not a clean KCM comparison. Request counts are tight (RS sts2000 8437-8545).

## Findings worth a bead

- u7s-kcm sends 4.1x the requests of the Go KCM for 2000 StatefulSet pods (8439 vs 2058); `by_user` in `run-*-H/hth.json` shows it is all `statefulset-controller`. dep250 (2.4x), sts250 (1.7x) and restart (1.8-2.9x) are also above Go. Go is throttled by its 20 qps client limit, which hides some amplification; whether the extra Rust requests are retries/409s or real writes is not determined here.
- u7s-kcm's fd count is 22-28 against 15, and its 2000-pod Pss_Anon (17.5 MiB) is the part #2559 targets; this data is before that change.

## Caveats

- Lima VM, 12 physical host cores shared by up to 6 VMs (other workers ran during this sweep, lima-node-3 was running), so absolute CPU is noisy; interleaving makes the comparison fair, not the numbers absolute.
- One node, so pods beyond ~110 stay Pending; there is no kubelet work for them.
- Pss_Anon is sampled after a settle, not continuously; `*_peak` is the max of ~10-60 samples taken every ~2-10 s.
- The restart cells are a service restart with the store kept, not a host reboot.
