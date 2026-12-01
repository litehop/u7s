#!/usr/bin/env bash
# Test for scripts/evacuate-e2e-archive.sh against a fixture repo + linked worktree.
# The script is the only sanctioned write into the mayor checkout, so the refuse cases
# (source outside temp/e2e, traversal, symlink escape, prefix lookalike, overwrite,
# main checkout) are what keep it from becoming an arbitrary-copy primitive. Every
# refuse case also asserts the mayor tree is byte-identical afterwards.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$REPO/scripts/evacuate-e2e-archive.sh"

PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi
}

tmp="$(realpath "$(mktemp -d)")"
trap 'rm -rf "$tmp"' EXIT
main="$tmp/main"
wt="$tmp/wt"
git init -q "$main"
git -C "$main" -c user.name=t -c user.email=t@t commit -q --allow-empty -m init
git -C "$main" worktree add -q "$wt" -b wt-branch

mkdir -p "$wt/temp/e2e/run1" "$tmp/outside"
echo data > "$wt/temp/e2e/run1/log"
echo tar > "$wt/temp/e2e/run1.tar.gz"
echo secret > "$tmp/outside/secret"
echo secret > "$wt/not-e2e"
ln -s "$tmp/outside" "$wt/temp/e2e/escape"

run() { (cd "$1" && shift && bash "$SCRIPT" "$@") 2>&1; }

out="$(run "$wt" temp/e2e/run1)" && rc=0 || rc=$?
assert "copies a run dir and prints its destination" "$([ "$rc" = 0 ] && [ "$out" = "$main/temp/e2e/run1" ] && [ -f "$main/temp/e2e/run1/log" ] && echo 1 || echo 0)"

run "$wt" temp/e2e/run1.tar.gz >/dev/null && rc=0 || rc=$?
assert "copies a tarball (evidence archives are usually tarred)" "$([ "$rc" = 0 ] && [ -f "$main/temp/e2e/run1.tar.gz" ] && echo 1 || echo 0)"

snap() {
  (
    cd "$main"
    find . -path ./.git -prune -o -print | sort
    find . -path ./.git -prune -o -type f -exec cksum {} + | sort
    find . -path ./.git -prune -o -type l -print | sort | while IFS= read -r p; do echo "$p -> $(readlink "$p")"; done
    find . -path ./.git -prune -o -print | sort | while IFS= read -r p; do echo "$p $(stat -c %a "$p" 2>/dev/null || stat -f %Lp "$p")"; done
  )
}
# refused <expected-substring> <cwd> <args...>: sets rc, refusal (1 if non-zero exit with the message), untouched (1 if mayor tree identical after)
refused() {
  local want="$1" before
  shift
  before="$(snap)"
  out="$(run "$@")" && rc=0 || rc=$?
  untouched="$([ "$(snap)" = "$before" ] && echo 1 || echo 0)"
  refusal="$([ "$rc" != 0 ] && [[ "$out" == *"$want"* ]] && echo 1 || echo 0)"
}

echo newer > "$wt/temp/e2e/run1/log"
refused 'already exists' "$wt" temp/e2e/run1
assert "refuses an existing destination so earlier evidence is never overwritten" "$refusal"
assert "overwrite refusal leaves the existing archive content unchanged" \
  "$([ "$untouched" = 1 ] && [ "$(cat "$main/temp/e2e/run1/log")" = data ] && echo 1 || echo 0)"

refused 'outside' "$wt" not-e2e
assert "refuses a source outside temp/e2e" "$refusal"
assert "outside-source refusal writes nothing to the mayor checkout" "$untouched"

refused 'outside' "$wt" temp/e2e/../../not-e2e
assert "refuses ../ traversal that textually starts in temp/e2e" "$refusal"
assert "traversal refusal writes nothing to the mayor checkout" "$untouched"

refused 'outside' "$wt" temp/e2e/escape
assert "refuses a symlink in temp/e2e pointing outside it" "$refusal"
assert "symlink-escape refusal writes nothing to the mayor checkout" "$untouched"

mkdir -p "$wt/temp/e2e-evil/run"
echo evil > "$wt/temp/e2e-evil/run/log"
refused 'outside' "$wt" temp/e2e-evil/run
assert "refuses temp/e2e-evil (a bare string-prefix check on temp/e2e would let lookalike dirs into the mayor checkout)" "$refusal"
assert "prefix-lookalike refusal writes nothing to the mayor checkout" "$untouched"

