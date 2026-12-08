# VM operations for workers

Workers run the conformance scripts directly — do NOT manually replicate what the
scripts do. The scripts are the source of truth; manual equivalents drift.

Workers are launched with the **worktree root as CWD** (set automatically by
`isolation="worktree"` in the Agent call). All state (kubeconfig, CA, DB) goes under
the worktree's own `temp/` so parallel workers never collide. Scripts
(`scripts/conformance/run-all.sh` etc.) are present in every worktree — always invoke
them with relative paths (e.g. `scripts/conformance/run-all.sh`) from the worktree CWD.
Never use absolute paths; they break the permission allowlist and are not portable across machines.

## Variables to substitute (per dispatch brief)

- `<VM>` — your assigned Lima VM name, e.g. `lima-node-2`
- `<PORT>` — your assigned host port, e.g. `6444` (mayor owns `6443`)
- `<KUBELET_PORT>` — your assigned kubelet host port, e.g. `10271` (mayor owns `10270`)
- `<FOCUS>` — sonobuoy test filter regex, e.g. `AdmissionWebhook`

**Networking note**: all apiservers bind to `127.0.0.1:<PORT>` (host loopback). Port
is the isolation boundary between parallel workers — different loopback IPs are NOT
reliably reachable from inside Lima VMs via `host.lima.internal`. Inside the Lima VM
the host is reachable at `host.lima.internal` (QEMU NAT gateway). The scripts handle
the address rewrite automatically when given `--port <PORT>`.

`<KUBELET_PORT>` is the host-side port-forward for the kubelet's guest port 10250.
Each worker VM forwards to a different host port so parallel log/exec/attach requests
don't collide. Always pass `--kubelet-port <KUBELET_PORT>` to `run-all.sh` and
`u7s-start.sh` — `run-all.sh` (via `lima-start.sh`) provisions the VM with this port
automatically on first run. To change an existing VM's port, re-provision with
`--reset --kubelet-port <N>`; never hand-edit `~/.lima/<vm>/lima.yaml` (generated).

**When you finish**, reap your host processes with
`scripts/conformance/reset.sh --host-only --workdir ./temp/u7s --port <PORT>`,
then `limactl stop <VM_NAME>`, unless the mayor's brief says to leave the VM up for an
immediate continuation round. See "Final step — reap your host processes" in
`ai/prompts/mayor-dispatch-template.md`.

**Bumping a VM's memory** has two traps: `run-all.sh --reset` silently reverts `limactl edit --memory` because
`--reset` re-clones from `lima-golden` (8GiB default, no `--memory`
override in `lima-start.sh`); and `limactl stop`/`start` kills
kubelet (its systemd unit is disabled in the base image) — restarting KCM alone
won't bring it back. Safe sequence:
```bash
limactl stop <VM> && limactl edit <VM> --memory <N>GiB && limactl start <VM>
scripts/conformance/run-all.sh --vm <VM> --stack-only --workdir <same-workdir>
```
`--stack-only` (no `--reset`) reconnects kubelet without reprovisioning or
touching the new memory setting. Only `limactl delete` + `run-all.sh --reset`
gives a clean re-clone from `lima-golden`; use `limactl edit` instead
when you want to keep disk state (certs, cached images). After any stop, the next
`run-all.sh` restarts the VM and reconnects kubelet.

**Pin bump in `lima/kubelet.yaml`** (kubelet, CRI-O, CNI, sonobuoy, pre-pulled images): the golden
is the only place software is installed, and `lima-start.sh` refuses a golden or slot VM whose pin
stamp differs ("lima-golden is stale"). Rebake by hand, then `run-all.sh --reset` each slot:
`scripts/conformance/lima-golden-bake.sh --force`.

---

## Primary path — use run-all.sh

For full stack bringup (build + apiserver + kubelet + KCM + sonobuoy), use `run-all.sh`.
Your CWD is the worktree root. `--workdir` defaults to `$PWD/temp/u7s` — omit it entirely.

**WARNING: bare `run-all.sh` (no `--focus`, no `--stack-only`) runs the FULL conformance
suite (~25min at current state — PR #966 made ginkgo's `--procs=16` the default,
replacing a silently-serial certified-conformance path; still far too slow to iterate
on). Prefer the fast ladder: `--stack-only` to confirm the stack STARTS (no
sonobuoy), then `--focus <regex>` for a targeted gate. A full run is a deliberate,
explicitly-authorized act — never a default and never something to reach for to "check
it works." (`sonobuoy --quick` also exists as a known-fast single-test cluster-liveness
check; not wired into `run-all.sh` today, but an option if you only need "is the cluster
live end-to-end".)**

