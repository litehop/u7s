#!/usr/bin/env bash
# Full conformance run orchestrator.
#
# Runs all numbered steps in order:
#   01-build.sh            — build u7s-apiserver
#   02-start-apiserver.sh  — start apiserver (or reuse running instance)
#   lima-start.sh          — provision lima VM and join kubelet
#   04-start-kcm.sh        — start kube-controller-manager inside lima VM
#   05-start-scheduler.sh  — start u7s-scheduler on the host (skipped if
#                            --embedded-scheduler true, see below)
#   06-run-sonobuoy.sh     — run sonobuoy and print results
#
# Usage:
#   scripts/conformance/run-all.sh [--reset] [--focus <regex>] [--unsafe-focus] [--all-e2e]
#                                  [--stack-only] [--keep-store] [--vm <name>] [--network <name>]
#                                  [--binary <path>] [--port <N>] [--workdir <path>]
#                                  [--konnectivity-server-port <N>] [--procs <N>]
#                                  [--k8s-version <ver>]
#                                  [--extra-node <vm>] [--extra-kubelet-port <N>]
#                                  [--embedded-scheduler <true|false>]
#                                  [--service-cidr <cidr>[,<cidr>]] [--pod-cidr <ipv4-cidr>]
#                                  [--kcm-mode R|T] [--rust-kcm]
#
#   --kcm-mode  R = shipped KCM, T = trimmed --controllers (kcm-mode.sh). With --install it is applied
#                after bring-up and before sonobuoy; on the host rig 04-start-kcm.sh starts KCM
#                trimmed. The effective flag lands in the run archive as kcm-mode.txt and
#                run-meta. Default: shipped KCM, untouched.
#   --rust-kcm  Host rig only. Builds u7s-kcm for the VM and runs it beside the Go KCM; it owns the
#                controllers named in kcm-ported-controllers.txt, which Go's --controllers excludes.
#                The list lands in run-meta as kcm_ported_controllers (empty = pure Go). Not for --install.
#   --install    Release sign-off path: instead of the host rig, build an arm64 tarball
#                from this checkout, run the real scripts/install.sh on the VM, tunnel
#                the VM's apiserver to 127.0.0.1:<--port>, apply the rig-only add-ons
#                (labelled u7s.io/conformance-rig-only=true; install.sh does not ship
#                them), then run sonobuoy. Delegates to install-run.sh. Works with
#                --reset, --focus, --all-e2e, --stack-only, --vm, --port, --kubelet-port,
#                --network, --procs, --k8s-version, -v (RUST_LOG goes to a systemd
#                drop-in on u7s-apiserver). --extra-node/--extra-kubelet-port make it a
#                2-node cluster: the 2nd VM joins through install.sh --mint-join-token /
#                --join (no host-rig add-node.sh). Host-rig-only options (--binary,
#                --profile, --pki-test-*, --dual-stack, --embedded-scheduler,
#                --service-cidr, --pod-cidr, ...) are
#                rejected. Every run archive carries run-meta with topology=install
#                and nodes=<count>
#                (host-rig on the default path). Tear down with
#                scripts/conformance/reset.sh --vm <vm> --workdir <workdir> (deletes the
#                VM), then nothing else is left on the host.
#
#   Rig-only: the rig applies kube-network-policies, metrics-server and external-snapshotter.
#   u7s ships none of them; dependent specs pass only with them. See
#   docs/dev-setup.md "Rig-only add-ons".
#
#   --embedded-scheduler  Passthrough to u7s-apiserver's own --embedded-scheduler flag:
#                run u7s-scheduler as a supervised task inside the
#                apiserver process instead of the standalone binary Step 5 otherwise
#                starts. Given `true`, Step 5 is skipped entirely (starting the
#                standalone binary too would double-schedule every pod). Default is
#                `true`, as install.sh runs it; `false` runs the standalone binary via
#                Step 5 for debugging the scheduler on its own.
#
#   --reset      Run reset.sh before building — kills host processes, deletes the
#                lima-node VM (and the --extra-node VM too, if one is given on
#                the same command line, so a stale pre-existing extra node is
#                never silently reused on a network config it predates), and
#                wipes ./temp/u7s/ (relative to CWD) for a fully clean run.
#                A re-clone from lima-golden (minutes, no package install); needed only for a cold, broken or
#                unknown-owner VM, or after a golden rebake (lima-golden-bake.sh --force).
#   (default)    Without --reset every run starts from an EMPTY STORE on the kept VM:
#                reset.sh --store-only kills host processes, deletes the apiserver DB,
#                and wipes pod sandboxes and /var/lib/kubelet in the VM
#                (seconds). The CA, kubeconfig and VM survive. Gates then exercise
#                first-boot code (manifest apply, allocators, migrations) that a
#                persisted DB would skip.
#   --keep-store Skip that wipe and reuse the persisted DB and running pods. Only for
#                testing a boot against an existing store (restart/migration paths).
#   --focus      Passed through to sonobuoy to narrow test selection.
#                Also settable via SONOBUOY_FOCUS env var. Mutually exclusive
#                with --all-e2e (error if both given).
#   --unsafe-focus  Escape hatch for --focus only: wipes the FeatureGate
#                label-filter AND the [Flaky] skip for this invocation, so a
#                named test that would otherwise run 0 specs (its FeatureGate
#                label isn't in the allow-set) actually runs. The safe
#                default (bare --focus) keeps both filters applied so naming
#                a known-crashing test (e.g. the Beta-gated
#                HPAConfigurableTolerance spec that crashed vendored kcm 14
#                minutes into a 12.6h --all-e2e run) can't accidentally
#                re-trigger it without deliberate opt-in. Meaningless without
#                --focus -- --all-e2e and the bare certified-conformance run
#                always apply both filters regardless of this flag, so it's a
#                no-op there rather than an error (see 06-run-sonobuoy.sh for
#                the FeatureGate allow-set itself and this no-op-vs-error
#                choice).
#   --all-e2e    Widen sonobuoy beyond the default --mode=certified-conformance
#                (the [Conformance]-tagged subset) to the full e2e ginkgo set via
#                --e2e-focus=".*" --e2e-skip="\[Flaky\]" — a genuine superset of
#                certified-conformance (only upstream's known-unreliable
#                [Flaky] specs are excluded; [Disruptive]/[Slow] are NOT
#                skipped since some of those are also [Conformance], see
#                06-run-sonobuoy.sh). Surfaces plain ginkgo.It specs (e.g. SSA
#                field-manager tests) that certified-conformance never runs.
#                Wall-clock: ~6-12h vs certified's ~25min (PR #966 made
#                ginkgo's --procs=16 the default, replacing a silently-serial
#                certified-conformance path — re-measure if that default
#                ever changes) — a deliberate discovery/perf-baseline run,
#                not a default. Mutually exclusive with --focus (error if both
#                given — they're conceptually opposite: --focus narrows,
#                --all-e2e widens). If --stack-only is also given, --stack-only
#                wins and --all-e2e is ignored (warning printed to stderr), same
#                as --focus's existing interaction with --stack-only.
#   --procs   Ginkgo parallelism (E2E_EXTRA_GINKGO_ARGS=--procs=<N>), forwarded to
#             06-run-sonobuoy.sh's build_filter_args for both the --focus and
#             --all-e2e/certified-conformance paths. Defaults to 16 (unchanged
#             behavior) when omitted. Dial this down (e.g. 4) on memory-constrained
#             VMs — 16 concurrent ginkgo processes each running their own test
#             namespace/pod churn OOMs a 4GiB lima VM under concurrent-load
#             scouting, where --focus's own matched-spec-count was the only
#             (weaker, imprecise) cap on real parallelism.
#   --k8s-version  Overrides the conformance image tag 06-run-sonobuoy.sh passes to
#             `sonobuoy run` as --kube-conformance-image=registry.k8s.io/conformance:v<ver>,
#             mirroring the per-matrix-branch override .github/workflows/e2e-focus.yaml
#             already does inline. Without it, 06-run-sonobuoy.sh's own default applies
#             (unchanged behavior) — this is the only way to run a version other than
#             whatever scripts/conformance/sonobuoy-plugin-e2e.yaml hardcodes.
#   -v, -vv, -vvv  Repeatable-flag tiered debug logging, apt-style (--verbose is
#                kept as an alias for a single -v). -v scopes RUST_LOG to u7s's own
#                crates: u7s_apiserver=debug,u7s_store=debug,u7s_scheduler=debug,info.
#                -vv adds hyper=debug,rustls=debug (connection/handshake detail).
#                -vvv adds h2=debug (full HTTP/2 frame-level tracing). Levels add
#                (e.g. -v -vv == -vvv). A blanket RUST_LOG=debug is NOT the default
#                because it also enables h2's per-frame tracing, which on a real
#                conformance run was 89.9% of a 653MB apiserver.log — burying every
#                u7s debug! call under third-party noise. Any level >= 1 also raises
#                kube-controller-manager to --v=5 and kubelet/CRI-O to debug (see
#                --kcm-v and lima-start.sh's --verbose) — those aren't tiered since
#                they don't have a third-party-noise problem to scope away from.
#   --stack-only Bring up steps 1–5 (build, apiserver, kubelet, KCM, scheduler) and
#                then stop — skip step 6 (sonobuoy). The stack is left running so you
#                can use kubectl or inspect the DB directly. Useful for manual debugging
#                without triggering a sonobuoy run. Note: a bare invocation (no --focus,
#                no --stack-only) runs the FULL conformance suite (~25min at current
#                state — PR #966's --procs=16 default replaced a silently-serial
#                certified-conformance path; re-measure if that default changes).
#                If --focus is also supplied it is ignored (warning printed to stderr).
#   --vm      Lima VM name to use (default: lima-node). Sets U7S_VM_NAME so all
#             child scripts (lima-start, 04-start-kcm, 06-run-sonobuoy) use the
#             same VM. Allows multiple workers to run in parallel against their
#             own isolated VMs. Also settable via U7S_VM_NAME env var.
#   --network Lima network to provision the VM's `networks:` stanza with (default:
#             unset -- lima-start.sh itself falls back to a per-VM-name default,
#             e.g. lima-node-2/3/4 -> user-v2-workers-a, splitting worker VMs
#             across separate networks to reduce shared-usernet-daemon load; see
#             lima-start.sh's own VM_NAME case statement for the full mapping).
#             Forwarded verbatim to lima-start.sh (Step 3) and, if --extra-node is also
#             given, to that node's add-node.sh/lima-start.sh too, so both nodes
#             of a 2-node stack land on the same isolated network instead of a
#             primary on its own network and a peer silently defaulting back to
#             the shared user-v2 (no route between them). See lima-start.sh's own
#             --network for the ARP-flap isolation this exists for (PR #1194).
#             Omitting this on a --reset of a VM previously isolated
#             onto its own network (e.g. lima-node -> user-v2-mayor) silently
#             reprovisions it back onto the shared default network.
#   --dual-stack  Opt-in: give each VM a static ULA in one shared /64 plus static
#             neighbour entries (and use it as the kubelet's 2nd --node-ip), so
#             VM<->VM IPv6 works on Lima's user-v2 network. Also makes the cluster
#             dual-stack (pod/Service CIDRs, KCM, flannel, kube-proxy, CoreDNS).
#             Forwarded to lima-start.sh, 04-start-kcm.sh and add-node.sh.
#             Default rig is unchanged. See
#             ai/prompts/vm-operations.md.
#   --ip      Host IP for the apiserver and konnectivity-server to bind to
#             (default: 127.0.0.1). Set to a loopback alias (e.g. 127.0.0.2) to
#             run multiple workers in parallel without port collisions. Exports
#             U7S_HOST_IP so u7s-start.sh uses the correct address.
#             Also settable via U7S_HOST_IP env var.
#   --binary  Path to the pre-built u7s-apiserver binary. Skips the build step
#             (01-build.sh) and sets U7S_BINARY so u7s-start.sh uses this binary.
#             Useful for running conformance against a worktree build without
#             polluting the main target directory.
#   --port    Apiserver listen port (default: 6443). Forwarded to u7s-start.sh and
#             lima-start.sh via U7S_PORT so both sides use the same port.
#   --kubelet-port  Host-side port the kubelet is reachable on (default: 10250). Must
#             match the lima portForward hostPort for the assigned VM. Forwarded to
#             u7s-start.sh so the apiserver dials the correct port for log/exec/attach.
#   --konnectivity-server-port  Server-facing port for konnectivity-server (default: 8135).
#             Agent/admin/health ports are derived as server_port-3/server_port-2/server_port-1.
#             Per-slot scheme: slot N uses 8135+N*100 (slot1→8235, slot2→8335, …).
#             Forwarded to u7s-start.sh (starts server) and lima-start.sh (agent pod).
#   --workdir Directory for apiserver state (DB, certs, kubeconfig). Forwarded to
#             u7s-start.sh and child scripts. Defaults to ./temp/u7s relative to CWD
#             (the active worktree root when invoked from a worktree).
#   --extra-node <vm>          Join a 2nd VM to the SAME cluster (delegates to
#             add-node.sh, which never touches KCM/scheduler — those run once for
#             the whole cluster). Must be paired with --extra-kubelet-port; absent,
#             the stack stays single-node (today's behavior, unchanged). Works with
#             --stack-only too (brings up a 2-node stack, still skips sonobuoy).
#   --extra-kubelet-port <N>   Host-side kubelet port for the 2nd node (see
#             --kubelet-port). Required together with --extra-node. Passed to the
#             apiserver as --node-kubelet-port at step 2 (before the node joins) so
#             kubectl logs/exec/attach/port-forward against a pod on the 2nd node
#             reach ITS kubelet forward instead of the primary's.
#   --profile  Rebuild u7s-apiserver with --features dhat before stack bring-up so
#             the conformance workload runs under dhat's allocation profiler — no
#             separate manual `cargo build --features dhat` step needed. dhat only
#             flushes its heap JSON from a Drop impl that runs on a graceful exit
#             (main.rs:29-33 catches SIGTERM), so once sonobuoy retrieval + log
#             evacuation finish, run-all.sh sends SIGTERM to the apiserver (plus
#             scheduler and konnectivity-server, for full cleanup) and waits for
#             exit before moving the flushed heap into THIS run's own
#             temp/e2e/<TIMESTAMP>-<slug>/ directory (alongside host-logs/, the
#             sonobuoy tarball, etc.) as dhat-heap-apiserver-<TIMESTAMP>.json — no
#             separate manual move step either. Skipped under --stack-only, which
#             leaves the whole stack running on purpose for kubectl exploration;
#             the apiserver keeps running under dhat there too, but the operator
#             must stop it manually to flush the heap (a reminder is printed).
#             Mutually exclusive with --binary (error if both given): --profile's
#             whole point is the --features dhat rebuild, which a pre-built
#             --binary bypasses by definition. A bare --profile (no --focus)
#             prints a wall-clock warning to stderr — see --dhat-depth below.
#   --dhat-depth  Sets U7S_DHAT_BACKTRACE_DEPTH in the apiserver's own child env
#             (only meaningful together with --profile). Controls how many stack
#             frames dhat keeps per allocation site. Defaults to 10 (dhat's own
#             crate default) when omitted — measured +13% wall-clock on a full
#             suite. Depth 50 attributes deep/recursive call chains more
#             precisely but measured +82% wall-clock and +318% peak apiserver
#             RSS on a full suite (almost entirely profiler overhead, not real
#             allocation growth) — reserve it for a --focus-scoped investigation,
#             not a bare full-suite run.
#   --pki-test-lifetime <secs>  Rebuild u7s-apiserver with --features pki-test-knobs and
#             start it with U7S_PKI_TEST_LIFETIME_SECS=<secs>, so the apiserver serving
#             cert and its kubelet-client/proxy-client identities live <secs> seconds
#             and rotate at 2/3 of that; KCM signs with --cluster-signing-duration=<secs>s,
#             so the kubelet's serving cert (a CSR) is short-lived too. For scripts/e2e-pki-rotation/leaf-rotation.sh;
#             use with --stack-only. Mutually exclusive with --binary and --profile.
#   --pki-test-sa-rotation <secs>  As --pki-test-lifetime (same rebuild, same exclusions) but
#             starts the apiserver with U7S_PKI_TEST_SA_ROTATION_SECS=<secs>: the SA signing
#             key rotates every <secs> seconds, a successor is published <secs>/4 before it
#             signs, and tokens live at most <secs>/6 (so projected tokens refresh every
#             <secs>/6). For scripts/e2e-pki-rotation/sa-key-rotation.sh; use with --stack-only.
#   --pki-test-intermediate <secs>  As --pki-test-lifetime (same rebuild, same exclusions) but
#             starts the apiserver with U7S_PKI_TEST_INTERMEDIATE_LIFETIME_SECS=<secs>: the
#             signing intermediate CA lives <secs> seconds and is re-issued at 2/3 of that,
#             with every leaf it signed. Keep it at least 3x --pki-test-lifetime so leaves are
#             not clamped to a short-lived intermediate. For
#             scripts/e2e-pki-rotation/intermediate-rotation.sh; use with --stack-only.
#   --sample-interval  Cadence in seconds for scripts/conformance/sample-run-metrics.sh,
#             which starts once the node topology is final (after step 5 and any
#             --extra-node join) and reaps at the same point run-all.sh's own
#             lifecycle ends (mirroring wherever the apiserver itself would be
#             stopped) — see that script for the three artifacts it produces
#             (host+VM RSS, /metrics snapshots, ring-gauge trajectory) and why
#             this replaced an operator-run-by-hand monitoring loop. Default: 30s,
#             matching that loop's own cadence.
set -euo pipefail

