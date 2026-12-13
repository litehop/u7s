#!/usr/bin/env bash
# Regression test for scripts/changelog-assemble.sh: release finalization must
# fold [Unreleased] and all fragments into one well-formed release section, and
# must not silently lose, duplicate or half-consume entries.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib/drain-grep.sh"

DIR="$(cd "$(dirname "$0")" && pwd)"
SCRIPT="$DIR/changelog-assemble.sh"
SECTION="$DIR/changelog-section.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi
}

setup() {
  rm -rf "$tmp/w"; mkdir -p "$tmp/w/frags"
  cat > "$tmp/w/CHANGELOG.md" <<'EOF'
# Changelog

Intro text.

## [Unreleased]

### Added

- added from unreleased
  wrapped line

### Fixed

- fixed one

### Added

- added duplicate heading

## [0.5.0] - 2026-12-11

### Added

- old release thing
EOF
  printf 'Added\n- added from fragment\n' > "$tmp/w/frags/b-slug.md"
  printf 'Security\n\n- secured from fragment\n\n' > "$tmp/w/frags/a-slug.md"
  printf 'Breaking\n- broke from fragment\n' > "$tmp/w/frags/c-slug.md"
  printf '# Changelog fragments\n\nreadme text\n' > "$tmp/w/frags/README.md"
}
run() { bash "$SCRIPT" "$@" >"$tmp/out" 2>"$tmp/err"; }
count() { grep -c -- "$1" "$tmp/w/CHANGELOG.md" || true; }

setup
rc=0; run v1.0.0 "$tmp/w/CHANGELOG.md" "$tmp/w/frags" || rc=$?
assert "assemble succeeds on unreleased body plus fragments" "$([ "$rc" = 0 ] && echo 1 || echo 0)"

rel="$(bash "$SECTION" 1.0.0 "$tmp/w/CHANGELOG.md" 2>/dev/null || true)"
assert "release section is readable by changelog-section.sh (the release workflow publishes it)" "$(printf '%s' "$rel" | drain_grep -q 'added from fragment' && echo 1 || echo 0)"
assert "unreleased entries land in the release section" "$(printf '%s' "$rel" | drain_grep -q 'added from unreleased' && printf '%s' "$rel" | drain_grep -q 'fixed one' && echo 1 || echo 0)"
assert "every fragment section lands in the release (a dropped fragment is a lost user-visible note)" "$(printf '%s' "$rel" | drain_grep -q 'secured from fragment' && printf '%s' "$rel" | drain_grep -q 'broke from fragment' && echo 1 || echo 0)"
assert "duplicate ### Added headings are folded into one" "$([ "$(printf '%s\n' "$rel" | grep -c '^### Added$')" = 1 ] && printf '%s' "$rel" | drain_grep -q 'added duplicate heading' && echo 1 || echo 0)"
assert "each section heading appears once across unreleased and fragments" "$([ "$(printf '%s\n' "$rel" | grep -c '^### ')" = 4 ] && echo 1 || echo 0)"
assert "sections follow the changelog's Breaking/Added/Changed/Fixed/Security order" "$([ "$(printf '%s\n' "$rel" | grep '^### ' | tr '\n' ' ')" = '### Breaking ### Added ### Fixed ### Security ' ] && echo 1 || echo 0)"
assert "entries merge in order: unreleased body first, then fragments by filename" "$(printf '%s\n' "$rel" | awk '/added from unreleased/{a=NR} /added duplicate/{b=NR} /added from fragment/{c=NR} END{exit !(a<b && b<c)}' && echo 1 || echo 0)"
assert "wrapped continuation lines are preserved" "$(drain_grep -qxF '  wrapped line' "$tmp/w/CHANGELOG.md" && echo 1 || echo 0)"
assert "fragment padding blank lines are trimmed (no stray blank bullets)" "$(printf '%s\n' "$rel" | drain_grep -qxF -- '- secured from fragment' && echo 1 || echo 0)"
assert "fresh Unreleased heading is left empty" "$(bash "$SECTION" Unreleased "$tmp/w/CHANGELOG.md" >/dev/null 2>&1 && echo 0 || echo 1)"
assert "Unreleased sits above the new release" "$(awk '/^## \[/{print $2}' "$tmp/w/CHANGELOG.md" | tr '\n' ' ' | drain_grep -q '^\[Unreleased\] \[1.0.0\] \[0.5.0\] $' && echo 1 || echo 0)"
assert "release heading carries today's UTC date" "$(grep -q "^## \[1.0.0\] - $(date -u +%F)\$" "$tmp/w/CHANGELOG.md" && echo 1 || echo 0)"
assert "previous release and preamble are untouched" "$(grep -q 'old release thing' "$tmp/w/CHANGELOG.md" && grep -q '^Intro text.$' "$tmp/w/CHANGELOG.md" && echo 1 || echo 0)"
assert "consumed fragments are deleted (else they are published twice next release)" "$([ ! -e "$tmp/w/frags/a-slug.md" ] && [ ! -e "$tmp/w/frags/b-slug.md" ] && [ ! -e "$tmp/w/frags/c-slug.md" ] && echo 1 || echo 0)"
assert "README in the fragment dir is kept and not assembled" "$([ -e "$tmp/w/frags/README.md" ] && ! grep -q 'readme text' "$tmp/w/CHANGELOG.md" && echo 1 || echo 0)"