**First run — pass `--reset`.**
`--reset` wipes `temp/u7s/`, kills any process on `<PORT>`, kills in-VM processes, and
deletes+reprovisions the VM. Required when the VM may have stale state from a previous
owner. Takes longer due to VM reprovisioning.

```bash
scripts/conformance/run-all.sh \
  --vm           <VM> \
  --port         <PORT> \
  --kubelet-port <KUBELET_PORT> \
  --reset \
  --focus "<FOCUS>"
```

**Subsequent runs — omit `--reset`.**
Reuses the existing CA, kubeconfig, and VM — significantly faster. The apiserver store,
pods and kubelet state are still wiped first (`reset.sh --store-only`), so the run is a
first boot; `--keep-store` reuses the persisted DB instead.

```bash
scripts/conformance/run-all.sh \
  --vm           <VM> \
  --port         <PORT> \
  --kubelet-port <KUBELET_PORT> \
  --focus "<FOCUS>"
```

`run-all.sh` handles build, CA generation, kubeconfig, all component starts, and sonobuoy
in one invocation. It is allowlisted. Do NOT replicate its steps manually unless you need
a partial restart (see individual steps below).

**Omit `--binary` and run-all.sh builds your worktree for you** — you do NOT need a
separate `cargo build`. Add `--verbose` when you need debug-level apiserver logs
(it sets `RUST_LOG=debug` correctly inside the script — never `export RUST_LOG=`
or prefix it inline). Other flags as needed: `--reset`, `--focus "<FOCUS>"`.

Common command forms (copy the EXACT relative form — the allowlist is
`Bash(scripts/conformance/run-all.sh *)`; never prefix with `bash`, never with a
`VAR=...` assignment, never an absolute path):
```bash
# first run (builds worktree, resets stale VM state, debug logs):
scripts/conformance/run-all.sh --reset --verbose --vm <VM> --port <PORT> --kubelet-port <KUBELET_PORT> --focus "<FOCUS>"

# subsequent runs (reuse VM/CA/kubeconfig — faster):
scripts/conformance/run-all.sh --vm <VM> --port <PORT> --kubelet-port <KUBELET_PORT> --focus "<FOCUS>"
```

Only pass `--binary <path>` if you deliberately want to skip the build and run a
pre-built binary; for normal worktree iteration, omit it.

---

## Full non-certified suite — `--all-e2e`

`--focus`/bare-run/`--stack-only` above all operate within `--mode=certified-conformance`
(the `[Conformance]`-tagged subset). `--all-e2e` widens the run to the full e2e ginkgo
set instead (`--e2e-focus=".*"` with `--e2e-skip="\[Flaky\]"`). `[Disruptive]` and
`[Slow]` are deliberately NOT skipped — checked against upstream's release-1.36
`test/conformance/testdata/conformance.yaml`, 2 `[Disruptive]` and 6 `[Slow]` specs are
ALSO `[Conformance]`, so skipping them would silently drop conformance coverage that
`--mode=certified-conformance` does exercise. Surfaces plain `ginkgo.It` specs (e.g. SSA
field-manager tests) that certified-conformance never exercises. This is a periodic
discovery / perf-baseline run, NOT a per-PR gate —
**wall-clock is ~6-12h, vs certified's ~25min** (PR #966 made ginkgo's `--procs=16`
the default, replacing a silently-serial certified-conformance path). Only run it
when explicitly asked to.

Mutually exclusive with `--focus` (the two are conceptually opposite — narrow vs. widen —
so combining them errors out rather than silently picking one). Composes with
`--stack-only` the same way `--focus` does: `--stack-only` wins and `--all-e2e` is ignored
(warning printed to stderr).

**Expect a large number of new failures on the FIRST such run** — mostly legitimate
discovery of code paths certified-conformance never touched, with some lima-precondition
noise mixed in. Triage of those failures is a separate initiative from running the flag.

```bash
scripts/conformance/run-all.sh --vm <VM> --port <PORT> --kubelet-port <KUBELET_PORT> --all-e2e
```

---

## Allocation profiling — `--profile` / `--dhat-depth`

`--profile` rebuilds `u7s-apiserver` with `--features dhat` before stack bring-up and
runs the conformance workload under dhat's allocation profiler. **It is not free, and
the cost depends on `--dhat-depth`** (the number of backtrace frames dhat keeps per
allocation site; forwarded to the apiserver as `U7S_DHAT_BACKTRACE_DEPTH`, defaulting
to 10 when omitted):