# Captured before the arg-parsing loop below shifts through "$@" -- needed
# verbatim by write-build-provenance.sh so a run's meta/build.json records
# exactly how this invocation was made, not a reconstruction of it.
ORIGINAL_ARGV=("$@")

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
DIR="$REPO/scripts/conformance"
# shellcheck source=scripts/_kill-pattern.sh
source "$REPO/scripts/_kill-pattern.sh"
WORKDIR="$PWD/temp/u7s"
FOCUS="${SONOBUOY_FOCUS:-}"
ALL_E2E=0
UNSAFE_FOCUS=0
RESET=0
KEEP_STORE=0
VERBOSE=0
STACK_ONLY=0
BINARY=""
PORT=""
KUBELET_PORT=""
KONNECTIVITY_SERVER_PORT=""
EXTRA_NODE=""
EXTRA_KUBELET_PORT=""
NETWORK=""
_DUAL_STACK_ARG=""
PROFILE=0
DHAT_DEPTH=""
PKI_TEST_LIFETIME=""
PKI_TEST_SA_ROTATION=""
PKI_TEST_INTERMEDIATE=""
SAMPLE_INTERVAL=""
PROCS=""
K8S_VERSION=""
EMBEDDED_SCHEDULER=""
SERVICE_CIDR=""
POD_CIDR=""
KCM_MODE=""
RUST_KCM=0
INSTALL=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --reset) RESET=1; shift ;;
    --keep-store) KEEP_STORE=1; shift ;;
    --focus) FOCUS="$2"; shift 2 ;;
    --all-e2e) ALL_E2E=1; shift ;;
    --unsafe-focus) UNSAFE_FOCUS=1; shift ;;
    --verbose|-v) VERBOSE=$((VERBOSE + 1)); shift ;;
    -vv) VERBOSE=$((VERBOSE + 2)); shift ;;
    -vvv) VERBOSE=$((VERBOSE + 3)); shift ;;
    --vm) U7S_VM_NAME="$2"; export U7S_VM_NAME; shift 2 ;;
    --network) NETWORK="$2"; shift 2 ;;
    --ip) U7S_HOST_IP="$2"; export U7S_HOST_IP; shift 2 ;;
    --binary) BINARY="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --kubelet-port) KUBELET_PORT="$2"; shift 2 ;;
    --konnectivity-server-port) KONNECTIVITY_SERVER_PORT="$2"; shift 2 ;;
    --workdir) WORKDIR="$2"; shift 2 ;;
    --dual-stack) _DUAL_STACK_ARG="--dual-stack"; shift ;;
    --stack-only) STACK_ONLY=1; shift ;;
    --extra-node) EXTRA_NODE="$2"; shift 2 ;;
    --extra-kubelet-port) EXTRA_KUBELET_PORT="$2"; shift 2 ;;
    --profile) PROFILE=1; shift ;;
    --dhat-depth) DHAT_DEPTH="$2"; shift 2 ;;
    --pki-test-lifetime) PKI_TEST_LIFETIME="$2"; shift 2 ;;
    --pki-test-sa-rotation) PKI_TEST_SA_ROTATION="$2"; shift 2 ;;
    --pki-test-intermediate) PKI_TEST_INTERMEDIATE="$2"; shift 2 ;;
    --sample-interval) SAMPLE_INTERVAL="$2"; shift 2 ;;
    --procs) PROCS="$2"; shift 2 ;;
    --k8s-version) K8S_VERSION="$2"; shift 2 ;;
    --embedded-scheduler) EMBEDDED_SCHEDULER="$2"; shift 2 ;;
    --service-cidr) SERVICE_CIDR="$2"; shift 2 ;;
    --pod-cidr) POD_CIDR="$2"; shift 2 ;;
    --install) INSTALL=1; shift ;;
    --kcm-mode) KCM_MODE="$2"; shift 2 ;;
    --rust-kcm) RUST_KCM=1; shift ;;
    *) echo "Unknown argument: $1" >&2; exit 1 ;;
  esac
