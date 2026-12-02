#!/usr/bin/env bash
# Regression test for scripts/ci-cache-gc.sh's selection: deleting a cache a PR or main still
# restores re-colds a 9-minute build, and keeping dead generations is what pushed the repo
# over the 10 GB quota in the first place.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=ci-cache-gc.sh
source "$DIR/ci-cache-gc.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi
}

cat > "$tmp/caches.json" <<'EOF'
[
 {"id":1,"ref":"refs/heads/main","key":"v0-rust-lint-Linux-x64-30e4717d-aaaaaaaa","created_at":"2026-12-01T01:00:00Z"},
 {"id":2,"ref":"refs/heads/main","key":"v0-rust-lint-Linux-x64-30e4717d-bbbbbbbb","created_at":"2026-12-02T01:00:00Z"},
 {"id":3,"ref":"refs/heads/main","key":"v0-rust-build-Linux-x64-30e4717d-bbbbbbbb","created_at":"2026-12-01T01:00:00Z"},
 {"id":4,"ref":"refs/heads/main","key":"v0-rust-build-Linux-x64-55590f80-bbbbbbbb","created_at":"2026-12-02T01:00:00Z"},
 {"id":5,"ref":"refs/heads/main","key":"release-bin-Linux-26.04-X64-rustc 1.100.1 (x)-111","created_at":"2026-12-01T01:00:00Z"},
 {"id":6,"ref":"refs/heads/main","key":"release-bin-Linux-26.04-X64-rustc 1.100.1 (x)-222","created_at":"2026-12-02T01:00:00Z"},
 {"id":7,"ref":"refs/heads/gh-readonly-queue/main/pr-9-abc","key":"release-bin-Linux-26.04-X64-rustc 1.100.1 (x)-222","created_at":"2026-12-02T01:00:00Z"},
 {"id":8,"ref":"refs/pull/10/merge","key":"release-bin-Linux-26.04-X64-rustc 1.100.1 (x)-333","created_at":"2026-12-01T01:00:00Z"},
 {"id":9,"ref":"refs/pull/10/merge","key":"release-bin-Linux-26.04-X64-rustc 1.100.1 (x)-444","created_at":"2026-12-02T01:00:00Z"},
 {"id":10,"ref":"refs/pull/11/merge","key":"release-bin-Linux-26.04-X64-rustc 1.100.1 (x)-555","created_at":"2026-12-02T01:00:00Z"},
 {"id":11,"ref":"refs/heads/main","key":"k8s-bins-1.37.3-amd64","created_at":"2026-12-01T01:00:00Z"},
 {"id":12,"ref":"refs/heads/main","key":"k8s-bins-1.36.7-amd64","created_at":"2026-12-01T01:00:00Z"}
]
EOF

got="$(select_deletions "$tmp/caches.json" '[10]' | sort -n | tr '\n' ' ')"

assert "superseded lockfile generation of a job is deleted, newest kept (1 gone, 2 kept)" \
  "$([[ " $got " == *" 1 "* && " $got " != *" 2 "* ]] && echo 1 || echo 0)"
assert "jobs with different env hashes are distinct classes: neither build entry is deleted" \
  "$([[ " $got " != *" 3 "* && " $got " != *" 4 "* ]] && echo 1 || echo 0)"
assert "older release-bin on main is deleted, newest kept (5 gone, 6 kept)" \
  "$([[ " $got " == *" 5 "* && " $got " != *" 6 "* ]] && echo 1 || echo 0)"
assert "merge-queue entries are deleted even when newest in their class" \
  "$([[ " $got " == *" 7 "* ]] && echo 1 || echo 0)"
assert "open PR keeps its newest release-bin and drops its older one (8 gone, 9 kept)" \
  "$([[ " $got " == *" 8 "* && " $got " != *" 9 "* ]] && echo 1 || echo 0)"
assert "entries of a PR that is no longer open (pull/11) are deleted" \
  "$([[ " $got " == *" 10 "* ]] && echo 1 || echo 0)"
assert "per-version tool caches are never touched" \
  "$([[ " $got " != *" 11 "* && " $got " != *" 12 "* ]] && echo 1 || echo 0)"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
