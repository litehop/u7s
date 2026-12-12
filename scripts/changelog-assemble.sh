#!/usr/bin/env bash
# Finalizes a release's changelog: moves the body of `## [Unreleased]` plus every
# fragment in changelog.d/ into a new `## [<version>] - <date>` section, leaves an
# empty `## [Unreleased]`, and deletes the consumed fragments.
#
# Fragment format (changelog.d/<bead-or-slug>.md): the first line is the section
# name (Breaking, Added, Changed, Fixed, Security or Benchmark); the rest is the entry,
# starting with a `- ` bullet. Entries of one section are merged under a single
# heading, so duplicate headings in [Unreleased] are folded too.
#
# Usage: scripts/changelog-assemble.sh <version> [changelog-file] [fragment-dir]
#   <version> may carry a leading "v".
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
version="${1:-}"
if [ -z "$version" ]; then
  echo "usage: $0 <version> [changelog-file] [fragment-dir]" >&2
  exit 2
fi
version="${version#v}"
file="${2:-$root/CHANGELOG.md}"
fragdir="${3:-$root/changelog.d}"
sections="Breaking Added Changed Fixed Security Benchmark"

die() { echo "error: $*" >&2; exit 1; }

[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || die "'$version' is not a version like 1.2.3"
[ -f "$file" ] || die "$file not found"
[ -d "$fragdir" ] || die "$fragdir not found"
grep -q '^## \[Unreleased\]' "$file" || die "$file has no '## [Unreleased]' heading"
if grep -q "^## \[$version\]" "$file"; then die "$file already has a '## [$version]' section"; fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
for s in $sections; do mkdir "$tmp/$s"; done

# Split the existing Unreleased body by `### <Section>`; blank lines between
# bullets are dropped (they are kept inside code fences).
awk -v out="$tmp" -v valid=" $sections " '
  /^## \[Unreleased\]/ { in_unreleased = 1; next }
  in_unreleased && /^## / { exit }
  !in_unreleased { next }
  /^[ \t]*(```|~~~)/ { fence = !fence }
  !fence && /^### / {
    name = substr($0, 5); sub(/[ \t]+$/, "", name)
    if (index(valid, " " name " ") == 0) { print "error: unknown section heading in [Unreleased]: ### " name > "/dev/stderr"; exit 4 }
    dest = out "/" name "/0-unreleased"; next
  }
  !fence && /^[ \t]*$/ { next }
  dest == "" { print "error: content in [Unreleased] before any ### heading: " $0 > "/dev/stderr"; exit 4 }
  { print >> dest }
' "$file" || exit 1

nfrag=0
for f in "$fragdir"/*.md; do
  [ -e "$f" ] || continue
  base="$(basename "$f")"
  [ "$base" = README.md ] && continue
  section="$(head -n 1 "$f" | tr -d '\r')"
  case " $sections " in
    *" $section "*) ;;
    *) die "$f: first line must be one of: $sections (got '$section')" ;;
  esac
  body="$(tail -n +2 "$f" | awk 'NF { p = 1 } p { print }' | sed -e :a -e '/^[[:space:]]*$/{$d;N;ba' -e '}')"
  case "$body" in
    "- "*) ;;
    *) die "$f: entry after the section line must start with '- '" ;;
  esac
  printf '%s\n' "$body" > "$tmp/$section/1-$base"
  nfrag=$((nfrag + 1))
done

date="$(date -u +%F)"
rel="$tmp/release.md"
: > "$rel"
for s in $sections; do
  [ -n "$(ls -A "$tmp/$s")" ] || continue
  printf '### %s\n\n' "$s" >> "$rel"
  cat "$tmp/$s"/* >> "$rel"
  printf '\n' >> "$rel"
done
[ -s "$rel" ] || die "nothing to release: [Unreleased] is empty and $fragdir has no fragments"

new="$tmp/CHANGELOG.new"
awk '/^## \[Unreleased\]/ { exit } { print }' "$file" > "$new"
{
  printf '## [Unreleased]\n\n## [%s] - %s\n\n' "$version" "$date"
  cat "$rel"
  awk 'found && /^## / { rest = 1 } /^## \[Unreleased\]/ { found = 1; next } rest { print }' "$file"
} >> "$new"

cp "$new" "$file"
for f in "$fragdir"/*.md; do
  [ -e "$f" ] || continue
  [ "$(basename "$f")" = README.md ] && continue
  rm -f "$f"
done
echo "assembled $version: $nfrag fragment(s) plus [Unreleased] body into $file"