done

# Tiered RUST_LOG, apt-style: -v scopes debug logging to u7s's own crates instead
# of a blanket `debug`, which also turns on h2's per-HTTP/2-frame tracing — on a
# real conformance run that noise alone was 89.9% of a 653MB apiserver.log,
# burying every u7s debug! call the project actually cares about. -vv/-vvv widen
# the scope for connection- and frame-level investigations. Untouched (whatever
# the caller's own RUST_LOG env var says, if anything) when no -v flag is given.
if [ "$VERBOSE" -ge 3 ]; then
  export RUST_LOG="u7s_apiserver=debug,u7s_store=debug,u7s_scheduler=debug,hyper=debug,rustls=debug,h2=debug,info"
elif [ "$VERBOSE" -eq 2 ]; then
  export RUST_LOG="u7s_apiserver=debug,u7s_store=debug,u7s_scheduler=debug,hyper=debug,rustls=debug,info"
elif [ "$VERBOSE" -ge 1 ]; then
  export RUST_LOG="u7s_apiserver=debug,u7s_store=debug,u7s_scheduler=debug,info"
fi

# --focus narrows test selection, --all-e2e widens it — conceptually opposite,
# so silently picking one would be a footgun. Error unconditionally (even
# under --stack-only, where neither would actually reach sonobuoy) rather than
# let the combination pass silently.
if [ "$ALL_E2E" -eq 1 ] && [ -n "$FOCUS" ]; then
  echo "error: --all-e2e and --focus are mutually exclusive (--focus narrows, --all-e2e widens)" >&2
  exit 1
fi

if [ "$STACK_ONLY" -eq 1 ] && [ -n "$FOCUS" ]; then
  echo "--focus ignored with --stack-only" >&2
fi

if [ "$STACK_ONLY" -eq 1 ] && [ "$ALL_E2E" -eq 1 ]; then
  echo "--all-e2e ignored with --stack-only" >&2
fi

if [ "$PROFILE" -eq 1 ] && [ -n "$BINARY" ]; then
  echo "error: --profile and --binary are mutually exclusive — --profile always rebuilds with --features dhat, but --binary points at a pre-built binary whose feature set is the caller's responsibility" >&2
  exit 1
fi

if [ -n "$PKI_TEST_LIFETIME" ]; then
  if ! [[ "$PKI_TEST_LIFETIME" =~ ^[0-9]+$ ]] || [ "$PKI_TEST_LIFETIME" -lt 24 ]; then
    echo "error: --pki-test-lifetime must be an integer >= 24 seconds, got '$PKI_TEST_LIFETIME'" >&2
    exit 1
  fi
fi
if [ -n "$PKI_TEST_SA_ROTATION" ] && { ! [[ "$PKI_TEST_SA_ROTATION" =~ ^[0-9]+$ ]] || [ "$PKI_TEST_SA_ROTATION" -lt 60 ]; }; then
  echo "error: --pki-test-sa-rotation must be an integer >= 60 seconds, got '$PKI_TEST_SA_ROTATION'" >&2
  exit 1
fi
if [ -n "$PKI_TEST_INTERMEDIATE" ] && { ! [[ "$PKI_TEST_INTERMEDIATE" =~ ^[0-9]+$ ]] || [ "$PKI_TEST_INTERMEDIATE" -lt 60 ]; }; then
  echo "error: --pki-test-intermediate must be an integer >= 60 seconds, got '$PKI_TEST_INTERMEDIATE'" >&2
  exit 1
fi
if [ -n "$PKI_TEST_LIFETIME$PKI_TEST_SA_ROTATION$PKI_TEST_INTERMEDIATE" ] && { [ -n "$BINARY" ] || [ "$PROFILE" -eq 1 ]; }; then
  echo "error: --pki-test-lifetime/--pki-test-sa-rotation/--pki-test-intermediate rebuild u7s-apiserver with --features pki-test-knobs and are mutually exclusive with --binary and --profile" >&2
  exit 1
fi

# Both flags are required together: a 2nd node needs its own kubelet port, and a
# bare kubelet port with no VM to join is meaningless.
if [ -n "$EXTRA_NODE" ] && [ -z "$EXTRA_KUBELET_PORT" ]; then
  echo "error: --extra-node requires --extra-kubelet-port" >&2
  exit 1
fi
if [ -z "$EXTRA_NODE" ] && [ -n "$EXTRA_KUBELET_PORT" ]; then
  echo "error: --extra-kubelet-port requires --extra-node" >&2
  exit 1
fi

# Catch a stale kubelet-port assignment before building/starting anything.
# --reset deletes the VMs and re-bakes the requested port, so only a kept VM
# can mismatch.
if [ "$RESET" -eq 0 ]; then
  source "$DIR/_lib.sh"
  [ -z "$KUBELET_PORT" ] || assert_kubelet_port_matches_vm "${U7S_VM_NAME:-lima-node}" "$KUBELET_PORT" || exit 1
  [ -z "$EXTRA_NODE" ] || assert_kubelet_port_matches_vm "$EXTRA_NODE" "$EXTRA_KUBELET_PORT" || exit 1