| config            | suite time | peak apiserver RSS |
|-------------------|-----------|---------------------|
| no profile        | 1524 s    | 137 MB              |
| `--profile` depth 10 (default) | 1721 s (+13%) | 198 MB |
| `--profile --dhat-depth 50`    | 2774 s (+82%) | 573 MB |

(figures from bd memory `conformance-suite-wall-clock-budget`)

**A bare `--profile` (no `--focus`) runs the FULL suite under dhat and prints a
wall-clock warning to stderr** — even at the default depth 10 it risks exceeding the
~25 min un-profiled budget, and at depth 50 it very likely will. Reserve
`--dhat-depth 50` (or higher) for a `--focus`-scoped investigation, not a full-suite
run:

```bash
scripts/conformance/run-all.sh --vm <VM> --port <PORT> --kubelet-port <KUBELET_PORT> \
  --profile --dhat-depth 50 --focus "<FOCUS>"
```

Mutually exclusive with `--binary` (the whole point of `--profile` is the
`--features dhat` rebuild). See `run-all.sh`'s own `--profile`/`--dhat-depth` doc
comments for the heap-file relocation and SIGTERM-flush mechanics.

---

## Stack-only mode — live stack without sonobuoy

Use `--stack-only` to bring up steps 1–5 (build, apiserver, kubelet, KCM, scheduler)
and then exit, leaving the stack up for kubectl or direct-DB investigation during the task (the Final step still reaps it and stops the VM). Step 6
(sonobuoy) is skipped entirely — no sonobuoy pod is launched.

This is the correct tool when you want to inspect cluster state, run kubectl commands
manually, or debug the API surface without waiting for sonobuoy. It avoids accidentally
triggering the full ~25min suite (PR #966's `--procs=16` default — was silently serial
before that). **Use `--stack-only` even for "does the stack come up?"
reproduction/verification runs** — do NOT run a bare `run-all.sh` just to see the
bring-up succeed, because once bring-up succeeds a bare run continues straight into the
full sonobuoy suite.

```bash
# first time (reset + stack-only):
scripts/conformance/run-all.sh \
  --vm           <VM> \
  --port         <PORT> \
  --kubelet-port <KUBELET_PORT> \
  --reset \
  --stack-only

# subsequent (reuse stack):
scripts/conformance/run-all.sh \
  --vm           <VM> \
  --port         <PORT> \
  --kubelet-port <KUBELET_PORT> \
  --stack-only
```

After the run completes, the stack is accessible:
```bash
kubectl --kubeconfig temp/u7s/kubeconfig get nodes
kubectl --kubeconfig temp/u7s/kubeconfig get pods -A
```

If `--focus` and `--stack-only` are both passed, `--focus` is ignored (warning printed to
stderr) and the stack is brought up without sonobuoy. `--all-e2e` and `--stack-only`
compose the same way (`--all-e2e` ignored, warning printed to stderr).

---

## Dual-stack rig — `--dual-stack` (opt-in)

`run-all.sh` / `lima-start.sh` / `add-node.sh` accept `--dual-stack`. Lima's user-v2
switch forwards IPv6 unicast between VMs but gives no routable v6 address and drops
multicast, so NDP does not work: each VM gets a static ULA `fd85:0:0:1::<id>/64`
(`_lib.sh` `lan_v6_addr_for`: `lima-node`=1, `lima-node-N`=N, `lima-node-smoke`=100)
and a permanent `ip -6 neigh` entry for every peer VM on the same network. The ULA is
also the kubelet's 2nd `--node-ip`. State lives in `/usr/local/sbin/u7s-lan-v6` +
`u7s-lan-v6.service` (enabled, oneshot), so it survives VM reboots; every
`lima-start.sh`/`add-node.sh` run rewrites it for the current mesh (idempotent). Without
the flag the rig is unchanged (per-node `fd85:<n>::1`, no peer reachability).
Pass `--dual-stack` to every node of a stack, and put both on the same `--network`.

`--dual-stack` also makes the cluster dual-stack, mirroring install.sh's
conventions: pod CIDRs `10.244.0.0/16,fd00:244::/56` (KCM per-family node masks
/24 and /64, flannel `IPv6Network`, kube-proxy dual `clusterCIDR`), Service CIDRs
`10.96.0.0/12,fd00:96::/108` (default for `run-all.sh --dual-stack` when
`--service-cidr` is omitted), and CoreDNS with a second VIP `fd00:96::a`.

