#!/usr/bin/env bash
# Unit test for dry-run-spec-count.sh against a stub limactl: the count must come from ginkgo's
# own "Will run N of M specs" line, and output without it must fail loudly, since a guessed 0
# would silently drop the disruptive pass.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$(( PASS + 1 )); else echo "FAIL: $1"; FAIL=$(( FAIL + 1 )); fi
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin"
cat > "$TMP/bin/limactl" <<'STUB'
#!/bin/sh
cat > /dev/null
printf '%s\n' "$STUB_OUT"
STUB
chmod +x "$TMP/bin/limactl"

count() {
  PATH="$TMP/bin:$PATH" "$DIR/dry-run-spec-count.sh" --vm v --image img --focus 'x' --label-filter Disruptive "$@"
}

OUT="$(STUB_OUT=$'Running Suite\nWill run 3 of 3206 specs\n' count 2>/dev/null)"
assert "prints the N from ginkgo's 'Will run N of M specs'" "$([ "$OUT" = "3" ] && echo 1 || echo 0)"
OUT="$(STUB_OUT=$'Will run 0 of 3206 specs' count 2>/dev/null)"
assert "a selection with no specs prints 0" "$([ "$OUT" = "0" ] && echo 1 || echo 0)"
rc=0
STUB_OUT=$'panic: no kubeconfig' count >/dev/null 2>&1 || rc=$?
assert "output without the 'Will run' line fails instead of reporting a count" "$([ "$rc" -ne 0 ] && echo 1 || echo 0)"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" -eq 0 ]