fi

# --dhat-depth is forwarded verbatim to the apiserver's U7S_DHAT_BACKTRACE_DEPTH
# (crates/apiserver/src/main.rs parses it as a usize) -- reject it here with a
# clear message instead of letting a typo silently fall back to the apiserver's
# own default of 10, which would look like the flag was simply ignored.
if [ -n "$DHAT_DEPTH" ] && ! [[ "$DHAT_DEPTH" =~ ^[0-9]+$ ]]; then
  echo "error: --dhat-depth must be a non-negative integer, got '$DHAT_DEPTH'" >&2
  exit 1
fi

# --procs is forwarded verbatim into 06-run-sonobuoy.sh's build_filter_args as
# ginkgo's --procs=<N> -- reject a non-positive-integer here (typo, "0", a
# stray flag value) instead of letting it reach ginkgo's own argv, where the
# failure mode would be an inscrutable sonobuoy plugin error deep inside the
# VM instead of an immediate, clearly-labeled message at invocation time.
if [ -n "$PROCS" ] && ! [[ "$PROCS" =~ ^[1-9][0-9]*$ ]]; then
  echo "error: --procs must be a positive integer, got '$PROCS'" >&2
  exit 1
fi

# A bare --profile (no --focus) runs the FULL suite under dhat instrumentation.
# Depth 10 (the default) measured +13% wall-clock on a full run; depth 50
# measured +82% wall-clock and +318% peak apiserver RSS, almost entirely
# profiler overhead. Either way a full-suite profiled run risks exceeding the
# ~25 min un-profiled budget and the watchdog's namespace-reap thresholds.
# Skipped under --stack-only, where sonobuoy (and therefore the whole-suite
# wall-clock this warns about) never runs at all.
if [ "$PROFILE" -eq 1 ] && [ -z "$FOCUS" ] && [ "$STACK_ONLY" -eq 0 ]; then
  echo "warning: dhat profiling on the full suite adds ~13-82% wall-clock (depends on --dhat-depth, default 10); expect the run to exceed the ~25 min un-profiled budget. Consider --focus for a depth-50 investigation." >&2
fi

banner() {
  echo ""
  echo "============================================================"
  echo " $*"
  echo "============================================================"
}

if [ -n "$KCM_MODE" ]; then
  case "$KCM_MODE" in R|T) ;; *) echo "error: --kcm-mode must be R or T, got '$KCM_MODE'" >&2; exit 1 ;; esac
fi

# --install: the real install.sh on the VM instead of the host rig. Options that configure
# the host rig have no install-mode meaning, so reject them rather than ignore them silently.
if [ "$INSTALL" -eq 1 ]; then
  if [ "$KEEP_STORE" -eq 1 ]; then
    echo "error: --keep-store is a host-rig option; --install keeps its store unless --reset is given" >&2
    exit 1
  fi
  source "$DIR/_lib.sh"
  _INSTALL_BAD=$(install_mode_incompatible_flags "--binary=$BINARY" \
    "--konnectivity-server-port=$KONNECTIVITY_SERVER_PORT" "--dual-stack=$_DUAL_STACK_ARG" \
    "--profile=$([ "$PROFILE" -eq 1 ] && echo 1)" \
    "--dhat-depth=$DHAT_DEPTH" "--pki-test-lifetime=$PKI_TEST_LIFETIME" \
    "--pki-test-sa-rotation=$PKI_TEST_SA_ROTATION" "--pki-test-intermediate=$PKI_TEST_INTERMEDIATE" \
    "--embedded-scheduler=$EMBEDDED_SCHEDULER" "--service-cidr=$SERVICE_CIDR" "--pod-cidr=$POD_CIDR" \
    "--sample-interval=$SAMPLE_INTERVAL" "--rust-kcm=$([ "$RUST_KCM" -eq 1 ] && echo 1)" | paste -sd' ' -)
  if [ -n "$_INSTALL_BAD" ]; then
    echo "error: --install runs the real install.sh on the VM; host-rig option(s) not supported with it: $_INSTALL_BAD" >&2
    exit 1
  fi
  _INSTALL_ARGS=(--port "${PORT:-6443}" --kubelet-port "${KUBELET_PORT:-10250}" --workdir "$WORKDIR" --argv-json "$(printf '%s\n' "${ORIGINAL_ARGV[@]}" | jq -R . | jq -s -c .)")
  [ "$RESET" -eq 0 ] || _INSTALL_ARGS+=(--reset)
  [ "$STACK_ONLY" -eq 0 ] || _INSTALL_ARGS+=(--stack-only)
  [ -z "$FOCUS" ] || _INSTALL_ARGS+=(--focus "$FOCUS")
  [ "$ALL_E2E" -eq 0 ] || _INSTALL_ARGS+=(--all-e2e)
  [ "$UNSAFE_FOCUS" -eq 0 ] || _INSTALL_ARGS+=(--unsafe-focus)
  [ -z "$PROCS" ] || _INSTALL_ARGS+=(--procs "$PROCS")
  [ -z "$K8S_VERSION" ] || _INSTALL_ARGS+=(--k8s-version "$K8S_VERSION")
  [ -z "$KCM_MODE" ] || _INSTALL_ARGS+=(--kcm-mode "$KCM_MODE")
  [ -z "$NETWORK" ] || _INSTALL_ARGS+=(--network "$NETWORK")
  [ -z "$EXTRA_NODE" ] || _INSTALL_ARGS+=(--extra-node "$EXTRA_NODE" --extra-kubelet-port "$EXTRA_KUBELET_PORT")
  [ -z "${U7S_VM_NAME:-}" ] || _INSTALL_ARGS+=(--vm "$U7S_VM_NAME")
  [ "$VERBOSE" -lt 1 ] || _INSTALL_ARGS+=(--rust-log "$RUST_LOG")
  # --reset deletes the VMs; a kept VM may still carry host-rig state whose kubelet drop-in
  # overrides install.sh's kubelet, and the rig's host apiserver may still hold the port.
  # (Unrigging does not touch /var/lib/u7s, so it does not cover "Existing worker node detected".)
  if [ "$RESET" -eq 0 ]; then
    clear_rig_state_if_present "$DIR" "${U7S_VM_NAME:-lima-node}=${KUBELET_PORT:-10250}" ${EXTRA_NODE:+"$EXTRA_NODE=$EXTRA_KUBELET_PORT"} || exit 1
    # Unconditional: an earlier run that unrigged and then aborted leaves a clean VM but a live
    # rig apiserver on the port. reset.sh --host-only kills by this workdir's cmdline only.
    echo "[run-all] reaping the host rig's processes before install" >&2
    bash "$DIR/reset.sh" --host-only --workdir "$WORKDIR" --port "${PORT:-6443}" || exit 1
  fi
  exec bash "$DIR/install-run.sh" "${_INSTALL_ARGS[@]}"
fi

# Propagate binary override via env var (u7s-start.sh reads U7S_BINARY).
if [ -n "$BINARY" ]; then
  export U7S_BINARY="$BINARY"
fi

