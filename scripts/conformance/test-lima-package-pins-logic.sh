#!/usr/bin/env bash
# Regression test for the version pins in lima/kubelet.yaml.
#
# The provision script re-runs on every boot, including every golden clone. An
# unpinned cri-o doesn't abort, but silently upgrades the runtime on clones so
# they no longer match the golden they were cloned from. kubelet and the CNI
# plugins are downloaded binaries, so they are only as trustworthy as their
# sha256 pins: the CNI pins must equal the ones install tarballs verify
# (scripts/lib/release-fetch.sh), and kubelet's must be real sha256 digests.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/../lib/drain-grep.sh"

DIR="$(cd "$(dirname "$0")" && pwd)"
LIMA_YAML="$DIR/../../lima/kubelet.yaml"
FETCH="$DIR/../lib/release-fetch.sh"

PASS=0
FAIL=0

pass() { echo "PASS: $1"; PASS=$(( PASS + 1 )); }
fail() { echo "FAIL: $1"; FAIL=$(( FAIL + 1 )); }

# Every `apt-get install` line naming <pkg> must name it as <pkg>=<version>.
assert_pinned() {
  local label="$1" pkg="$2" lines
  lines="$(grep -E 'apt-get install' "$LIMA_YAML" | grep -E "(^|[ \"])${pkg}([ \"=]|$)" || true)"
  if [ -z "$lines" ]; then
    fail "$label — no apt-get install line for '${pkg}' found in $LIMA_YAML"
  elif printf '%s\n' "$lines" | drain_grep -vqE "(^|[ \"])${pkg}="; then
    fail "$label — unpinned install: $(printf '%s\n' "$lines" | grep -vE "(^|[ \"])${pkg}=")"
  else
    pass "$label"
  fi
}

assert_pinned "cri-o install is version-pinned (unpinned install silently upgrades the runtime on clones away from the golden's version)" \
  cri-o

# VAR="..." in the yaml's provision script / in release-fetch.sh.
yaml_var() { sed -n "s/^ *$1=\"\\([^\"]*\\)\".*/\\1/p" "$LIMA_YAML" | sed -n 1p; }
fetch_var() { sed -n "s/^$1=\"\\([^\"]*\\)\"\$/\\1/p" "$FETCH" | sed -n 1p; }

for v in CNI_PLUGINS_VERSION CNI_PLUGINS_SHA256_AMD64 CNI_PLUGINS_SHA256_ARM64; do
  if [ -n "$(yaml_var "$v")" ] && [ "$(yaml_var "$v")" = "$(fetch_var "$v")" ]; then
    pass "$v equals release-fetch.sh's (the rig must run the plugins install tarballs ship)"
  else
    fail "$v in lima/kubelet.yaml ('$(yaml_var "$v")') differs from release-fetch.sh ('$(fetch_var "$v")')"
  fi
done

for v in KUBELET_SHA256_AMD64 KUBELET_SHA256_ARM64; do
  if [[ "$(yaml_var "$v")" =~ ^[0-9a-f]{64}$ ]]; then
    pass "$v is a sha256 digest (an unverified kubelet download would run as root)"
  else
    fail "$v in lima/kubelet.yaml is not a 64-hex sha256: '$(yaml_var "$v")'"
  fi
done

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
if [ "$FAIL" -gt 0 ]; then
  exit 1
fi