Verified on a two-node pair: node v6 InternalIPs, VM<->VM v6 ping/TCP, dual
podCIDRs and pod IPs, cross-node pod-to-pod over v4 and v6, a
`RequireDualStack` Service reachable per family from a pod on the other node,
CoreDNS A and AAAA, and `--focus '\[Feature:IPv6DualStack\]'` 10/10. Not exercisable: Mac<->VM v6 (the host apiserver reaches VMs over
IPv4 port-forwards; user-v2 gives the host no v6 path) and any external v6 reachability
(GCP only).

Verify two running same-network VMs with
`scripts/conformance/dualstack-smoke.sh <vm-a> <vm-b>` (ping6, TCP, re-seed, unit
restore).

---

## Testing `scripts/install.sh` on a rig VM

Never run install.sh on a rig VM by hand: the rig leaves
`/etc/systemd/system/kubelet.service.d/u7s.conf` (re-written on every VM boot) and
`kube-proxy.service` behind, and the drop-in's `ExecStart=` silently replaces install.sh's
kubelet. Use
```bash
scripts/conformance/lima-install-test.sh --vm <VM> -- --tarball <path under ~> [install.sh args]
```
It unrigs, aborts if the drop-in is still present, then runs this checkout's install.sh as
root. Afterwards `run-all.sh --stack-only` re-rigs the VM.

---

## Release sign-off — `run-all.sh --install`

The host rig (everything above) is the dev loop; its PASS is not a delivered-behaviour PASS
(apiserver on the Mac, rig-only add-ons). `--install` runs what
a user gets: it builds an arm64 tarball from the worktree (`scripts/release-gate/build-arm64-tarball.sh`),
provisions the VM (golden clone), runs the real `scripts/install.sh --tarball` on it,
tunnels the VM's apiserver to `127.0.0.1:<PORT>` over ssh, applies the rig-only add-ons
(kube-network-policies, metrics-server, external-snapshotter — labelled
`u7s.io/conformance-rig-only=true`, never in `manifests/`), then runs sonobuoy.

```bash
scripts/conformance/run-all.sh --install --reset --stack-only --vm <VM> --port <PORT> --kubelet-port <KUBELET_PORT>
scripts/conformance/run-all.sh --install --vm <VM> --port <PORT> --kubelet-port <KUBELET_PORT> --focus "<FOCUS>"
```

- Use `--reset` for sign-off: without it an existing VM is unrigged and install.sh is re-run
  on it (an in-place upgrade, not a first install).
- Without `--reset`, a VM (`--vm` and every `--extra-node`) left in host-rig state (the rig's
  `kubelet.service.d/u7s.conf` drop-in, or the legacy `kube-proxy.service`) is unrigged
  automatically with `lima-unrig.sh` before the build, and the host rig's processes are reaped;
  a probe or unrig failure aborts the run. Never clear it by hand.
- `--focus`, `--stack-only`, `--all-e2e`, `--procs`, `--k8s-version`, `--network` work as
  on the rig; a bare run is the full suite. Host-rig-only options (`--binary`, `--profile`,
  `--pki-test-*`, `--extra-node`, `--dual-stack`, `--embedded-scheduler`, ...) are rejected.
- `-v` puts the (tiered) `RUST_LOG` into a harness-written systemd drop-in on
  `u7s-apiserver`; install.sh has no debug hook.
- Archives: every `temp/e2e/<run>/` has `run-meta` (`topology=install` or `topology=host-rig`;
  install archives also list the rig-only add-ons). `host-logs/` has `u7s-apiserver.log`,
  `u7s-kcm.log`, `kubelet.log`, `crio.log` from the VM journal.
- Kubeconfig is `<workdir>/kubeconfig` as usual. The only host process is the ssh tunnel
  (`<workdir>/install-tunnel.pid`).
- Teardown, before the slot goes back to the host rig (install.sh leaves `u7s-apiserver`,
  `u7s-kcm` and `u7s-kcm-restart.path` enabled; a host-rig run on top of them fails with
  "node has no IPv4 podCIDR"). Either delete the VM:
  `scripts/conformance/reset.sh --vm <VM> --workdir ./temp/u7s`, or keep it:
  `scripts/conformance/install-teardown.sh --vm <VM> --workdir ./temp/u7s` (stops, disables
  and removes every u7s unit, wipes install state and pods, kills the tunnel). Then
  `limactl stop <VM>`. `reset.sh --host-only` alone only reaps the tunnel, never the VM's units.

