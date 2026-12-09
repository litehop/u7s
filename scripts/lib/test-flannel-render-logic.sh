#!/usr/bin/env bash
# Logic test for scripts/lib/flannel-render.sh's load-time check.
#
# Why it matters: the library awk-extracts render_flannel/derive_pod_mtu from install.sh. If
# install.sh renames or reformats one, the extract is silently empty and the rig/CI render
# fails much later with an opaque "command not found"; loading must fail loudly instead.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

PASS=0
FAIL=0
check() {
  if [ "$2" = "$3" ]; then
    echo "PASS: $1"; PASS=$((PASS + 1))
  else
    echo "FAIL: $1 -- expected '$2', got '$3'"; FAIL=$((FAIL + 1))
  fi
}

mkdir -p "$tmp/real/lib" "$tmp/renamed/lib"
cp "$ROOT/scripts/lib/flannel-render.sh" "$tmp/real/lib/"
cp "$ROOT/scripts/lib/flannel-render.sh" "$tmp/renamed/lib/"
cp "$ROOT/scripts/install.sh" "$tmp/real/install.sh"
sed 's/^render_flannel() {$/render_flannel_renamed() {/' "$ROOT/scripts/install.sh" > "$tmp/renamed/install.sh"
if cmp -s "$tmp/real/install.sh" "$tmp/renamed/install.sh"; then
  echo "FAIL: sed did not rename render_flannel in install.sh"
  exit 1
fi

bash -c '. "$1"' _ "$tmp/real/lib/flannel-render.sh" >/dev/null 2>&1
check "loads against the real install.sh" 0 "$?"

err="$(bash -c '. "$1"' _ "$tmp/renamed/lib/flannel-render.sh" 2>&1 >/dev/null)"
check "load fails when install.sh renames render_flannel" 1 "$(bash -c '. "$1"' _ "$tmp/renamed/lib/flannel-render.sh" >/dev/null 2>&1; echo $?)"
case "$err" in
  *render_flannel*) check "the error names the missing function" ok ok ;;
  *) check "the error names the missing function" ok "$err" ;;
esac

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
