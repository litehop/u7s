#!/usr/bin/env bash
# The first VM start on a Lima user-v2 network forks a shared `limactl usernet` daemon that
# inherits the starting process's cwd and outlives it. If that cwd is a worker worktree,
# worktree-hygiene reports the finished worktree BUSY until the network stops. So lima-start.sh
# must run every `limactl start` from a cwd outside the repo, even when launched from inside it.
#
# Runs the REAL lima-start.sh from the repo root against a stub `limactl` that records its cwd.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd -P)"
SCRIPT="$REPO/scripts/conformance/lima-start.sh"

WORKDIR=$(mktemp -d)
trap 'rm -rf "$WORKDIR"' EXIT

# shellcheck source=scripts/conformance/_lib.sh
source "$REPO/scripts/conformance/_lib.sh"
STAMP="$(lima_pin_stamp "$REPO/lima/kubelet.yaml")"

mkdir -p "$WORKDIR/bin" "$WORKDIR/home/.lima/lima-golden" "$WORKDIR/run"
cat > "$WORKDIR/bin/limactl" <<STUB
#!/usr/bin/env bash
echo "\$(pwd -P) \$*" >> "\$LIMACTL_LOG"
case "\$1" in
  list) echo "lima-golden Stopped" ;;
  clone) mkdir -p "\$HOME/.lima/\$3" ;;
  template) echo "$STAMP" ;;
esac
exit 0
STUB
printf '#!/usr/bin/env bash\nexit 0\n' > "$WORKDIR/bin/kubectl"
chmod +x "$WORKDIR/bin/limactl" "$WORKDIR/bin/kubectl"

export PATH="$WORKDIR/bin:$PATH"
export LIMACTL_LOG="$WORKDIR/limactl.log"
export HOME="$WORKDIR/home"
: > "$LIMACTL_LOG"
: > "$WORKDIR/run/kubeconfig"

cd "$REPO"
set +e
bash "$SCRIPT" --vm test-neutral-vm --workdir "$WORKDIR/run" \
  --port 19999 --kubelet-port 19998 >"$WORKDIR/out" 2>&1
set -e

FAIL=0
if ! grep -q ' start ' "$LIMACTL_LOG"; then
  echo "FAIL: lima-start.sh never reached 'limactl start' (test is not exercising the spawn path)"
  cat "$WORKDIR/out"
  FAIL=1
fi
while read -r cwd rest; do
  case "$rest" in start*) ;; *) continue ;; esac
  case "$cwd/" in
    "$REPO"/*)
      echo "FAIL: 'limactl $rest' ran with cwd $cwd inside the repo; a usernet daemon forked from it would pin the worktree BUSY"
      FAIL=1 ;;
  esac
done < "$LIMACTL_LOG"

[ "$FAIL" = 0 ] && echo "PASS: every limactl start ran outside the repo"
exit "$FAIL"
