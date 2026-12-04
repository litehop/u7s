#!/usr/bin/env bash
# An aborted first boot used to leave a truncated /usr/local/bin/sonobuoy (tar extracted straight
# into the final path), so every later sonobuoy call in that VM exited 255. The install must stage
# elsewhere, verify the binary runs, and only then rename it into place.
#
# Runs the sonobuoy install block of lima/kubelet.yaml's provision script against fake curl and a
# sandboxed /usr/local/bin.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$DIR/../.." && pwd)"
LIMA_YAML="$REPO/lima/kubelet.yaml"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin" "$TMP/inst"
PASS=0
FAIL=0
assert() { if [ "$2" = 1 ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi; }

sed -n '/^      SONOBUOY_VERSION=/,/^      rm -rf "\$SONOBUOY_TMP"$/p' "$LIMA_YAML" \
  | sed -e 's/^      //' -e "s#/usr/local/bin#$TMP/inst#g" > "$TMP/block.sh"
assert "the sonobuoy install block is found in lima/kubelet.yaml" \
  "$([ -s "$TMP/block.sh" ] && grep -q SONOBUOY_TMP "$TMP/block.sh" && echo 1 || echo 0)"

# Fake curl: `-o FILE URL` copies $TMP/payload to FILE; $TMP/curl-rc present simulates a download
# that failed after partial data was written.
cat > "$TMP/bin/curl" <<EOS
#!/bin/sh
while [ "\$1" != "-o" ]; do shift; done
cp "$TMP/payload" "\$2"
[ -f "$TMP/curl-rc" ] && exit 18
exit 0
EOS
printf '#!/bin/sh\necho x86_64\n' > "$TMP/bin/uname"
chmod +x "$TMP/bin/curl" "$TMP/bin/uname"
export PATH="$TMP/bin:$PATH"

run_block() { (cd "$TMP" && bash -e "$TMP/block.sh") >"$TMP/out" 2>&1 && echo 0 || echo 1; }

mkdir -p "$TMP/good"
printf '#!/bin/sh\necho v0.0.0\n' > "$TMP/good/sonobuoy"
chmod +x "$TMP/good/sonobuoy"
tar -czf "$TMP/good.tgz" -C "$TMP/good" sonobuoy

cp "$TMP/good.tgz" "$TMP/payload"
assert "a complete download installs a working sonobuoy" \
  "$([ "$(run_block)" = 0 ] && "$TMP/inst/sonobuoy" version --short >/dev/null && echo 1 || echo 0)"
assert "the staging dir is removed after a good install" \
  "$([ "$(ls -A "$TMP/inst")" = sonobuoy ] && echo 1 || echo 0)"

printf 'GOOD-OLD' > "$TMP/inst/sonobuoy"
head -c 60 "$TMP/good.tgz" > "$TMP/payload"
touch "$TMP/curl-rc"
assert "a truncated download fails the install" "$([ "$(run_block)" = 1 ] && echo 1 || echo 0)"
assert "a truncated download leaves the existing binary untouched (a half-written sonobuoy makes every later run exit 255)" \
  "$([ "$(cat "$TMP/inst/sonobuoy")" = GOOD-OLD ] && echo 1 || echo 0)"
rm -f "$TMP/curl-rc"

rm -f "$TMP/inst/sonobuoy"
assert "a corrupt tarball fails the install" "$([ "$(run_block)" = 1 ] && echo 1 || echo 0)"
assert "a corrupt tarball never creates the final binary path" "$([ ! -e "$TMP/inst/sonobuoy" ] && echo 1 || echo 0)"

printf '#!/bin/sh\nexit 255\n' > "$TMP/good/sonobuoy"
tar -czf "$TMP/payload" -C "$TMP/good" sonobuoy
assert "a binary that does not run is rejected before it is moved into place" \
  "$([ "$(run_block)" = 1 ] && [ ! -e "$TMP/inst/sonobuoy" ] && echo 1 || echo 0)"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
