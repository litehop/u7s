#!/usr/bin/env bash
# Regression test: the sonobuoy version and sha256 pins in cloud-two-node.sh must equal the ones
# in the e2e-focus-run action. The tarball is installed as root; if one copy of a digest is bumped
# without the other, the CI path or the cloud rig runs an unverified (or wrongly rejected) binary.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
ACTION="$DIR/../../.github/actions/e2e-focus-run/action.yml"
CLOUD="$DIR/cloud-two-node.sh"

PASS=0
FAIL=0

pass() { echo "PASS: $1"; PASS=$(( PASS + 1 )); }
fail() { echo "FAIL: $1"; FAIL=$(( FAIL + 1 )); }

action_digest() { sed -n "s/^ *$1: \\([0-9a-f]\\{64\\}\\)\$/\\1/p" "$ACTION" | sed -n 1p; }
cloud_var() { sed -n "s/^$1=\\(.*\\)\$/\\1/p" "$CLOUD" | sed -n 1p; }
action_version() { sed -n 's|.*releases/download/v\([0-9.]*\)/.*|\1|p' "$ACTION" | sed -n 1p; }

for v in SONOBUOY_SHA256_AMD64 SONOBUOY_SHA256_ARM64; do
  a="$(action_digest "$v")"
  c="$(cloud_var "$v")"
  if [[ "$a" =~ ^[0-9a-f]{64}$ ]] && [ "$a" = "$c" ]; then
    pass "$v matches the action's (both installers must verify the same upstream tarball)"
  else
    fail "$v differs: action '$a', cloud-two-node.sh '$c'"
  fi
done

a="$(action_version)"
c="$(cloud_var SONOBUOY_VERSION)"
if [ -n "$a" ] && [ "$a" = "$c" ]; then
  pass "SONOBUOY_VERSION matches the action's (a digest only verifies its own version)"
else
  fail "SONOBUOY_VERSION differs: action '$a', cloud-two-node.sh '$c'"
fi

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
if [ "$FAIL" -gt 0 ]; then
  exit 1
fi
