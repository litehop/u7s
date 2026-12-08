#!/usr/bin/env bash
# Full teardown for the conformance stack — kills host processes, kills
# in-VM processes, and deletes the VM so the next run starts clean.
#
# Usage:
#   scripts/conformance/reset.sh [--vm <name>] [--workdir <path>]
#                                 [--extra-node <vm>] [--host-only]
#                                 [--port <N>] [--konnectivity-server-port <N>]
#
# --port / --konnectivity-server-port are accepted (run-all.sh passes them
#   unconditionally) but are documented no-ops: host processes are killed by
#   cmdline pattern, never by port number -- see workdir_kill_pattern in scripts/_kill-pattern.sh.
#
# After this script:
#   - ./temp/u7s/ is gone (DB, certs, kubeconfig, PID files all wiped)
#   - The VM is deleted (full disk wipe — no stale certs/containers). If
#     --extra-node is given, that VM is deleted too — --reset means "fresh
#     everything", not "fresh primary, stale peer" (Lima only applies a yaml's
#     `networks:` stanza at instance creation, so an extra node left over from
#     before that stanza existed would otherwise be silently reused on a
#     network with no route to the freshly-recreated primary).
#
# --host-only: kill this worktree's host-side processes (apiserver, scheduler,
#   konnectivity-server) and exit immediately after — skip wiping $WORKDIR and
#   skip all VM teardown. Intended as a worker's final teardown step, run right
#   before `git worktree remove`: those three processes do NOT die with the
#   worktree (apiserver/scheduler are plain backgrounded processes,
#   konnectivity-server is started via `disown`) and otherwise squat on this
#   VM slot's ports for the next worker to collide with (bd memory
#   worktree-remove-does-not-kill-host-processes). --extra-node's only
#   host-side artifact — its kubelet-port hostPort forward — is owned by that
#   VM's own Lima hostagent, not a standalone process, so it dies with the VM
#   and needs no extra handling here; --host-only leaving the VM alone is
#   correct, not a gap.
#
# --store-only: keep the provisioned VM, $WORKDIR's CA/kubeconfig/keys and the host
#   binary, but make the next bring-up a first boot. Kills host processes, deletes
#   $WORKDIR/state.db* (the apiserver's whole store), and in each running VM
#   (--vm and --extra-node) stops kubelet/KCM/sonobuoy, removes every pod sandbox
#   and wipes /var/lib/kubelet (pod dirs, volume and manager checkpoints; the kubelet's
#   certs live under /etc/u7s-rig/kubelet/pki and survive). A stopped VM is started first so its disk is wiped too. Takes
#   seconds, vs 15-20 min for the VM reprovision --reset does. Without it, boot-time
#   code (manifest apply, allocator seeding, migrations) only ever sees an existing store.
#
# To resume a fresh run:
#   scripts/conformance/run-all.sh
set -euo pipefail

# shellcheck source=scripts/_kill-pattern.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/_kill-pattern.sh"
# shellcheck source=scripts/conformance/_lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/_lib.sh"

# Host processes are killed by full cmdline (binary name + this workdir's
# path) via workdir_kill_pattern, never by "whatever holds this port": a blanket
# 'lsof -ti tcp:$PORT | kill' also matches Lima's shared 'limactl usernet'
# daemon, which proxies guest VM connections through the same host port, and
# SIGTERMing it breaks guest->host connectivity for every OTHER worker VM on
# the Lima network. A cmdline match can never hit it.

# Pure: lists still-alive PIDs matching any component's workdir_kill_pattern
# pattern for this workdir, one "component pid" line per survivor. The kill
# attempts above are all '... || true': pkill's exit code can't tell "matched
# and killed" apart from "nothing matched", so without re-checking here, an
# apiserver-less scheduler+konnectivity-server orphan pair whose pid files
# were stale/absent (relying entirely on the cmdline fallback) or a process
# that ignores SIGTERM could survive while this script still reports success.
host_process_survivors() {
  local workdir="$1"
  local component pattern surv_pid
  for component in apiserver scheduler konnectivity-server sample-run-metrics; do
    pattern="$(workdir_kill_pattern "$component" "$workdir")"
    for surv_pid in $(pgrep -f "$pattern" 2>/dev/null || true); do
      printf '%s %s\n' "$component" "$surv_pid"
    done
  done
}