# Build optional CLI args for child scripts that accept --port / --workdir.
_PORT_ARG=""
_KUBELET_PORT_ARG=""
_KONNECTIVITY_SERVER_PORT_ARG=""
_WORKDIR_ARG=""
_VM_ARG=""
_NETWORK_ARG=""
_KCM_V_ARG=""
_VERBOSE_ARG=""
_EXTRA_NODE_ARG=""
_NODE_KUBELET_PORT_ARG=""
_ALL_E2E_ARG=""
_UNSAFE_FOCUS_ARG=""
# When any -v level is set (>= 1), raise kube-controller-manager verbosity to --v=5
# so both the disruption controller's pod-list / expectedCount decisions (V(4)) and
# the DaemonSet controller's replacement-reasoning lines ("candidate to replace" /
# "allowing replacements", V(5)) are visible — V(5) is the ceiling here (no V(6)
# call sites exist). Unlike RUST_LOG, this isn't tiered further at -vv/-vvv: KCM's
# own klog verbosity has no third-party-noise problem to scope away from.
[ "$VERBOSE" -ge 1 ] && _KCM_V_ARG="--kcm-v 5"
# KCM signs the kubelet-serving certs: with --pki-test-lifetime they live as long as the
# apiserver leaves, so the kubelet renews its serving cert inside the rotation run.
_KCM_SIGNING_ARG=""
[ -n "$PKI_TEST_LIFETIME" ] && _KCM_SIGNING_ARG="--signing-duration ${PKI_TEST_LIFETIME}s"
_KCM_MODE_ARG=""
[ -n "$KCM_MODE" ] && _KCM_MODE_ARG="--kcm-mode $KCM_MODE"
# Forwarded to lima-start.sh (and, via add-node.sh, to a 2nd node's lima-start.sh),
# which raises kubelet to --v=5 (PLEG relist detail) and flips CRI-O's crio.conf.d
# drop-in to log_level=debug — see lima-start.sh for why both live behind one flag.
# Same reasoning as _KCM_V_ARG above: a plain on/off, not tiered.
[ "$VERBOSE" -ge 1 ] && _VERBOSE_ARG="--verbose"
[ -n "$PORT" ]                    && _PORT_ARG="--port $PORT"
[ -n "$KUBELET_PORT" ]            && _KUBELET_PORT_ARG="--kubelet-port $KUBELET_PORT"
[ -n "$KONNECTIVITY_SERVER_PORT" ] && _KONNECTIVITY_SERVER_PORT_ARG="--konnectivity-server-port $KONNECTIVITY_SERVER_PORT"
_WORKDIR_ARG="--workdir $WORKDIR"
[ -n "${U7S_VM_NAME:-}" ] && _VM_ARG="--vm $U7S_VM_NAME"
[ -n "$NETWORK" ] && _NETWORK_ARG="--network $NETWORK"
[ -n "$EXTRA_NODE" ] && _EXTRA_NODE_ARG="--extra-node $EXTRA_NODE"
# The apiserver is started (step 2) before the extra node joins (after step 5) — but
# run-all.sh already knows the extra node's name and kubelet port from its own CLI args,
# so it tells the apiserver about that node's forward up front rather than needing any
# restart/reload once the node actually joins. See --node-kubelet-port in u7s-apiserver.
[ -n "$EXTRA_NODE" ] && _NODE_KUBELET_PORT_ARG="--node-kubelet-port ${EXTRA_NODE}=${EXTRA_KUBELET_PORT}"
[ "$ALL_E2E" -eq 1 ] && _ALL_E2E_ARG="--all-e2e"
[ "$UNSAFE_FOCUS" -eq 1 ] && _UNSAFE_FOCUS_ARG="--unsafe-focus"
_SAMPLE_INTERVAL_ARG=""
[ -n "$SAMPLE_INTERVAL" ] && _SAMPLE_INTERVAL_ARG="--interval $SAMPLE_INTERVAL"
_PROCS_ARG=""
[ -n "$PROCS" ] && _PROCS_ARG="--procs $PROCS"
_K8S_VERSION_ARG=""
[ -n "$K8S_VERSION" ] && _K8S_VERSION_ARG="--k8s-version $K8S_VERSION"
# install.sh runs the scheduler embedded in the apiserver; the rig does too unless told otherwise.
EMBEDDED_SCHEDULER="${EMBEDDED_SCHEDULER:-true}"
_EMBEDDED_SCHEDULER_ARG=""
[ -n "$EMBEDDED_SCHEDULER" ] && _EMBEDDED_SCHEDULER_ARG="--embedded-scheduler $EMBEDDED_SCHEDULER"
_SERVICE_CIDR_ARG=""
if [ -n "$_DUAL_STACK_ARG" ]; then
  # shellcheck source=scripts/conformance/_lib.sh
  source "$DIR/_lib.sh"
  [ -n "$SERVICE_CIDR" ] || SERVICE_CIDR="$RIG_SERVICE_CIDR_DUAL"
  rig_service_cidr_v6 "$SERVICE_CIDR" >/dev/null || exit 1
fi
[ -n "$SERVICE_CIDR" ] && export RIG_SERVICE_CIDR="$SERVICE_CIDR"
[ -n "$POD_CIDR" ] && export RIG_POD_CIDR_V4="$POD_CIDR"
[ -n "$SERVICE_CIDR" ] && _SERVICE_CIDR_ARG="--service-cidr $SERVICE_CIDR"

# --reset deletes the VMs; a kept VM may still run an install.sh deployment. (--install exec's
# into install-run.sh above and never reaches this point.)
if [ "$RESET" -eq 0 ]; then
  source "$DIR/_lib.sh"
  teardown_if_install_state "$DIR" "$WORKDIR" "${U7S_VM_NAME:-lima-node}=${KUBELET_PORT:-10250}" ${EXTRA_NODE:+"$EXTRA_NODE=$EXTRA_KUBELET_PORT"} || exit 1
fi

if [ "$RESET" -eq 1 ]; then
  banner "Reset: tearing down stale state"
  # shellcheck disable=SC2086
  bash "$DIR/reset.sh" ${_VM_ARG} ${_PORT_ARG} ${_WORKDIR_ARG} ${_KONNECTIVITY_SERVER_PORT_ARG} ${_EXTRA_NODE_ARG}
elif [ "$KEEP_STORE" -eq 0 ]; then
  banner "Fresh store: wiping apiserver state, keeping the VM"
  # shellcheck disable=SC2086
  bash "$DIR/reset.sh" --store-only ${_VM_ARG} ${_PORT_ARG} ${_WORKDIR_ARG} ${_KONNECTIVITY_SERVER_PORT_ARG} ${_EXTRA_NODE_ARG}
fi

# Step 01: Build — skipped when --binary is supplied (caller provides the binary).
if [ -n "$BINARY" ]; then
  banner "Step 1/6: Build (skipped — using pre-built binary)"
else
  banner "Step 1/6: Build"
  bash "$DIR/01-build.sh"
fi

_RUST_KCM_ARG=""
if [ "$RUST_KCM" -eq 1 ]; then
  banner "Step 1b/6: Build u7s-kcm for the VM"
  RUST_KCM_BINARY="$(bash "$DIR/01b-build-kcm.sh")"
  _RUST_KCM_ARG="--rust-kcm-binary $RUST_KCM_BINARY"
fi

DHAT_HEAP_FILE=""
DHAT_HEAP_MISMATCH=0
SONOBUOY_RC=0
# Cargo features of the apiserver binary under test, stamped into run-meta by 06.
# shellcheck source=scripts/conformance/_lib.sh
source "$DIR/_lib.sh"
_PREBUILT=0; [ -z "$BINARY" ] || _PREBUILT=1
_PKI=0; [ -z "$PKI_TEST_LIFETIME$PKI_TEST_SA_ROTATION$PKI_TEST_INTERMEDIATE" ] || _PKI=1
U7S_RIG_BUILD_FEATURES="$(rig_build_features "$_PREBUILT" "$PROFILE" "$_PKI")"
export U7S_RIG_BUILD_FEATURES
if [ "$PROFILE" -eq 1 ]; then
  banner "Profile: rebuilding u7s-apiserver with --features dhat"
  # 01-build.sh builds u7s-apiserver and u7s-scheduler together with no
  # features enabled; this targeted rebuild overwrites just the apiserver
  # binary in place (same output path, only the feature set changes) so the
  # scheduler binary from the step above is left untouched.
  cargo build --release -p u7s-apiserver --features dhat,rig-test-knobs --manifest-path "$REPO/Cargo.toml"
  DHAT_HEAP_FILE="$WORKDIR/dhat-heap.json"
  export U7S_DHAT_HEAP_FILE="$DHAT_HEAP_FILE"
fi

if [ -n "$PKI_TEST_LIFETIME$PKI_TEST_SA_ROTATION$PKI_TEST_INTERMEDIATE" ]; then
  banner "PKI test knobs: rebuilding u7s-apiserver with --features pki-test-knobs"
  cargo build --release -p u7s-apiserver --features pki-test-knobs,rig-test-knobs --manifest-path "$REPO/Cargo.toml"
  [ -z "$PKI_TEST_LIFETIME" ] || export U7S_PKI_TEST_LIFETIME_SECS="$PKI_TEST_LIFETIME"
  [ -z "$PKI_TEST_SA_ROTATION" ] || export U7S_PKI_TEST_SA_ROTATION_SECS="$PKI_TEST_SA_ROTATION"
  [ -z "$PKI_TEST_INTERMEDIATE" ] || export U7S_PKI_TEST_INTERMEDIATE_LIFETIME_SECS="$PKI_TEST_INTERMEDIATE"
fi

# Step 02: Start apiserver — source so KUBECONFIG export propagates.
banner "Step 2/6: Start apiserver"
if [ "$PROFILE" -eq 1 ] && [ -n "$DHAT_DEPTH" ]; then
  # Set only in the apiserver's own child env (via a command-scoped prefix
  # assignment, not `export`) so U7S_DHAT_BACKTRACE_DEPTH never leaks into
  # run-all.sh's own environment or any later step (sonobuoy, the scheduler,
  # etc.) that has no business seeing it. Absent --dhat-depth, nothing is set
  # here at all -- main.rs's own default of 10 applies.
  # shellcheck source=02-start-apiserver.sh
  # shellcheck disable=SC2086
  U7S_DHAT_BACKTRACE_DEPTH="$DHAT_DEPTH" source "$DIR/02-start-apiserver.sh" ${_PORT_ARG} ${_KUBELET_PORT_ARG} ${_KONNECTIVITY_SERVER_PORT_ARG} ${_WORKDIR_ARG} ${_NODE_KUBELET_PORT_ARG} ${_EMBEDDED_SCHEDULER_ARG} ${_SERVICE_CIDR_ARG} ${_DUAL_STACK_ARG}