## Step 1 — Build (individual, for partial restarts only)

Build from the worktree's `Cargo.toml` into the worktree's own `target/`:

```bash
cargo build -p u7s-apiserver --release \
  --manifest-path Cargo.toml \
  --target-dir    target
```

Binary: `target/release/u7s-apiserver`. The worktree `target/` is gitignored.

---

## Step 2 — Start apiserver (individual, for partial restarts only)

```bash
scripts/u7s-start.sh \
  --vm           <VM> \
  --port         <PORT> \
  --kubelet-port <KUBELET_PORT> \
  --binary target/release/u7s-apiserver \
  --background

# Kubeconfig written to temp/u7s/ (default):
kubectl --kubeconfig temp/u7s/kubeconfig get namespaces
```

`u7s-start.sh` generates the CA, writes kubeconfig (with `127.0.0.1:<PORT>` as the
server address), and starts konnectivity-server. To start fully fresh, delete `temp/u7s/`.

---

## Step 3 — Connect kubelet

```bash
scripts/conformance/lima-start.sh \
  --vm           <VM> \
  --port         <PORT> \
  --kubelet-port <KUBELET_PORT>
```

This provisions the VM (if needed) or reconnects the kubelet. The kubelet joins through
install.sh's CSR flow, which needs KCM to approve and sign: `run-all.sh` passes `--with-kcm`
so lima-start.sh runs step 4 itself first; a standalone run must start KCM (step 4) beforehand
or the join times out. Handles:
- Rewriting `<IP>` → `host.lima.internal` in the kubelet kubeconfig
- Kubelet serving cert signed by the cluster CA
- konnectivity-agent pod (mTLS)
- every shipped `manifests/*.yaml` (flannel, kube-proxy, beep, CoreDNS) staged into the
  apiserver's well-known folder through install.sh's renderer and applied via SIGHUP
- iptables DNAT for ClusterIP `10.96.0.1:443` → host apiserver

Wait for node Ready (up to 60s):
```bash
kubectl --kubeconfig temp/u7s/kubeconfig get nodes
# <VM> should appear as Ready
```

If the node does not register:
```bash
limactl shell <VM> sudo journalctl -u kubelet --no-pager --utc -n 30
```

### VM bring-up stalls — ARP/usernet socket failure (per-VM recovery)

Symptom: `limactl shell <VM> ip neigh show 192.168.104.2` shows the gateway as
`INCOMPLETE`, or `ping 192.168.104.2` from inside the VM returns `Destination Host
Unreachable`, or bring-up stalls for 5+ min at hostagent `wait_port` with `dial
unix .../_networks/user-v2/user-v2_ep.sock: connect: no such file or directory`.
Root cause: a defect in Lima's shared `limactl usernet` daemon matching upstream
containers/gvisor-tap-vsock PR #613, not yet in any shipped Lima release — see bd
memory `lima-usernet-arp-defect-root-cause-gvisor-tap-vsock-pr-613-not-yet-in-any-lima-release`.

Recovery for **YOUR OWN VM only**:
```bash
limactl stop --force <VM>
limactl start <VM>
```
Verify: `limactl shell <VM> ip neigh show 192.168.104.2` → `REACHABLE`.

This does NOT touch the shared usernet daemon and does NOT affect other in-flight
VMs — safe to run autonomously even with 3+ other workers live. Do not touch the
shared daemon or any VM other than your own. See bd memory
`limactl-stop-force-plus-start-recovers-per-vm-from-o61zz` for the full mitigation
record.

When citing this defect in your report, include the `ip neigh show`/`ping`
evidence above and confirm the actual stuck operation (not just the ARP table)
resumed afterward — e.g. `kubectl get nodes` shows `Ready`. This keeps the known
mitigation trustworthy and keeps our signal on how often this real bug actually
recurs accurate.

---

## Step 4 — Start KCM

```bash
scripts/conformance/04-start-kcm.sh \
  --vm   <VM> \
  --port <PORT>
```

Downloads KCM binary if needed (cached at `~/.cache/u7s/kcm/`).

Verify:
```bash
limactl shell <VM> pgrep -a kube-controller-manager
limactl shell <VM> tail -5 /tmp/kcm.log
```

---

## Step 5 — Verify cluster health

```bash
KCF=temp/u7s/kubeconfig
kubectl --kubeconfig "$KCF" get nodes          # <VM> Ready
kubectl --kubeconfig "$KCF" get pods -A        # konnectivity-agent Running
limactl shell <VM> pgrep -a kube-controller    # KCM alive
```

