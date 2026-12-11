# Capacity benchmark 2026-12-11 @ a2c3a4c7

**provider=gcp (n1-custom-1-1024 disk=pd-balanced, authoritative)**

| | |
|---|---|
| u7s version | v0.5.0-snapshot.3 |
| git SHA | `a2c3a4c7b087ca5e58cdc7f756585c68255e1d94` |
| date (UTC) | 2026-12-11 |
| provider | provider=gcp (n1-custom-1-1024 disk=pd-balanced, authoritative) |
| vCPU | 1 |
| RAM (MemTotal) | 952 MiB |
| swap | 0 MiB |
| kernel / OS / arch | 7.0.0-1021-gcp / Ubuntu 26.04.1 LTS / x86_64 |

## Idle footprint (WordPress + MariaDB not yet deployed)

| component | PSS (MiB) | RSS (MiB) |
|---|---|---|
| coredns | 53.4 | 53.4 |
| flanneld | 19.1 | 19.1 |
| kube-proxy | 22.4 | 22.4 |
| kcm | 52.4 | 52.4 |
| crio | 57.7 | 57.7 |
| apiserver | 21.9 | 24.2 |
| conmon | 1.6 | 5.1 |
| kubelet | 65.1 | 67.2 |

Total idle PSS: 293.6 MiB. MemAvailable at idle: 422 MiB; minimum over the whole run after install: 180 MiB.

## Bursts to Ready

The 20-pod burst is the release gate. Larger bursts are documented, not gated. The ramp stops at the first failing size.

| pods | Ready after (s) | passed (a-d) | MemAvailable min (MiB) |
|---|---|---|---|
| 20 | 7 | yes | 248 |
| 30 | 11 | yes | 240 |
| 40 | 15 | yes | 219 |
| 50 | 20 | yes | 181 |
| 60 | 27 | yes | 180 |

Criteria: (a) no OOM kill of a control-plane process or kube-system pod, (b) node Ready throughout, (c) Ready within 300 s, (d) WordPress still answers and the MariaDB marker row survives.

Largest passing burst: 60 pods, all Ready at once on this shape, with WordPress and MariaDB resident.

## Past the envelope

- On 1 GiB / 1 vCPU with no swap, a memory overload (30 BestEffort pods holding 25 MiB each on top of WordPress and MariaDB) does not recover: the node went NotReady or froze and the API stayed unreachable for 20+ minutes on every arm (bead mayor-pzhtd, GCP n1-custom-1-1024, n=1 per arm, findings commits ff2f35cc and e7866fdf on the bead's worker branches).
- Capping kubepods at 657 MiB (the kubelet reservations and MemoryLow bundle of closed PR #2039) never engaged: every OOM kill was global and the node did worse than the uncapped control (bead mayor-pzhtd, findings commit ff2f35cc).
- Capping kubepods at 400 MiB engaged (cgroup-local OOM kills) but kubelet stopped heartbeating and nothing recovered in 20 minutes; 300 MiB allocatable could not even schedule MariaDB (bead mayor-pzhtd, findings commit e7866fdf).
- Overload survival is not a goal (operator decision 2026-11-24, bead mayor-jedol): size the node so the workload stays inside the envelope above.
