#!/usr/bin/env bash
# VM backends for burst-gate.sh (sourced, not executed): lima (arm64, local) and gcp (x86_64
# Spot custom n1 1 GiB, installed from the release mirror). Needs BACKEND and, for lima, HERE and
# MEMORY; for gcp, scripts/gcp/lib.sh sourced and gcp_require_config passed.
#
# vm_create NAME LOGDIR   create and start NAME; non-zero if it never became usable (2: up, but gcp image/kernel unreadable)
# vm_trim NAME            lima: stop/mask guest daemons the GCP image lacks (no-op on gcp)
# vm_shell NAME cmd...    run cmd as the login user; arguments keep their quoting
# vm_copy_to NAME DIR SRC...   copy files/directories into DIR on NAME
# vm_copy_from NAME SRC DST    copy a directory out of NAME
# vm_delete NAME
# vm_running NAME         one line describing NAME's state, for the host log

GCP_SSH_TRIES="${GCP_SSH_TRIES:-30}"
GCP_SSH_SLEEP="${GCP_SSH_SLEEP:-10}"

vm_create() {
  local name="$1" logdir="$2" args i
  case "$BACKEND" in
    lima)
      # start forks the shared user-v2 usernet daemon, which inherits cwd and outlives the gate;
      # run it from $HOME so a worktree cwd is never pinned. HERE is absolute, so create is unaffected.
      args=(--name "$name" --tty=false)
      [ -n "$MEMORY" ] && args+=(--memory "$MEMORY")
      limactl create "${args[@]}" "$HERE/u7s-vps-1g.yaml" >"$logdir/lima-create.log" 2>&1 \
        && (cd "$HOME" && command limactl start "$name") >"$logdir/lima-start.log" 2>&1 ;;
    gcp)
      U7S_GCP_MACHINE_TYPE="$GCP_GATE_MACHINE_TYPE" gcp_vps_create "$name" "$(gcp_zone)" 2>&1 | gcp_redact >"$logdir/gcp-create.log" || return 1
      for i in $(seq 1 "$GCP_SSH_TRIES"); do
        if vm_shell "$name" true >/dev/null 2>&1; then
          vm_platform "$name" >"$logdir/platform.txt" 2>>"$logdir/gcp-create.log" && return 0
          echo "$name is up but its image or kernel could not be read" >>"$logdir/gcp-create.log"
          return 2
        fi
        sleep "$GCP_SSH_SLEEP"
      done
      echo "$name never became reachable over IAP ssh" >>"$logdir/gcp-create.log"
      return 1 ;;
  esac
}

# gcp: echoes "image=<resolved image name> kernel=<uname -r>" for NAME; non-zero (and nothing
# echoed) unless both are non-empty. The family resolves at create time, so the boot disk's
# sourceImage is the image the VM actually runs.
vm_platform() {
  local disk image kernel
  disk="$(gcloud compute instances describe "$1" --zone="$(gcp_zone)" --format='value(disks[0].source)' 2>/dev/null)" || return 1
  disk="${disk##*/}"
  [ -n "$disk" ] || { echo "no boot disk found for $1" >&2; return 1; }
  image="$(gcloud compute disks describe "$disk" --zone="$(gcp_zone)" --format='value(sourceImage)' 2>/dev/null)" || return 1
  image="${image##*/}"
  kernel="$(vm_shell "$1" uname -r 2>/dev/null | tr -d '\r\n')"
  [ -n "$image" ] && [ -n "$kernel" ] || { echo "image='$image' kernel='$kernel'" >&2; return 1; }
  echo "image=$image kernel=$kernel"
}

# Lima only: brings the guest to GCP-image parity before install. Ubuntu's cloud image and Lima
# carry ~85 MiB of anon (udisks2, ModemManager, multipathd, polkit, lima-guestagent, and
# 8 glibc arenas in the arm64 kubelet) that the GCP image does not; GCP's own agents are real
# production cost and stay. The kubelet drop-in exists before install writes kubelet.service.
# Host copy-in/out and shell go over ssh, so the guest agent is not needed.
RG_LIMA_TRIM_UNITS="udisks2.service ModemManager.service multipathd.service multipathd.socket polkit.service"
vm_trim() {
  [ "$BACKEND" = lima ] || return 0
  # lima-guestagent.service is a real file under /etc/systemd/system, which mask refuses to replace.
  # shellcheck disable=SC2086
  vm_shell "$1" sudo bash -c "
    install -d /etc/systemd/system/kubelet.service.d &&
    printf '[Service]\nEnvironment=MALLOC_ARENA_MAX=1\n' > /etc/systemd/system/kubelet.service.d/10-gate-arenas.conf &&
    systemctl mask --now $RG_LIMA_TRIM_UNITS &&
    systemctl disable --now lima-guestagent.service"
}

vm_shell() {
  local name="$1"; shift
  case "$BACKEND" in
    lima) limactl shell "$name" "$@" ;;
    gcp) gcp_scrub_stderr gcp_vps_ssh "$name" -- -o ServerAliveInterval=30 "$(printf '%q ' "$@")" ;;
  esac
}

vm_copy_to() {
  local name="$1" dir="$2" f; shift 2
  case "$BACKEND" in
    lima) for f in "$@"; do limactl copy -r "$f" "$name:$dir/" >/dev/null || return 1; done ;;
    gcp) gcp_scrub_stderr gcp_vps_scp --recurse "$@" "$name:$dir/" >/dev/null ;;
  esac
}

vm_copy_from() {
  case "$BACKEND" in
    lima) limactl copy -r "$1:$2" "$3" >/dev/null ;;
    gcp) gcp_scrub_stderr gcp_vps_scp --recurse "$1:$2" "$3" >/dev/null || return 1
         gcp_redact_tree "$3" ;;
  esac
}

# Non-zero if the VM may still exist. A leaked GCP VPS keeps billing, so it is named loudly
# on stderr and in $OUT/leaked-vps.txt.
vm_delete() {
  case "$BACKEND" in
    lima) limactl delete -f "$1" >/dev/null 2>&1 ;;
    gcp)
      gcp_vps_delete "$1" "$(gcp_zone)" >/dev/null 2>&1 && return 0
      echo "LEAKED GCP VPS $1: delete failed; remove it with scripts/gcp/vps.sh down $1" | tee -a "${OUT:-.}/leaked-vps.txt" >&2
      return 1 ;;
  esac
}

vm_running() {
  case "$BACKEND" in
    lima) limactl list 2>/dev/null | rg_other_vms "$1" | tr '\n' ' ' ;;
    gcp) gcloud compute instances list --filter="name=$1" --format='value(status)' 2>/dev/null | tr '\n' ' ' ;;
  esac
}

# Scrubs the gcloud project id from text on stdin (it must never reach logs we paste).
gcp_redact() { sed "$@" "s|${GCP_PROJECT:-@@none@@}|<project>|g"; }

# Runs a command with its stderr scrubbed of the project id; stdout and exit status untouched.
gcp_scrub_stderr() {
  local rc errf
  errf="$(mktemp)"
  "$@" 2>"$errf"; rc=$?
  gcp_redact <"$errf" >&2
  rm -f "$errf"
  return $rc
}

# Scrubs the project id from every file under $1 (copied-out logs echo the guest hostname).
gcp_redact_tree() {
  local f
  while IFS= read -r f; do
    grep -qaF "${GCP_PROJECT:-@@none@@}" "$f" || continue
    gcp_redact <"$f" >"$f.redacted" && mv "$f.redacted" "$f"
  done < <(find "$1" -type f)
}