---

## Step 6 — Fast kubectl iteration (DIAGNOSE HERE, not on sonobuoy)

This is where you spend almost all diagnostic time. A `sonobuoy --focus` run is
10+ min and can hang to 25 (watchdog reaps the test namespace at 10 min, ginkgo
then flails against the dead namespace). kubectl answers the same question in
seconds. Read the failing test's source to learn its exact API sequence, then
reproduce it here.

### Upstream source — three rules

Upstream Kubernetes source (e2e test bodies, controllers, API types) is NOT in
this repo. When you need it:

1. **Stay inside the repo.** Never `find /`, never read or write outside the
   worktree, never stash upstream source in `/tmp`. The only place upstream
   source belongs is `temp/research/` (see rule 2).
2. **`temp/research/` is the upstream cache** (gitignored). Read from it, and
   write any upstream file you fetch INTO it — never elsewhere. It is not
   present in fresh worker worktrees (gitignored → not checked out); if you are
   a worker and need a file that lives in the mayor's `temp/research/`, ask the
   mayor to copy it into your worktree rather than fetching your own divergent
   copy or reaching into the mayor checkout.
3. **Pin to the latest Kubernetes version: `1.37.3`** (as of 2026-09). Use
   branch `release-1.37` for raw GitHub fetches and reference 1.37.3 API/test
   semantics — not an older minor. Only deviate if a run's `serverversion.json`
   explicitly shows a different client version for that specific run.

### Locating the failing test's source (do NOT hunt for it)

Do NOT search the sonobuoy archive, `temp/e2e/`, or the workspace for the test
body — the e2e test source is upstream Go, not in this repo or the run archive.
Two places only, in this order:

1. **`temp/research/` first** (gitignored; already holds curated upstream k8s
   source — test bodies like `statefulset_e2e.go` / `webhook-test.go`, plus
   controllers like `kcm_job_controller.go`). `ls temp/research/` and grep it for
   the test name or a distinctive assertion string. If the file is there, Read it.
2. **Otherwise fetch it once with `gh api`/`curl`** (never `WebFetch` — blocked
   for workers) and cache it into `temp/research/`. The failure line in `e2e.txt`
   names the file+line, e.g. `k8s.io/kubernetes/test/e2e/node/pods.go:530` →
   `gh api -H "Accept: application/vnd.github.raw" "/repos/kubernetes/kubernetes/contents/test/e2e/node/pods.go?ref=release-1.37"`
   (pin the branch to `release-1.37` per the version rule above). Fetch the
   whole file in that one call, then use shell `grep` (via Bash) / `Read` for
   anything else you need from it — don't re-fetch per symbol. Read the
   function around the cited line to get the exact create→update→assert
   sequence.

Never reconstruct the test from the failure message alone — the assertion text
(`Expected 2 to be equivalent to 1`) is meaningless without the surrounding
sequence (e.g. that the `2` came from a no-op update that must not have bumped).

```bash
kubectl --kubeconfig temp/u7s/kubeconfig apply -f - <<'EOF'
# ... minimal YAML reproducing what the test does ...
EOF

kubectl --kubeconfig temp/u7s/kubeconfig get pods -w --request-timeout=60s
# inspect exact state: get -o yaml / -o jsonpath; check GC by deleting and watching
# check controller behaviour (Job/GC/SA/endpoint controllers live in KCM):
limactl shell <VM> sudo tail -50 /tmp/kcm.log     # rv mismatch, nil panics, sync errors
```

Run sonobuoy ONLY as the final pass/fail gate, after kubectl confirms the fix.
When you do, read the result from
`temp/e2e/<run>/podlogs/sonobuoy/<...>/logs/e2e.txt` (the full test timeline) —
NOT `plugins/e2e/results/global/e2e.log`, which omits the test body.

### The `--focus` gate BLOCKS — scope it slim, or background it (do NOT busy-poll)

`run-all.sh --focus` runs `sonobuoy run --wait` (`06-run-sonobuoy.sh`), so the
command **blocks until the e2e binary exits and returns the result then** — you
do NOT need to poll for completion. Two ways to run it, by expected duration:

- **Slim focus (finishes < 10 min) → run it foreground, bare.** Scope the regex
  to the SPECIFIC failing test(s), e.g. `--focus "Guestbook application should
  create and stop"`, NOT a whole area like `--focus "Kubectl client"` (that
  matches dozens of tests, ~15 min). A slim focus keeps iteration fast and
  finishes inside the foreground timeout. To pin to exactly ONE test, use its
  FULL name as the focus, e.g.
  `--focus "[sig-node] Pods Extended (pod generation) Pod Generation pod generation should start at 1 and increment per update"`
  (the full test name from `e2e.txt` / the JUnit XML; ginkgo focus is a regex, so
  a complete name matches that one test).

  **But the ACCEPTANCE GATE is the focus you were DISPATCHED with, not the one you
  narrowed to.** Zooming into one test is for fast ITERATION only. A bead that
  covers a cluster (e.g. all `Kubectl client` create/replace tests, or all
  `pod generation` tests) is NOT discharged by one narrowed test going green —
  the other tests in the cluster may still fail. Before you close the bead / claim
  success, re-run the FINAL gate against the ORIGINAL dispatch focus and confirm
  the whole set passes (read `e2e.txt`). Report the pass line for the dispatch
  focus, not just your zoomed-in one.
- **A run that will exceed ~10 min → launch it as a BACKGROUND job**
  (`run_in_background: true` on the bare `scripts/conformance/run-all.sh …`
  command — the background flag is a tool parameter, not a command suffix, so it
  stays allowlist-safe). The foreground Bash timeout is capped at **10 min
  (600000 ms) and cannot be raised** — a longer run will time out mid-flight and
  return nothing. A background job detaches, survives past 10 min, and notifies
  you when it exits; then read `e2e.txt`.

**Never** hand-roll a `kubectl get pods -n sonobuoy` wait loop to watch a run
finish, and never launch a second `--focus` run while one is going. If a
foreground `--focus` call returns without a result, it TIMED OUT (run too long) —
re-run it in the background or narrow the focus; do not start polling.

**Cancelling the Bash call does NOT cancel the sonobuoy run.** sonobuoy runs
inside the VM; killing/timing-out the host-side `run-all.sh` command (or a Ctrl-C
equivalent) leaves the e2e job still executing in the VM — which is why polling
still shows live pods, and why a second `--focus` then collides with the first.
To actually stop a run (before re-running, or to abort), delete it IN THE VM
against the in-VM kubeconfig (the same command the script uses for pre-run
cleanup):

```bash
limactl shell <VM> sudo sonobuoy delete --all --wait --kubeconfig /tmp/sonobuoy-kubeconfig
```

Note `/tmp/sonobuoy-kubeconfig` is the VM-side kubeconfig the script copies in —
NOT the host's `temp/u7s/kubeconfig`. A fresh `run-all.sh --focus` (or `--reset`)
runs this delete automatically before starting, so you only need it by hand when
you interrupted a run and want to re-issue one, or to abort without re-running.