# Malformed input must change nothing.
bad() { # name content
  setup
  printf '%b' "$2" > "$tmp/w/frags/bad.md"
  cp "$tmp/w/CHANGELOG.md" "$tmp/w/before.md"
  rc=0; run 1.0.0 "$tmp/w/CHANGELOG.md" "$tmp/w/frags" || rc=$?
  assert "$1 is rejected loudly" "$([ "$rc" != 0 ] && grep -q 'bad.md' "$tmp/err" && echo 1 || echo 0)"
  assert "$1 leaves CHANGELOG.md and all fragments untouched (no half-finished release)" "$(cmp -s "$tmp/w/before.md" "$tmp/w/CHANGELOG.md" && [ -e "$tmp/w/frags/bad.md" ] && [ -e "$tmp/w/frags/a-slug.md" ] && echo 1 || echo 0)"
}
bad "unknown section name" 'Misc\n- thing\n'
bad "lowercase section name" 'fixed\n- thing\n'
bad "fragment with no entry" 'Fixed\n'
bad "entry that is not a bullet" 'Fixed\nplain text\n'

setup
rc=0; run 1.0.0 "$tmp/w/CHANGELOG.md" "$tmp/w/frags" || rc=$?
cp "$tmp/w/CHANGELOG.md" "$tmp/w/before.md"
printf 'Added\n- again\n' > "$tmp/w/frags/d.md"
rc=0; run 1.0.0 "$tmp/w/CHANGELOG.md" "$tmp/w/frags" || rc=$?
assert "existing version section is refused (would publish two sections for one tag)" "$([ "$rc" != 0 ] && cmp -s "$tmp/w/before.md" "$tmp/w/CHANGELOG.md" && [ -e "$tmp/w/frags/d.md" ] && echo 1 || echo 0)"

setup
printf 'Added\n- x\n' > "$tmp/w/frags/d.md"
sed -i.bak 's/^### Fixed$/### Bogus/' "$tmp/w/CHANGELOG.md"
cp "$tmp/w/CHANGELOG.md" "$tmp/w/before.md"
rc=0; run 1.0.0 "$tmp/w/CHANGELOG.md" "$tmp/w/frags" || rc=$?
assert "unknown heading in Unreleased is rejected without consuming fragments" "$([ "$rc" != 0 ] && cmp -s "$tmp/w/before.md" "$tmp/w/CHANGELOG.md" && [ -e "$tmp/w/frags/d.md" ] && echo 1 || echo 0)"

setup
rm -f "$tmp/w/frags"/*-slug.md
printf '# Changelog\n\n## [Unreleased]\n\n## [0.5.0] - 2026-12-11\n\n- old\n' > "$tmp/w/CHANGELOG.md"
rc=0; run 1.0.0 "$tmp/w/CHANGELOG.md" "$tmp/w/frags" || rc=$?
assert "empty release is refused (an empty section fails the release workflow later)" "$([ "$rc" != 0 ] && ! grep -q '^## \[1.0.0\]' "$tmp/w/CHANGELOG.md" && echo 1 || echo 0)"

setup
printf '# Changelog\n\n## [Unreleased]\n\n### Benchmark\n\n- bench line\n\n### Added\n\n- a thing\n\n## [0.5.0] - 2026-12-11\n\n- old\n' > "$tmp/w/CHANGELOG.md"
rm -f "$tmp/w/frags"/*-slug.md
rc=0; run 1.0.0 "$tmp/w/CHANGELOG.md" "$tmp/w/frags" || rc=$?
rel="$(bash "$SECTION" 1.0.0 "$tmp/w/CHANGELOG.md" 2>/dev/null || true)"
assert "### Benchmark in Unreleased is accepted and ends the release section (minor releases end with it; rejecting it blocks their release)" "$([ "$rc" = 0 ] && [ "$(printf '%s\n' "$rel" | grep '^### ' | tail -n 1)" = '### Benchmark' ] && printf '%s' "$rel" | drain_grep -q 'bench line' && echo 1 || echo 0)"

rc=0; bash "$SCRIPT" >/dev/null 2>&1 || rc=$?
assert "no version argument fails" "$([ "$rc" != 0 ] && echo 1 || echo 0)"
setup
rc=0; run latest "$tmp/w/CHANGELOG.md" "$tmp/w/frags" || rc=$?
assert "non-version argument fails" "$([ "$rc" != 0 ] && echo 1 || echo 0)"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
