# Release-gate stuck-pattern catalogue

Each real incident adds its signature to the watchdog (`lib.sh`: `rg_known_signature`,
`rg_stuck_reason`) and a case to `test-progress-watchdog-logic.sh`. A signature classifies a
stall or stuck report; it does not by itself end a wait unless listed under "Immediate".

## mariadb-apparmor-signal-hang (2026-11-16)

- Symptom: `mariadb-0` never Ready on Ubuntu 26.04, kernel 7.0.0-1017-gcp (7.0.0-1014 was
  fine); the first-init bootstrap sits at 0% CPU, 8 threads asleep, until the wait cap.
- Log signature: last lines are `Initializing database files` then
  `[Warning] Signal handler thread did not exit in a timely manner. Continuing to wait for it to stop..`
  and nothing after. Pod stays Running/not Ready, no restarts, no new events: the stall watchdog
  fires after `RG_STALL_SECS` and tags the reason `known incident: mariadb-apparmor-signal-hang`.
- Kernel signature (immediate stuck, tagged with this incident): `journalctl -k` repeats every ~100 ms
  `apparmor="DENIED" operation="signal" class="signal" profile="crio-default" comm="mariadbd" requested_mask="send" signal=term peer="crio-default//&unconfined"`.
- Cause: CRI-O's built-in `crio-default` profile does not cover the stacked peer label on that
  kernel. Fixed by shipping the `u7s-default` profile with the upstream stacked-peer rules
  (shipped in install.sh).

## Immediate (stuck) signals

Workload pods: `CrashLoopBackOff`, `ImagePullBackOff`, `ErrImagePull`, last termination
`OOMKilled`, or `restartCount >= RG_STUCK_RESTARTS` (default 3).

Node kernel log (`journalctl -k`, only lines stamped after the wait began; unreadable log = harness
error, not stuck): `apparmor="DENIED"` with profile `crio-default` or `u7s-default`, any signal
to a `//&unconfined` peer, seccomp kills (audit type 1326, KILL actions), `oom-kill:` and
`Out of memory: Killed process`. The first matching lines are the FAIL evidence.

Install stage (`rg_wait_install`; install.sh runs in the background, log + exit code files):
progress is install-log growth (apt output incl. the 404 re-update retry lines), `dpkg.log`
growth, a foreign apt/dpkg lock holder (install.sh's apt waits up to 300 s for it, silently), each
of `u7s-apiserver u7s-kcm kubelet crio` changing state or journal tail, and after install.sh exits 0
the node conditions and kube-system pod phases. Stuck at once: install.sh exited non-zero or died
without an exit status (last 3 log lines are the evidence); a unit failed, in auto-restart or with
rising `NRestarts` for `RG_UNIT_BAD_POLLS` (3) consecutive polls, counted only once install.sh has
started it. A backstop reason names the apt/dpkg lock holder (`fuser`/`lsof`) when the lock is held. A missing or failing `systemctl`/`journalctl` is a harness
error. Stall window `RG_INSTALL_STALL_SECS` (120): a healthy 1 GiB install is Ready in 1-2 min
(operator figure; no recorded per-run durations exist yet, `phase_secs_install` will provide
them), so 120 s of nothing changing is longer than a whole healthy install. Backstop
`RG_INSTALL_BACKSTOP_SECS` (900).