**`kubectl` itself is never installed inside the Lima VM — do not look for it
there.** The `limactl shell <VM> sudo sonobuoy ... --kubeconfig /tmp/sonobuoy-kubeconfig`
pattern above is specific to the `sonobuoy` CLI binary, which the script installs
in-VM; it is not a general "kubectl runs in the VM" pattern. To inspect ANY cluster
resource — including sonobuoy's own e2e pod, mid-run — use the normal host-side
`kubectl --kubeconfig temp/u7s/kubeconfig ...` from your worktree, e.g.
`kubectl --kubeconfig temp/u7s/kubeconfig logs -n sonobuoy -l component=sonobuoy,tier=analysis -c e2e --tail=15`.
It reaches the same apiserver either way. If a `limactl shell <VM> ... kubectl ...`
command fails, that is the signal you took the wrong path — switch to the host-side
form rather than hunting for a kubectl binary inside the VM (there isn't one).

### Beta-gated specs and `--unsafe-focus`

A bare `--focus '<regex>'` can report **`Will run 0 of 7579 specs`** even when the
regex is correct — do not conclude "no matching specs" from a zero count alone.
`06-run-sonobuoy.sh`'s `FEATUREGATE_LABEL_FILTER` (currently `'FeatureGate:
isSubsetOf {VolumeAttributesClass}'`) is applied on top of every `--focus` run and
silently excludes any Beta- or Alpha-gated spec whose FeatureGate isn't in that
allow-set — the regex matched, the filter just discarded the match downstream.

Two scouts hit this independently in the same session (ClusterTrustBundle/
PodCertificate, and APF/CLE) — both saw the 0-of-7579 report on a correct regex
before finding the cause.

**Diagnostic flow when `--focus` reports zero matches:**
1. Is the regex correct? (grep the upstream test file for the exact `ginkgo.It`
   text — see "Locating the failing test's source" above.)
2. Is the feature Beta or Alpha as of the pinned upstream (`1.37.3`)? (check the
   API group version — `v1alpha1`/`v1beta1` vs `v1` — or bd memories for
   feature-gate status.)
3. If either might be true, re-run with `--unsafe-focus` added — it wipes the
   FeatureGate label-filter (and the `[Flaky]` skip) for that invocation and
   exposes the true PASS/FAIL/SKIP count:
   ```bash
   scripts/conformance/run-all.sh --vm <VM> --port <PORT> --kubelet-port <KUBELET_PORT> --focus "<FOCUS>" --unsafe-focus
   ```

`--unsafe-focus` only has an effect combined with `--focus`; it is a no-op with a
bare run or `--all-e2e` (both already apply both filters unconditionally). It is
an opt-in escape hatch, not a new default — the FeatureGate filter also exists to
stop a named test from accidentally re-triggering a known-crashing Beta spec; see
`run-all.sh`'s own `--unsafe-focus` doc comment for specifics.

---

## Known behaviours (not bugs)

- DaemonSet pod soft delete to hard delete takes ~2.2 s: kubelet's 2 s minimum grace period plus housekeeping cadence. Not a store bug; do not "fix" it in the apiserver.
- Under the full conformance suite, kube-proxy `syncProxyRules` grows from 45-70 ms to ~39 s, with 90 s+ windows of no progress. Cause is guest CPU starvation, not the algorithm.
- The Lima fleet is 6 VMs x 8 vCPU = 48 vCPU on 12 physical host cores (4x oversubscribed; host load average 13-18 under concurrent use), so expect scheduling pressure when several slots run at once.

---

## Logs

| Component           | Where                                                          |
|---------------------|----------------------------------------------------------------|
| apiserver           | `temp/u7s/apiserver.log`                           |
| scheduler           | `temp/u7s/scheduler.log`                           |
| konnectivity-server | `temp/u7s/konnectivity-server.log`                 |
| KCM                 | `limactl shell <VM> tail -f /tmp/kcm.log`                     |
| kubelet             | `limactl shell <VM> sudo journalctl -u kubelet --utc -n 50`   |
| konnectivity-agent  | `kubectl --kubeconfig temp/u7s/kubeconfig logs -n kube-system konnectivity-agent` |

Host-side components (apiserver, scheduler, konnectivity-server) log to `temp/u7s/*.log`; in-VM components (KCM, kubelet) require `limactl shell <VM>` access.

apiserver.log and scheduler.log are always UTC (Rust `tracing` default). `<TIMESTAMP>`
in run-dir names (below) is also UTC. The VM's system timezone is whatever the host's
is (e.g. JST) — `journalctl` without `--utc` renders its own prefix in that local time,
so always pass `--utc` when reading the journal by hand or the wrapper prefix will be
hours off from apiserver.log. Note this only fixes the journal wrapper's own prefix:
klog itself has no UTC option, so the *embedded* `I0725 HH:MM:SS...` line inside
kubelet.log, and all of kcm.log / konnectivity-server.log (also klog), still render in
whatever timezone their own process considers local — don't assume they're UTC just
because the surrounding journal prefix now is.

After a sonobuoy run completes, `06-run-sonobuoy.sh` automatically collects all logs into
`temp/e2e/<TIMESTAMP>-<FOCUS>/host-logs/`: `apiserver.log`, `scheduler.log`,
`konnectivity-server.log`, `kcm.log` (from in-VM `/tmp/kcm.log`), and `kubelet.log`
(from `journalctl -u kubelet --no-pager --utc` — captures the full boot history,
including any crash-loops). To collect manually (e.g. after a `--stack-only` run):
```bash
limactl shell <VM> sudo journalctl -u kubelet --no-pager --utc > kubelet.log
```

---

## Worktree removal — evacuate artifacts first (mayor)

`git worktree remove --force` deletes the entire subtree, gitignored files
(`temp/e2e/`, `temp/profile/`) and unpushed `ai/findings/` docs included —
there is no recovery once it runs.

Workers evacuate their own archives (dispatch-template "Final step"). As a
backstop, before removing a worktree the mayor checks it for un-evacuated
archives and copies any it finds to the same path under `<MAYOR_CHECKOUT>`,
then confirms with `ls -la`. See bd memory
`evacuate-worker-run-artifacts-before-worktree-removal` for the casualty history.
