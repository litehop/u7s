#!/usr/bin/env bash
# `limactl start` forks the shared user-v2 `limactl usernet` daemon, which inherits the caller's
# cwd and outlives it; started from a worker worktree it pins that worktree BUSY. backend.sh's
# vm_create must therefore run `limactl start` from a cwd outside the repo.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd -P)"
REPO="$(cd "$HERE/../.." && pwd -P)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$TMP/bin" "$TMP/home" "$TMP/logs"
cat > "$TMP/bin/limactl" <<'STUB'
#!/usr/bin/env bash
echo "$(pwd -P) $*" >> "$LIMACTL_LOG"
exit 0
STUB
chmod +x "$TMP/bin/limactl"

export PATH="$TMP/bin:$PATH" HOME="$TMP/home" LIMACTL_LOG="$TMP/limactl.log"
: > "$LIMACTL_LOG"

cd "$REPO"
rc=0
(BACKEND=lima MEMORY=1GiB; . "$HERE/backend.sh"; vm_create u7s-rg-neutral "$TMP/logs") || rc=$?

FAIL=0
if [ "$rc" != 0 ] || ! grep -q ' start u7s-rg-neutral' "$LIMACTL_LOG"; then
  echo "FAIL: vm_create did not reach 'limactl start' (rc=$rc); test is not exercising the spawn path"
  cat "$LIMACTL_LOG"
  FAIL=1
fi
if ! grep -q "^$REPO.* create .*$HERE/u7s-vps-1g.yaml" "$LIMACTL_LOG"; then
  echo "FAIL: limactl create no longer gets the absolute template path from the caller's cwd"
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

[ "$FAIL" = 0 ] && echo "PASS: release-gate vm_create ran limactl start outside the repo"
exit "$FAIL"