# SIGKILL is not synchronous: 'kill -0 $pid' checked immediately after
# 'kill -9 $pid' can still report the PID alive for a brief moment before the
# kernel finishes tearing the process down (confirmed live), which would
# otherwise make teardown_vm() spuriously fail a reset that actually worked.
# Poll briefly before concluding the kill genuinely failed.
pid_still_alive_after_kill() {
  local pid="$1"
  for _ in 1 2 3 4 5; do
    kill -0 "$pid" 2>/dev/null || return 1
    sleep 0.2
  done
  kill -0 "$pid" 2>/dev/null
}

teardown_vm() {
  local vm="$1"
  local vm_dir="${HOME}/.lima/${vm}"
  local ha_pidfile="${vm_dir}/ha.pid"
  local ha_sock="${vm_dir}/ha.sock"

  # Capture the hostagent PID *before* delete, not after: a hostagent spawned
  # by a LATER provisioning step overwrites this same pidfile with its own
  # PID, so reading it post-delete can silently point at the wrong (new,
  # innocent) process instead of the one we're actually trying to reap.
  local ha_pid=""
  if [ -f "$ha_pidfile" ]; then
    ha_pid="$(cat "$ha_pidfile")"
  fi

  if grep -q "^${vm}$" < <(limactl list --format '{{.Name}}' 2>/dev/null); then
    local vm_status
    vm_status="$(limactl list --format '{{.Name}} {{.Status}}' 2>/dev/null | awk "/^${vm} / {print \$2}")"
    if [ "$vm_status" = "Running" ]; then
      echo "[reset] Stopping processes inside $vm VM ..."
      # limactl shell connects as the unprivileged 'lima' user; kubelet and
      # kube-controller-manager run as root in the guest, so a plain pkill
      # fails with "Operation not permitted" and never actually kills them
      # (confirmed live — 'sudo' is required here, not optional hardening).
      # '|| true' tolerates pkill's exit 1 ("no matching process"), which is
      # the normal case when a component already died or was never started;
      # stderr is left visible so a real sudo/permission regression shows up.
      limactl shell "$vm" sudo pkill -f kubelet                || true
      limactl shell "$vm" sudo pkill -f kube-controller-manager || true
      limactl shell "$vm" sudo pkill -f 'u7s-kcm-rus[t]'        || true
      limactl shell "$vm" sudo pkill -f sonobuoy                || true
    else
      echo "[reset] $vm VM exists but is not running (status: $vm_status) — skipping in-VM kill"
    fi
  else
    echo "[reset] $vm VM does not exist — skipping in-VM kill"
  fi

  echo "[reset] Deleting $vm VM (full disk wipe) ..."
  # No '|| true': 'limactl delete --force' on an already-absent VM exits 0
  # with just a warning (confirmed live), so a nonzero exit here is a real
  # failure and 'set -e' should abort the reset rather than let a stale VM
  # silently linger with the next run's fresh CA layered on top of it.
  limactl delete --force "$vm"

  # 'limactl delete --force' is not reliable about actually terminating the
  # underlying hostagent OS process: it can survive, get reparented to
  # launchd, and keep squatting on the VM's forwarded kubelet port for hours
  # across later --reset cycles (confirmed live) — every exec/log/attach call
  # then silently hits the zombie's stale, now-CA-mismatched cert instead of
  # the freshly-provisioned guest, while everything else looks clean. Verify
  # the PID captured above is actually dead; if not, kill it and re-verify.
  if [ -n "$ha_pid" ] && kill -0 "$ha_pid" 2>/dev/null; then
    echo "[reset]   hostagent PID $ha_pid for $vm survived 'limactl delete' — killing it"
    # '|| true': tolerates the tiny race where the process dies between the
    # kill -0 check above and this kill -9; the re-check below still catches
    # a genuine failure to kill.
    kill -9 "$ha_pid" 2>/dev/null || true
    if pid_still_alive_after_kill "$ha_pid"; then
      echo "[reset] ERROR: hostagent PID $ha_pid for $vm still alive after SIGKILL" >&2
      return 1
    fi
  fi

  # Backstop beyond the pidfile: search by the VM's own socket path for any
  # other stray 'limactl hostagent' process still bound to it (e.g. one whose
  # PID was never in ha.pid to begin with). Match the full socket path, not a
  # bare VM-name substring — "lima-node" is a substring of "lima-node-2" and
  # "lima-node-3", so a name-only match could kill a sibling VM's hostagent.
  local stray_pids
  stray_pids="$(pgrep -f "$(workdir_kill_pattern lima-hostagent "$ha_sock")" 2>/dev/null || true)"
  if [ -n "$stray_pids" ]; then
    echo "[reset]   found stray hostagent process(es) for $vm bound to $ha_sock — killing: $stray_pids"
    # shellcheck disable=SC2086 # word-split intentionally: pgrep can return multiple PIDs, one per line.
    kill -9 $stray_pids
    for p in $stray_pids; do
      if pid_still_alive_after_kill "$p"; then
        echo "[reset] ERROR: stray hostagent PID $p for $vm still alive after SIGKILL" >&2
        return 1
      fi
    done
  fi
}