else
  # shellcheck source=02-start-apiserver.sh
  # shellcheck disable=SC2086
  source "$DIR/02-start-apiserver.sh" ${_PORT_ARG} ${_KUBELET_PORT_ARG} ${_KONNECTIVITY_SERVER_PORT_ARG} ${_WORKDIR_ARG} ${_NODE_KUBELET_PORT_ARG} ${_EMBEDDED_SCHEDULER_ARG} ${_SERVICE_CIDR_ARG} ${_DUAL_STACK_ARG}
fi

# KUBECONFIG is now set (either from the running instance or newly started).
if [ -z "${KUBECONFIG:-}" ]; then
  # Fallback: set from well-known path if source didn't export it.
  export KUBECONFIG="$WORKDIR/kubeconfig"
fi
echo "Using KUBECONFIG=$KUBECONFIG"

# metrics-server: the apiserver's own boot sequence no longer seeds this addon (it isn't
# required for Conformance certification), but real HorizontalPodAutoscaler (Resource/CPU
# memory) usage still needs it -- KCM's HPA controller polls metrics.k8s.io, and without a
# backend registered there every Resource-type HPA target is permanently stuck. Applied
# unconditionally, every run, straight after the apiserver is reachable -- convenient for
# manual debugging and required by non-Conformance-tagged HPA/DRA e2e coverage. See
# scripts/conformance/manifests/metrics-server.yaml for provenance and the deviations from
# upstream's stock manifest.
banner "Applying metrics-server manifest"
kubectl --kubeconfig="$KUBECONFIG" apply -f "$REPO/scripts/conformance/manifests/metrics-server.yaml"

# external-snapshotter: same opt-in shape as metrics-server above -- not part of the
# apiserver's own boot sequence or the production release bundle (VolumeSnapshot stays
# out of scope for that, k0s precedent), but the csi-hostpath snapshot e2e specs need the
# snapshot.storage.k8s.io CRDs + snapshot-controller present or they fail at setup with
# `Resource "snapshot.storage.k8s.io/v1/volumesnapshotclasses" not found`. Applied
# unconditionally, every run, straight after metrics-server -- harmless when no
# snapshot-tagged spec is selected. See
# scripts/conformance/manifests/external-snapshotter.yaml for provenance and the version
# pin rationale.
banner "Applying external-snapshotter manifest"
kubectl --kubeconfig="$KUBECONFIG" apply -f "$REPO/scripts/conformance/manifests/external-snapshotter.yaml"

# Steps 03+04: start the lima VM, start kube-controller-manager inside it, join the kubelet.
# lima-start.sh starts KCM itself (--with-kcm): the kubelet joins through a CSR that only
# KCM approves and signs.
banner "Steps 3-4/6: Start lima VM + kube-controller-manager, join kubelet"
if [ "$RUST_KCM" -eq 1 ]; then
  # The Rust KCM authenticates as system:kube-controller-manager, which cannot write ConfigMaps.
  kubectl --kubeconfig="$KUBECONFIG" apply -f "$REPO/scripts/conformance/rust-kcm-rbac.yaml"
fi
# shellcheck disable=SC2086
bash "$DIR/lima-start.sh" --with-kcm ${_PORT_ARG} ${_KUBELET_PORT_ARG} ${_KONNECTIVITY_SERVER_PORT_ARG} ${_WORKDIR_ARG} ${_NETWORK_ARG} ${_VERBOSE_ARG} ${_DUAL_STACK_ARG} ${_KCM_V_ARG} ${_KCM_SIGNING_ARG} ${_KCM_MODE_ARG} ${_RUST_KCM_ARG}

