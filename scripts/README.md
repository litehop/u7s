# scripts/

Development, testing, and CI tooling for u7s. Requires a working Rust toolchain, `curl`, and (for lima scripts) `limactl`.

## Local kubelet workflow

Full end-to-end: u7s on the Mac host, kubelet inside a lima VM.

```bash
# 1. Build
cargo build --release -p u7s-apiserver

# 2. Start apiserver (state persists in ./temp/u7s/ relative to CWD)
scripts/u7s-start.sh
# → prints: export KUBECONFIG=./temp/u7s/kubeconfig

# 3. In a second terminal — start kcm (runs inside the Lima VM; downloaded on first run,
#    cached in ~/.cache/u7s/kcm/) and join the kubelet. --with-kcm is required: the
#    kubelet identity is a CSR that kcm signs.
export KUBECONFIG=./temp/u7s/kubeconfig
scripts/conformance/lima-start.sh --with-kcm
# → waits for lima-node to appear in kubectl get nodes

# 4. Verify
kubectl get nodes
kubectl get pods -A
```

**Re-joining after a server restart:** Just re-run `scripts/conformance/lima-start.sh --with-kcm` — it rewrites the kubeconfig in the VM and restarts kubelet. The CA is stable across restarts so no re-provisioning is needed.

**Full reset** (rotates CA — kubelet must re-join; wipes `./temp/u7s/` in CWD):
```bash
scripts/u7s-start.sh --reset
export KUBECONFIG=./temp/u7s/kubeconfig
scripts/conformance/lima-start.sh --with-kcm
```

**VM re-provisioning** (slow, ~5 min — only needed once or if VM is broken):
```bash
limactl delete lima-node
scripts/conformance/lima-start.sh   # provisions fresh VM then joins
```

---

## u7s-start.sh — Start the apiserver for local development

Builds are handled by the caller (`cargo build --release`). This script only starts the server, waits for the port to open, and prints the `KUBECONFIG` export line.

State lives in `./temp/u7s/` relative to CWD (gitignored). The CA and SA keys persist across restarts so kubelets stay joined without re-provisioning.

```bash
scripts/u7s-start.sh             # start (errors if port 6443 already in use)
scripts/u7s-start.sh --reset     # wipe state and start fresh
scripts/u7s-start.sh --background  # start backgrounded (logs to file; reuses if port in use)
```

## scripts/conformance/ — Automated sonobuoy conformance orchestration

Numbered scripts that run the full conformance sequence end-to-end. Each step
can be run individually or via the top-level `run-all.sh` orchestrator.

```bash
# Full run (all 6 steps):
scripts/conformance/run-all.sh

# Narrow to a specific test area:
scripts/conformance/run-all.sh --focus "ConfigMap"

# Or run steps individually:
scripts/conformance/01-build.sh
scripts/conformance/02-start-apiserver.sh   # starts apiserver backgrounded; logs to ./temp/u7s/apiserver.log (relative to CWD)
export KUBECONFIG=./temp/u7s/kubeconfig
scripts/conformance/lima-start.sh --with-kcm
scripts/conformance/05-start-scheduler.sh
scripts/conformance/06-run-sonobuoy.sh [--focus <regex>]
```

| Script | What it does |
|---|---|
| `01-build.sh` | `cargo build --release -p u7s-apiserver -p u7s-scheduler` |
| `02-start-apiserver.sh` | Delegates to `scripts/u7s-start.sh --background`; exports KUBECONFIG |
| `lima-start.sh` | Provisions/starts the lima VM and joins its kubelet to u7s; `--with-kcm` also starts kube-controller-manager (needed to sign the kubelet identity) |
| `04-start-kcm.sh` | Downloads (if needed) and starts kube-controller-manager inside the lima VM |
| `05-start-scheduler.sh` | Starts u7s-scheduler on the host (backgrounded) |
| `06-run-sonobuoy.sh` | Runs sonobuoy conformance tests inside the lima VM; supports `--focus` |
| `run-all.sh` | Top-level orchestrator: sources step 02 so KUBECONFIG propagates, runs all steps |

`06-run-sonobuoy.sh` exit codes: `0` clean, `10` spec failures (results retrieved), any other non-zero = infrastructure failure.

`U7S_SUITE_TIMEOUT_S` overrides the ginkgo suite cap (default 5400s for a full or storage-focused run, 3600s otherwise); sonobuoy's `--timeout` is the cap + 600s. Must be a positive integer; anything else exits 1 before any VM work starts.

**KUBECONFIG propagation:** `run-all.sh` sources `02-start-apiserver.sh` so the
`KUBECONFIG` export is visible to subsequent steps. When running steps individually,
export it manually after step 02.

---

## assert-worktree-boundary.sh — Worktree boundary guard (PreToolUse hook)

Blocks Edit/Write calls targeting files outside the current git worktree root. Registered as a `PreToolUse` hook in `.claude/settings.json` — not intended for direct invocation.

## create-worktree.sh — Worker worktree setup (WorktreeCreate hook)

Creates worker worktrees at `ai/worktrees/` instead of the default `.claude/worktrees/`, and copies gitignored config files (`.beads-credential-key`, `.claude/settings.json`) into the new worktree. Registered as a `WorktreeCreate` hook — not intended for direct invocation.

## bench-latency.sh — Request latency report

Starts the server and fires 100 sequential GET /api requests, reporting p50 and p99 wall-clock latency. Results are saved to `ai/perf/` as a timestamped text file.

```bash
bash scripts/bench-latency.sh
```

**What it does:**
1. Builds and starts the server in a temp directory with a static token-auth file
2. Fires 100 sequential `curl` requests to `https://127.0.0.1:6443/api`
3. Computes p50 and p99 from `curl --write-out '%{time_total}'` output using `sort` + `awk`
4. Prints `p50: Xms  p99: Yms`
5. Saves the full results to `ai/perf/latency-YYYYMMDD-HHMMSS.txt`

**No CI threshold:** latency varies too much between environments (CI runners vs. local dev). Results are saved as artifacts for trend tracking but do not gate CI.

---

## Troubleshooting

### `openssl s_client` prints "certificate signature failure" — false alarm

**Symptom:** Running `openssl s_client -connect 127.0.0.1:6443` (or `host.lima.internal:6443`) from inside the Lima VM prints an error like:

```
verify error:num=1:X509_V_ERR_UNSPECIFIED:unspecified certificate verification error
...
certificate signature failure
```

**This is a false alarm.** The certificate and server are fine.

**Root cause:** The apiserver serves only TLS 1.3 with the `X25519MLKEM768` post-quantum key exchange and refuses every other client (log: `TLS accept error: ... NoKxGroupsInCommon`). OpenSSL before 3.5 (Ubuntu 22.04/24.04 ship 3.0.x), LibreSSL and macOS SecureTransport (`/usr/bin/curl`, `/usr/bin/openssl`) cannot offer it, so the handshake fails and is misreported as a certificate error. The 26.04 Lima VMs ship OpenSSL 3.5, whose `curl` and `openssl s_client` work.

**Verification:** Go clients (kubelet, kcm, kubectl) use a modern TLS implementation and connect successfully. Use these instead:

```bash
# Correct diagnostic — if this works, the server and cert are fine:
kubectl get namespaces
curl --cacert ./temp/u7s/ca.crt https://127.0.0.1:6443/version   # ./temp/u7s/ relative to CWD; /api needs credentials (anonymous discovery is 403)
```