wipe_store() {
  local workdir="$1"
  echo "[reset] Removing apiserver store $workdir/state.db* ..."
  rm -f "$workdir"/state.db "$workdir"/state.db-*
  # Staged manifests carry the previous run's CIDRs; the apiserver boot-applies them
  # before lima-start re-renders, and a Service IP outside the new range is a 422.
  rm -f "$workdir"/manifests/*.yaml
}

# Everything on the guest that outlives the store and would mask a first boot:
# pod sandboxes/containers, kubelet pod dirs and checkpoints. kubelet's pki/ stays
# (its certs chain to the kept CA).
wipe_guest_state() {
  local vm="$1" vm_status
  if ! grep -q "^${vm}$" < <(limactl list --format '{{.Name}}' 2>/dev/null); then
    echo "[reset] $vm VM does not exist — nothing to wipe in the guest"
    return 0
  fi
  vm_status="$(limactl list --format '{{.Name}} {{.Status}}' 2>/dev/null | awk "/^${vm} / {print \$2}")"
  if [ "$vm_status" != "Running" ]; then
    echo "[reset] Starting stopped $vm VM to wipe its guest state ..."
    lima_assert_pin_stamp "$vm" "$(dirname "${BASH_SOURCE[0]}")/../../lima/kubelet.yaml" || exit 1
    limactl start "$vm"
  fi
  echo "[reset] Wiping kubelet/pod state inside $vm ..."
  limactl shell "$vm" sudo bash -c '
    systemctl stop kubelet 2>/dev/null || true
    pkill -f '[k]cm-supervisor' || true
    pkill -f '[k]ube-controller-manager' || true
    pkill -f '[u]7s-kcm-rust' || true
    pkill -f '[u]7s-kcm-signing-sync' || true
    pkill -f '[s]onobuoy' || true
    if command -v crictl >/dev/null 2>&1; then crictl rmp -fa >/dev/null 2>&1 || true; fi
    rm -rf /var/lib/cni/networks /run/flannel/subnet.env
    ip link delete cni0 2>/dev/null || true
    ip link delete flannel.1 2>/dev/null || true
    findmnt -rn -o TARGET | grep -e "^/var/lib/kubelet/" -e "^/run/netns/" | sort -r | xargs -r umount -l 2>/dev/null || true
    [ ! -d /var/lib/kubelet ] || find /var/lib/kubelet -mindepth 1 -maxdepth 1 -exec rm -rf {} +
  '
}

# Succeeds only when <workdir> resolves (physically, so symlinks and ".."
# cannot escape) to a strict subdirectory of <checkout>/temp for some checkout
# listed by `git worktree list` (main checkout and every linked worktree).
# A checkout whose temp is itself a symlink is skipped.
# Full mode runs `rm -rf` on it, so anything else -- $PWD, a repo root, $HOME,
# / -- is refused.
workdir_allowed() {
  local wd="$1" p rest="" base wt
  case "/$wd/" in */../*) return 1 ;; esac
  p="$wd"
  while [ ! -d "$p" ]; do
    rest="/$(basename "$p")$rest"
    p="$(dirname "$p")"
  done
  p="$(cd "$p" && pwd -P)$rest"
  while IFS= read -r wt; do
    [ -d "$wt" ] || continue
    [ -L "$wt/temp" ] && continue
    base="$(cd "$wt" && pwd -P)/temp"
    if [ -d "$base" ]; then base="$(cd "$base" && pwd -P)"; fi
    case "$p" in "$base"/?*) return 0 ;; esac
  done < <(git worktree list --porcelain 2>/dev/null | sed -n 's/^worktree //p')
  return 1
}

main() {
  local WORKDIR="$PWD/temp/u7s"
  local VM_NAME="${U7S_VM_NAME:-lima-node}"
  local EXTRA_NODE=""
  local HOST_ONLY=0
  local STORE_ONLY=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --workdir) WORKDIR="$2"; shift 2 ;;
      --vm) VM_NAME="$2"; shift 2 ;;
      --extra-node) EXTRA_NODE="$2"; shift 2 ;;
      --host-only) HOST_ONLY=1; shift ;;
      --store-only) STORE_ONLY=1; shift ;;
      # --port and --konnectivity-server-port: see the usage-banner note above.
      --port) shift 2 ;;
      --konnectivity-server-port) shift 2 ;;
      *) echo "Unknown argument: $1" >&2; exit 1 ;;
    esac
  done

  # An empty value would canonicalise to "$PWD/" and later feed the kill
  # patterns and the `rm -rf` below.
  if [ -z "$WORKDIR" ]; then
    echo "[reset] ERROR: --workdir must not be empty" >&2
    exit 1
  fi

  # The start scripts launch processes with WORKDIR="$(cd "$WORKDIR" && pwd)",
  # so the kill patterns only match that exact canonical string: a relative or
  # unclean spelling ("$PWD/./temp/u7s") would match nothing. Canonicalise the
  # same way; a not-yet-existing WORKDIR (fresh worktree's first --reset) has
  # no process to match, so fall back to a plain absolute prefix.
  if [ -d "$WORKDIR" ]; then
    WORKDIR="$(cd "$WORKDIR" && pwd)"
  else
    case "$WORKDIR" in
      /*) ;;
      *) WORKDIR="$PWD/${WORKDIR#./}" ;;
    esac
  fi

  # Runs before any kill so a refusal has no side effects in either mode.
  if ! workdir_allowed "$WORKDIR"; then
    echo "[reset] ERROR: refusing --workdir $WORKDIR: it must be a strict subdirectory of <checkout>/temp/ for a checkout of this repo (git worktree list), with no '..' or symlink escape" >&2
    exit 1
  fi

  # A full reset deletes the slot VM and the next bring-up can only re-clone lima-golden, so
  # a stale golden must stop it before anything is deleted.
  if [ "$HOST_ONLY" -eq 0 ] && [ "$STORE_ONLY" -eq 0 ]; then
    lima_assert_pin_stamp lima-golden "$(dirname "${BASH_SOURCE[0]}")/../../lima/kubelet.yaml" || exit 1
  fi

  echo "=== [reset] Conformance teardown ==="

  # ── 1. Kill host processes ──────────────────────────────────────────────

  echo "[reset] Stopping host processes ..."

  local name pidfile pid
  for name in apiserver scheduler; do
    pidfile="$WORKDIR/${name}.pid"
    if [ -f "$pidfile" ]; then
      pid="$(cat "$pidfile")"
      if kill -0 "$pid" 2>/dev/null; then
        echo "[reset]   killing u7s-${name} (PID $pid)"
        kill "$pid" 2>/dev/null || true
      else
        echo "[reset]   u7s-${name} PID $pid already gone"
      fi
    fi
  done

  # Fallback, scoped by cmdline (see the note above host_process_survivors).
  pkill -f "$(workdir_kill_pattern apiserver "$WORKDIR")" 2>/dev/null || true
  pkill -f "$(workdir_kill_pattern scheduler "$WORKDIR")" 2>/dev/null || true

  # --install mode's only host process: the ssh tunnel to the VM's apiserver. Pidfile only,
  # and only if the pid is still an ssh -L, so a recycled pid is never signalled.
  if [ -f "$WORKDIR/install-tunnel.pid" ]; then
    read -r pid port < "$WORKDIR/install-tunnel.pid" || true
    if is_install_tunnel_pid "$pid" "$port"; then
      echo "[reset]   killing install-mode apiserver tunnel (PID $pid)"
      kill "$pid" 2>/dev/null || true
    fi
    rm -f "$WORKDIR/install-tunnel.pid"
  fi

  # The run-metrics sampler (started by run-all.sh alongside the stack, see
  # sample-run-metrics.sh) is a peer of apiserver/scheduler for teardown
  # purposes too — without this, a --stack-only session's sampler survives
  # `rm -rf "$WORKDIR"` below as an orphan still appending to its now-unlinked
  # CSVs. Its own `stop` does the SIGTERM+poll reap; harmless if none is running.
  bash "$(dirname "${BASH_SOURCE[0]}")/sample-run-metrics.sh" stop --workdir "$WORKDIR" >/dev/null 2>&1 || true
  pkill -f "$(workdir_kill_pattern sample-run-metrics "$WORKDIR")" 2>/dev/null || true

  # konnectivity-server is started via `disown` (scripts/u7s-start.sh), so it survives
  # even after its origin worktree is deleted, still bound to this port slot and still
  # serving its old CA-signed cert. If left running, the next run's fresh CA/agent
  # reject that stale cert with "certificate signed by unknown authority ... ECDSA
  # verification failure" — kill it before regenerating certs, scoped by cmdline.
  pkill -f "$(workdir_kill_pattern konnectivity-server "$WORKDIR")" 2>/dev/null || true

  if [ "$HOST_ONLY" -eq 1 ]; then
    # Verify-then-report: SIGTERM is not synchronous, so poll briefly (same
    # pattern as pid_still_alive_after_kill below) before concluding a
    # survivor is real. Never print "Done" / exit 0 while a targeted process
    # is still alive — that's exactly the silent-success bug this guards
    # against. Scoped to --host-only: the full reset path below deletes the
    # VM regardless (a stray host process there doesn't leave a stale VM
    # slot behind the way it does for --host-only's "worker teardown" use
    # case), so it must keep its pre-existing behavior of not aborting here.
    local survivors=""
    local _try
    for _try in 1 2 3 4 5; do
      survivors="$(host_process_survivors "$WORKDIR")"
      [ -z "$survivors" ] && break
      sleep 0.2
    done
    if [ -n "$survivors" ]; then
      echo "[reset] ERROR: host process(es) survived the kill attempt:" >&2
      while read -r surv_component surv_pid; do
        echo "[reset]   ${surv_component} (PID ${surv_pid}) still alive" >&2
      done <<< "$survivors"
      exit 1
    fi

    echo "[reset] --host-only: skipping \$WORKDIR wipe and VM teardown"
    echo "[reset] Done (host-only)."
    exit 0
  fi

  if [ "$STORE_ONLY" -eq 1 ]; then
    # Same verify-then-report as --host-only; the store must not be deleted
    # under a live apiserver.
    local survivors="" _try
    for _try in 1 2 3 4 5; do
      survivors="$(host_process_survivors "$WORKDIR")"
      [ -z "$survivors" ] && break
      sleep 0.2
    done
    if [ -n "$survivors" ]; then
      echo "[reset] ERROR: host process(es) survived the kill attempt:" >&2
      while read -r surv_component surv_pid; do
        echo "[reset]   ${surv_component} (PID ${surv_pid}) still alive" >&2
      done <<< "$survivors"
      exit 1
    fi
    wipe_store "$WORKDIR"
    wipe_guest_state "$VM_NAME"
    if [ -n "$EXTRA_NODE" ]; then
      wipe_guest_state "$EXTRA_NODE"
    fi
    echo "[reset] Done (store-only). VM(s) kept; next bring-up is a first boot."
    exit 0
  fi

  # ── 2. Wipe host state ───────────────────────────────────────────────────

  if [ -d "$WORKDIR" ]; then
    echo "[reset] Removing $WORKDIR ..."
    rm -rf "$WORKDIR"
  else
    echo "[reset] $WORKDIR already absent"
  fi

  # ── 3. Kill in-VM processes + delete the VM (best-effort) ────────────────
  # Applied to the primary VM and, if named, the --extra-node VM — see the
  # --extra-node usage note above for why the extra node must not be skipped.

  teardown_vm "$VM_NAME"
  if [ -n "$EXTRA_NODE" ]; then
    teardown_vm "$EXTRA_NODE"
  fi

  echo "[reset] Done. Run scripts/conformance/run-all.sh for a fresh conformance run."
}

# `<script> __call <fn> [args...]` invokes a single pure function (e.g.
# workdir_kill_pattern) from a test, without running the actual teardown --
# same convention as scripts/worktree-hygiene.sh.
if [[ "${BASH_SOURCE[0]:-$0}" == "${0}" ]]; then
  if [ "${1:-}" = "__call" ]; then
    shift
    "$@"
  else
    main "$@"
  fi
fi