mkdir -p "$wt/temp/e2e/fresh"
echo fresh > "$wt/temp/e2e/fresh/log"
refused 'outside' "$wt" temp/e2e/fresh not-e2e
assert "a refused second argument aborts the whole call" "$refusal"
assert "multi-arg refusal copies nothing, not even the valid first argument (no partial evacuation)" \
  "$([ "$untouched" = 1 ] && [ ! -e "$main/temp/e2e/fresh" ] && echo 1 || echo 0)"

mkdir -p "$wt/temp/e2e/a" "$wt/temp/e2e/b"
echo a > "$wt/temp/e2e/a/dup"
echo b > "$wt/temp/e2e/b/dup"
refused 'two sources' "$wt" temp/e2e/a/dup temp/e2e/b/dup
assert "refuses two sources with the same basename (the second would clobber the first)" "$refusal"
assert "duplicate-basename refusal writes nothing" "$untouched"

mkdir -p "$wt/temp/e2e/good" "$wt/temp/e2e/bad"
echo g > "$wt/temp/e2e/good/log"
echo b > "$wt/temp/e2e/bad/log"
ln -s ../log "$wt/temp/e2e/good/link"
if [ "$(id -u)" = 0 ]; then
  echo "SKIP: cp-failure atomicity cases need an unreadable file, which root can always read (run as non-root to exercise them)" >&2
else
  chmod 000 "$wt/temp/e2e/bad/log"
  before="$(snap)"
  out="$(run "$wt" temp/e2e/good temp/e2e/bad)" && rc=0 || rc=$?
  chmod 600 "$wt/temp/e2e/bad/log"
  assert "a cp failure on a later argument fails the call" "$([ "$rc" != 0 ] && echo 1 || echo 0)"
  assert "a cp failure on a later argument leaves no earlier argument or staging dir in the mayor checkout (atomic)" \
    "$([ "$(snap)" = "$before" ] && [ ! -e "$main/temp/e2e/good" ] && echo 1 || echo 0)"
fi

mkdir -p "$tmp/racebin"
echo mine > "$wt/temp/e2e/racy.tar.gz"
cat > "$tmp/racebin/mv" <<EOF
#!/bin/sh
for last; do :; done
echo theirs > "\$last"
exec /bin/mv "\$@"
EOF
chmod +x "$tmp/racebin/mv"
out="$(cd "$wt" && PATH="$tmp/racebin:$PATH" bash "$SCRIPT" temp/e2e/racy.tar.gz 2>&1)" && rc=0 || rc=$?
assert "a destination that appears between the exists-check and the move is not clobbered and fails the call" \
  "$([ "$rc" != 0 ] && [ "$(cat "$main/temp/e2e/racy.tar.gz")" = theirs ] && echo 1 || echo 0)"

mkdir -p "$wt/temp/e2e/racydir"
echo mine > "$wt/temp/e2e/racydir/log"
cat > "$tmp/racebin/mv" <<EOF2
#!/bin/sh
for last; do :; done
mkdir -p "\$last"
echo theirs > "\$last/log"
exec /bin/mv "\$@"
EOF2
out="$(cd "$wt" && PATH="$tmp/racebin:$PATH" bash "$SCRIPT" temp/e2e/racydir 2>&1)" && rc=0 || rc=$?
assert "a directory destination that appears before the move fails the call (BSD mv -n would nest the source inside it and exit 0, silently losing the archive)" \
  "$([ "$rc" != 0 ] && [ "$(cat "$main/temp/e2e/racydir/log")" = theirs ] && echo 1 || echo 0)"

mkdir -p "$wt/temp/e2e/with space"
echo s > "$wt/temp/e2e/with space/log"
out="$(run "$wt" "temp/e2e/with space/")" && rc=0 || rc=$?
assert "copies a source with a space and trailing slash to its basename" \
  "$([ "$rc" = 0 ] && [ "$out" = "$main/temp/e2e/with space" ] && [ -f "$main/temp/e2e/with space/log" ] && echo 1 || echo 0)"
refused 'already exists' "$wt" "temp/e2e/with space"
assert "a space-in-path destination is still protected from overwrite" "$refusal"
assert "space-in-path overwrite refusal leaves the mayor tree identical, symlinks and modes included" "$untouched"

mkdir -p "$main/temp/e2e/x"
refused 'main checkout' "$main" temp/e2e/x
assert "refuses to run from the main checkout" "$refusal"
assert "main-checkout refusal writes nothing" "$untouched"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