# Label every rig-only add-on (metrics-server and external-snapshotter applied above,
# kube-network-policies by lima-start.sh) exactly as install-bringup.sh does.
source "$DIR/_lib.sh"
banner "Labelling rig-only add-ons ($RIG_ONLY_LABEL): $RIG_ONLY_ADDONS"
for addon in ${RIG_ONLY_ADDONS//,/ }; do
  kubectl --kubeconfig="$KUBECONFIG" label --overwrite -f "$REPO/scripts/conformance/manifests/${addon}.yaml" "$RIG_ONLY_LABEL" >/dev/null
done

# Step 05: Start the standalone u7s-scheduler binary — skipped when --embedded-scheduler
# true already made the apiserver itself schedule: starting both would
# double-schedule every pod, and defeats the whole point of the flag (one process, not two).
if [ "$EMBEDDED_SCHEDULER" = "true" ]; then
  banner "Step 5/6: Start u7s-scheduler (skipped — --embedded-scheduler true)"
else
  banner "Step 5/6: Start u7s-scheduler"
  # shellcheck disable=SC2086
  bash "$DIR/05-start-scheduler.sh" ${_WORKDIR_ARG}
fi

# Extra node: join a 2nd VM to the same cluster (opt-in). Runs after KCM/scheduler
# are up (those must run exactly once) and before sonobuoy so the target tests see
# both nodes.
if [ -n "$EXTRA_NODE" ]; then
  banner "Extra node: join $EXTRA_NODE"
  # U7S_ADD_NODE_FROM_RUN_ALL tells add-node.sh to skip its "restart the apiserver"
  # warning: this call site is the exact case that warning doesn't apply to, since
  # _NODE_KUBELET_PORT_ARG (above) already wired --node-kubelet-port into
  # 02-start-apiserver.sh before this script ran. Command-scoped, not exported,
  # so it can't leak into any later step (sonobuoy, etc.) -- same reasoning as
  # U7S_DHAT_BACKTRACE_DEPTH above.
  # shellcheck disable=SC2086
  U7S_ADD_NODE_FROM_RUN_ALL=1 bash "$DIR/add-node.sh" "$EXTRA_NODE" "$EXTRA_KUBELET_PORT" ${_PORT_ARG} ${_KONNECTIVITY_SERVER_PORT_ARG} ${_WORKDIR_ARG} ${_NETWORK_ARG} ${_VERBOSE_ARG} ${_DUAL_STACK_ARG}
fi

# Node podCIDRs only exist once KCM runs, so a cni0 left over from a prior
# session (VM kept, state wiped) can only be checked against the current
# podCIDR here, before any pod sandbox is created on it.
source "$DIR/_lib.sh"
banner "Reconcile cni0 with node podCIDRs"
reconcile_cni0 "${U7S_VM_NAME:-lima-node}" "$KUBECONFIG" "${U7S_VM_NAME:-lima-node}"
[ -z "$EXTRA_NODE" ] || reconcile_cni0 "$EXTRA_NODE" "$KUBECONFIG" "$EXTRA_NODE"

# kube-network-policies DaemonSet-Ready wait: lima-start.sh (Step 3, above) applies
# the manifest but deliberately does not wait — DaemonSet pod materialization is
# KCM's job (Step 4) and placement is the scheduler's (Step 5), so waiting inside
# Step 3 deadlocked every fresh --reset (desired/ready could never leave 0/0 before
# KCM/scheduler existed to create+place the pod). Wait here instead, now that KCM,
# the scheduler, and the final node topology (including any --extra-node join just
# above) are all in place, so desiredNumberScheduled reflects every node that will
# ever need its own pod.
banner "Wait for kube-network-policies DaemonSet Ready"
NETPOL_READY=0
for i in $(seq 1 60); do
  DESIRED=$(kubectl --kubeconfig="$KUBECONFIG" get ds kube-network-policies -n kube-system -o jsonpath='{.status.desiredNumberScheduled}' 2>/dev/null || true)
  READY=$(kubectl --kubeconfig="$KUBECONFIG" get ds kube-network-policies -n kube-system -o jsonpath='{.status.numberReady}' 2>/dev/null || true)
  if [ -n "$DESIRED" ] && [ "$DESIRED" != "0" ] && [ "$DESIRED" = "$READY" ]; then
    NETPOL_READY=1
    break
  fi
  sleep 1
done
if [ "$NETPOL_READY" -eq 0 ]; then
  echo "ERROR: kube-network-policies DaemonSet did not reach Ready within 60s (desired=${DESIRED:-?}, ready=${READY:-?})" >&2
  echo "--- kube-network-policies pod status ---" >&2
  kubectl --kubeconfig="$KUBECONFIG" get pods -n kube-system -l app=kube-network-policies -o wide >&2
  exit 1
fi
echo "kube-network-policies DaemonSet Ready (${READY}/${DESIRED})."

# The shipped manifests/*.yaml (flannel, kube-proxy, beep, ...) are staged and applied in
# Step 3 but, like kube-network-policies above, only get pods once KCM and the scheduler run.
# Every DaemonSet in kube-system must be fully Ready before sonobuoy: kube-proxy programs
# the Service VIPs the sonobuoy pod itself dials, and flannel gives pods their network.
banner "Wait for shipped kube-system DaemonSets and CoreDNS Ready"
ADDONS_READY=0
for i in $(seq 1 180); do
  NOT_READY=$(kubectl --kubeconfig="$KUBECONFIG" get ds -n kube-system \
    -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.status.desiredNumberScheduled}{" "}{.status.numberReady}{"\n"}{end}' 2>/dev/null \
    | awk '$2 == "" || $2 == 0 || $2 != $3 {print $1 "(" $3+0 "/" $2+0 ")"}' || true)
  if [ -z "$NOT_READY" ] && kubectl --kubeconfig="$KUBECONFIG" get ds -n kube-system kube-proxy >/dev/null 2>&1; then
    ADDONS_READY=1
    break
  fi
  sleep 1
done
if [ "$ADDONS_READY" -eq 0 ]; then
  echo "ERROR: kube-system DaemonSets not Ready within 180s (not ready: ${NOT_READY:-kube-proxy missing})" >&2
  kubectl --kubeconfig="$KUBECONFIG" get ds,pods -n kube-system -o wide >&2
  exit 1
fi
kubectl --kubeconfig="$KUBECONFIG" wait --for=condition=Available deployment/coredns -n kube-system --timeout=120s

banner "Verify apiserver -> kubelet path for every node"
_kubelet_paths=("${U7S_VM_NAME:-lima-node}=${KUBELET_PORT:-10250}")
[ -z "$EXTRA_NODE" ] || _kubelet_paths+=("$EXTRA_NODE=$EXTRA_KUBELET_PORT")
verify_kubelet_paths "$KUBECONFIG" "${_kubelet_paths[@]}" || exit 1

# Start the run-metrics sampler (host+VM RSS, ring-gauge trajectory, an
# initial /metrics snapshot) now that the final node topology is known — see
# sample-run-metrics.sh for the three artifacts it produces and for why
# this replaced an operator-run-by-hand monitoring loop. Reaped
# below: right before the apiserver is torn down under --profile, or at the
# very end of this script otherwise (the apiserver is never stopped by a
# plain or --stack-only run, so neither is the sampler — same lifecycle).
banner "Start run-metrics sampler"
# shellcheck disable=SC2086
bash "$DIR/sample-run-metrics.sh" start ${_PORT_ARG} ${_WORKDIR_ARG} ${_VM_ARG} ${_EXTRA_NODE_ARG} ${_SAMPLE_INTERVAL_ARG}

# Step 06: Run sonobuoy.
if [ "$STACK_ONLY" -eq 1 ]; then
  banner "Step 6/6: Run sonobuoy (skipped — --stack-only)"
  if [ "$PROFILE" -eq 1 ]; then
    echo ""
    echo "Allocation profile: apiserver is running under dhat. --stack-only leaves"
    echo "it running on purpose (for kubectl exploration), so dhat's Drop-based"
    echo "flush ($DHAT_HEAP_FILE) hasn't fired yet — stop it yourself when done:"
    echo "  pkill -TERM -f '$(workdir_kill_pattern apiserver "$(cd "$WORKDIR" && pwd)")'"
  fi
else
  banner "Step 6/6: Run sonobuoy"
  export SONOBUOY_FOCUS="$FOCUS"
  rm -f "$(sonobuoy_results_dir_file "$WORKDIR" parallel)"
  # Captured, not fatal: provenance, sampler teardown and monitoring copy below must still run after a failing pass; the exit is re-raised at the end.
  # shellcheck disable=SC2086
  bash "$DIR/06-run-sonobuoy.sh" ${_PORT_ARG} ${_WORKDIR_ARG} ${_EXTRA_NODE_ARG} ${_ALL_E2E_ARG} ${_UNSAFE_FOCUS_ARG} ${_PROCS_ARG} ${_K8S_VERSION_ARG} || SONOBUOY_RC=$?

  # Build provenance: record what was actually tested (git SHA, dhat feature/
  # depth, node topology, exact invocation) into this run's own meta/build.json
  # -- so two runs are never silently compared across different configurations.
  # The parallel pass's results dir is recorded by 06-run-sonobuoy.sh; absent
  # when that pass died before retrieving results (taking the newest temp/e2e
  # entry instead would silently pick the disruptive pass's dir).
  RUN_DIR=$(cat "$(sonobuoy_results_dir_file "$WORKDIR" parallel)" 2>/dev/null) || true
  if [ -n "$RUN_DIR" ]; then
    ARGV_JSON="[]"
    if [ "${#ORIGINAL_ARGV[@]}" -gt 0 ]; then
      ARGV_JSON=$(printf '%s\n' "${ORIGINAL_ARGV[@]}" | jq -R . | jq -s .)
    fi
    _PROFILE_PROV_ARG=""
    [ "$PROFILE" -eq 1 ] && _PROFILE_PROV_ARG="--profile"
    _DHAT_DEPTH_PROV_ARG=""
    [ "$PROFILE" -eq 1 ] && [ -n "$DHAT_DEPTH" ] && _DHAT_DEPTH_PROV_ARG="--dhat-depth $DHAT_DEPTH"
    # shellcheck disable=SC2086
    bash "$DIR/write-build-provenance.sh" --run-dir "$RUN_DIR" --vm "${U7S_VM_NAME:-lima-node}" ${_EXTRA_NODE_ARG} ${_PROFILE_PROV_ARG} ${_DHAT_DEPTH_PROV_ARG} --argv-json "$ARGV_JSON"
    echo "kcm_ported_controllers=$([ "$RUST_KCM" -eq 1 ] && grep -v '^[[:space:]]*\(#\|$\)' "$DIR/kcm-ported-controllers.txt" | paste -sd, - || true)" >> "$RUN_DIR/run-meta"
    if [ "$RUST_KCM" -eq 1 ]; then
      limactl shell "${U7S_VM_NAME:-lima-node}" sudo cat /tmp/u7s-kcm.log > "$RUN_DIR/u7s-kcm.log" 2>/dev/null || true
    fi
    if [ -n "$KCM_MODE" ]; then
      echo "kcm_mode=$KCM_MODE" >> "$RUN_DIR/run-meta"
      printf 'kcm_mode=%s\nkcm_controllers_flag=%s\n' "$KCM_MODE" \
        "$(limactl shell "${U7S_VM_NAME:-lima-node}" pgrep -af 'kube-controller-manager-[0-9]' | grep -oE -- '--controllers=[^ ]+' | sed -n 1p || true)" > "$RUN_DIR/kcm-mode.txt"
    fi
  else
    echo "warning: could not resolve this run's temp/e2e/ output dir — build.json not written" >&2
  fi

  if [ "$PROFILE" -eq 1 ]; then
    banner "Profile: stopping apiserver to flush dhat heap"
    # main.rs:29-33 only writes $DHAT_HEAP_FILE from dhat::Profiler's Drop
    # impl, which runs on a graceful return from run() -- triggered by
    # SIGTERM, never by run-all.sh just exiting while the stack keeps
    # serving (the normal, non-profile workflow). Stop it now, right after
    # sonobuoy retrieval + log evacuation are done reading from the live
    # stack, so the real, full-run heap lands on disk instead of staying
    # trapped in a process nobody signals (observed live: PID 27958 sat
    # running for 20+ minutes after a run finished, dhat heap trapped in
    # memory, until an operator noticed and killed it by hand).
    # Snapshot /metrics and reap the sampler BEFORE the apiserver is signalled
    # below — a snapshot taken after would just get the graceful-empty case
    # (apiserver already down), the exact ordering mistake this exists
    # to prevent. 06-run-sonobuoy.sh already copied an earlier "post-run"
    # snapshot + the rss/ring CSVs-so-far into this run's temp/e2e/ dir; this
    # is the FINAL snapshot, taken right at the point dhat's own heap capture
    # also considers "the run is over".
    bash "$DIR/sample-run-metrics.sh" snapshot --workdir "$WORKDIR" --label pre-teardown --vm "${U7S_VM_NAME:-lima-node}"
    bash "$DIR/sample-run-metrics.sh" stop --workdir "$WORKDIR"

    # Select by binary + this workdir, never by port: Lima auto-forwards other
    # projects' guest ports onto the same host port, so the port's holder may
    # not be ours.
    WORKDIR_ABS="$(cd "$WORKDIR" && pwd)"
    # shellcheck disable=SC2207 # word-split intentionally: pgrep returns one PID per line.
    API_PIDS=($(u7s_owned_pids apiserver "$WORKDIR_ABS"))
    if [ "${#API_PIDS[@]}" -gt 0 ]; then
      echo "Sending SIGTERM to apiserver (PID(s): ${API_PIDS[*]}) ..."
      kill "${API_PIDS[@]}" 2>/dev/null || true
      # Poll the PID(s) themselves, not the listening port: tokio::select!
      # (main.rs:29-33) cancels the server's own future -- which drops its
      # listener and frees the port -- the instant SIGTERM is observed, but
      # dhat::Profiler::drop (serializing a real run's allocation trace to
      # JSON) keeps the process itself alive for measurably longer.
      # Confirmed live: a port-based check on a 1-minute --focus run raced
      # ahead of a 928,953-block/4.27MB heap file that hadn't finished
      # writing yet, even though the port had already closed. A full-suite
      # depth-20 run's ~92MB/134k-program-point heap took measurably longer
      # than 10s to serialize -- wait up to 5 minutes instead of giving up
      # after 10s. This is a quality-of-life bound, not the correctness
      # mechanism: even if it's still alive when this loop times out, the
      # pid check below refuses to move any file that isn't genuinely this
      # PID's, so a slow flush can never be silently mistaken for a stale one.
      any_alive() {
        local pid
        for pid in "${API_PIDS[@]}"; do
          kill -0 "$pid" 2>/dev/null && return 0
        done
        return 1
      }
      for _ in $(seq 1 300); do
        any_alive || break
        sleep 1
      done
      if any_alive; then
        echo "warning: apiserver (PID(s): ${API_PIDS[*]}) still running 5 minutes after SIGTERM — dhat heap may not have flushed" >&2
      fi
    else
      echo "warning: no u7s-apiserver of workdir $WORKDIR_ABS found — dhat heap may already be stale" >&2
    fi
    # scheduler + konnectivity-server aren't dhat-instrumented, but leaving
    # them running after the apiserver they talk to is gone just leaves
    # orphans — same full-cleanup scope as reset.sh.
    pkill -f "$(workdir_kill_pattern scheduler "$WORKDIR_ABS")" 2>/dev/null || true
    pkill -f "$(workdir_kill_pattern konnectivity-server "$WORKDIR_ABS")" 2>/dev/null || true

    # Route the flushed heap into this run's own temp/e2e/<TIMESTAMP>-<slug>/
    # directory (same place as host-logs/, the sonobuoy tarball, etc.)
    # instead of leaving it under --workdir for the operator to move by
    # hand. That directory's TIMESTAMP is only known to 06-run-sonobuoy.sh
    # (stamped at retrieval time, long after this apiserver was launched
    # with $DHAT_HEAP_FILE), which records it for the parallel pass.
    # `|| true`: a missing record is a soft lookup, not fatal under `set -e`.
    RUN_DIR=$(cat "$(sonobuoy_results_dir_file "$WORKDIR" parallel)" 2>/dev/null) || true
    if [ -f "$DHAT_HEAP_FILE" ] && [ -n "$RUN_DIR" ]; then
      TIMESTAMP=$(basename "$RUN_DIR" | cut -d- -f1,2)
      DEST="$RUN_DIR/dhat-heap-apiserver-${TIMESTAMP}.json"
      # dhat's own JSON always embeds the writing process's pid as a
      # top-level "pid" field. dhat only overwrites $DHAT_HEAP_FILE on a
      # graceful exit and never cleans it up on its own, so a leftover from
      # an earlier, separately-crashed/replaced --profile invocation can
      # still be sitting at this same fixed path -- confirm the file here
      # actually belongs to the apiserver PID(s) just SIGTERM'd above before
      # trusting it, instead of grabbing whatever happens to be at the fixed
      # path. Observed live: a stale 14.5MB heap from an aborted early
      # attempt got silently moved in as a 47-minute run's "result" with no
      # error, only an easy-to-miss warning, because the real 91.8MB heap
      # took longer than the wait above to finish serializing.
      HEAP_PID=$(grep -o '"pid":[0-9]*' "$DHAT_HEAP_FILE" | head -1 | grep -o '[0-9]*' || true)
      HEAP_PID_OK=0
      for _expected_pid in "${API_PIDS[@]:-}"; do
        [ -n "$_expected_pid" ] && [ "$HEAP_PID" = "$_expected_pid" ] && HEAP_PID_OK=1 && break
      done
      if [ "$HEAP_PID_OK" -eq 1 ]; then
        if mv "$DHAT_HEAP_FILE" "$DEST" 2>/dev/null; then
          echo "Allocation profile: $DEST"
        else
          echo "warning: failed to move dhat heap to $DEST — left at $DHAT_HEAP_FILE" >&2
        fi
      else
        echo "ERROR: $DHAT_HEAP_FILE's embedded pid (${HEAP_PID:-<none>}) does not match the SIGTERM'd apiserver PID(s) (${API_PIDS[*]:-<none>}) -- this is almost certainly a STALE heap left over from an earlier --profile attempt, not this run's data. Refusing to move it — left in place at $DHAT_HEAP_FILE for manual inspection. This run has NO allocation profile recorded." >&2
        DHAT_HEAP_MISMATCH=1
      fi
    elif [ -f "$DHAT_HEAP_FILE" ]; then
      echo "warning: could not resolve this run's temp/e2e/ output dir — dhat heap left at $DHAT_HEAP_FILE" >&2
    else
      echo "ERROR: $DHAT_HEAP_FILE was not produced — apiserver may not have exited cleanly. This run has NO allocation profile recorded." >&2
      DHAT_HEAP_MISMATCH=1
    fi
  fi
fi

if [ "$PROFILE" -eq 0 ]; then
  # Non-profile paths never stop the apiserver (a plain sonobuoy run and
  # --stack-only both deliberately leave the whole stack running — see
  # ai/prompts/vm-operations.md) so "before the teardown that stops the
  # apiserver" is trivially satisfied by any point, including here. The
  # sampler itself is still reaped so it doesn't outlive this invocation of
  # run-all.sh; re-run "sample-run-metrics.sh start" by hand to keep
  # monitoring a --stack-only session left running for manual investigation.
  # shellcheck disable=SC2086
  bash "$DIR/sample-run-metrics.sh" snapshot ${_WORKDIR_ARG} --label pre-teardown ${_VM_ARG}
  # shellcheck disable=SC2086
  bash "$DIR/sample-run-metrics.sh" stop ${_WORKDIR_ARG}
fi

# Re-copy the monitoring artifacts now that they cover the whole run:
# 06-run-sonobuoy.sh already copied a "post-run" snapshot of these into
# $RUN_DIR/monitoring/, but rss.csv/ring-age.csv kept growing afterward and
# the final "pre-teardown" snapshot taken above (--profile or not) isn't
# there yet either. This re-copy must run for EVERY invocation that produced
# a $RUN_DIR (i.e. ran sonobuoy) -- NOT scoped to --profile, even though it
# sits right next to the dhat-heap handling above and looks like it belongs
# to that block. Scoping it to --profile is exactly the bug that was
# fixed: a plain conformance run never stops the apiserver here, so it never
# went through the --profile branch above, and metrics-03-pre-teardown.prom
# (plus any sampler growth since the sonobuoy-retrieve copy) stayed trapped
# under --workdir -- ephemeral/gitignored/worker-scoped -- instead of
# reaching the permanent per-run temp/e2e/<slug>/monitoring/ directory that's
# meant to be the audited artifact set for a run. $RUN_DIR is unset entirely
# under --stack-only (sonobuoy never ran), hence the ${RUN_DIR:-} default.
if [ -n "${RUN_DIR:-}" ]; then
  MONITORING_DIR="$RUN_DIR/monitoring"
  mkdir -p "$MONITORING_DIR"
  [ -f "$WORKDIR/rss.csv" ]      && cp "$WORKDIR/rss.csv" "$MONITORING_DIR/rss.csv"
  [ -f "$WORKDIR/vm-free.csv" ]  && cp "$WORKDIR/vm-free.csv" "$MONITORING_DIR/vm-free.csv"
  [ -f "$WORKDIR/ring-age.csv" ] && cp "$WORKDIR/ring-age.csv" "$MONITORING_DIR/ring-age.csv"
  cp "$WORKDIR"/metrics-*.prom "$MONITORING_DIR/" 2>/dev/null || true
  cp "$WORKDIR"/kcm-metrics-*.prom "$MONITORING_DIR/" 2>/dev/null || true
  echo "Monitoring artifacts: $MONITORING_DIR"
fi

banner "Done"

# Fail the whole invocation's exit code (after all cleanup above has already
# run) if a --profile run's dhat heap couldn't be verified as belonging to
# this run's own apiserver PID — sonobuoy's own pass/fail is unaffected, but
# an operator or CI relying on this script's exit code must be able to tell
# that this run's allocation profile is missing or untrustworthy without
# having to notice one ERROR line buried in a long log.
if [ "$DHAT_HEAP_MISMATCH" -eq 1 ]; then
  echo "ERROR: this run's dhat allocation profile is missing or could not be verified — see the ERROR above" >&2
  exit 1
fi
if [ "$SONOBUOY_RC" -ne 0 ]; then
  if [ "$SONOBUOY_RC" -eq "$SONOBUOY_EXIT_SPEC_FAILURES" ]; then
    echo "ERROR: sonobuoy run had spec failures (exit $SONOBUOY_RC) — see the results summary above" >&2
  else
    echo "ERROR: sonobuoy run failed to produce results (exit $SONOBUOY_RC) — see the output above" >&2
  fi
  exit "$SONOBUOY_RC"
fi
