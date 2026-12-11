#!/usr/bin/env bash
# Regression test: the payload the release-gate tarball builders stage must contain every
# binary and CNI plugin scripts/install.sh requires. When the experiment builder packed only
# kubelet + kube-controller-manager, install.sh aborted with "tarball is missing required
# binary: kubectl" and every GCP experiment burst-gate run was INVALID-HARNESS.
#
# The expected names are read from install.sh's own stage_binaries calls (never from the
# lists the builder consumes), so adding a required binary to install.sh without the builder
# shipping it fails here. curl and cosign are stubbed; nothing touches the network.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$DIR/../.." && pwd)"
INSTALL_SH="$ROOT/scripts/install.sh"
LIB="$ROOT/scripts/lib/release-fetch.sh"
BUILDER="$DIR/build-experiment-tarball.sh"

PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$(( PASS + 1 )); else echo "FAIL: $1"; FAIL=$(( FAIL + 1 )); fi
}

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

sha256_of() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

# What install.sh requires, resolved from its own assignments and stage_binaries calls.
list_of() { sed -n "s/^$1=\"\\([^\"]*\\)\"\$/\\1/p" "$INSTALL_SH"; }
K8S_COMPONENT_BINARIES="$(list_of K8S_COMPONENT_BINARIES)"
K8S_CLIENT_BINARIES="$(list_of K8S_CLIENT_BINARIES)"
CNI_PLUGINS="$(list_of CNI_PLUGINS)"
required=""
while IFS= read -r call; do
  call="${call#*stage_binaries }"
  call="${call//\$K8S_COMPONENT_BINARIES/$K8S_COMPONENT_BINARIES}"
  call="${call//\$K8S_CLIENT_BINARIES/$K8S_CLIENT_BINARIES}"
  call="${call//\$CNI_PLUGINS/$CNI_PLUGINS}"
  required="$required $call"
done < <(grep -E '^ *(BIN_DIR=[^ ]+ )?stage_binaries ' "$INSTALL_SH")
# Built from this repo's source (cargo) or the checkout's own script, not fetched.
required="$(echo "$required" | tr ' ' '\n' | grep -v -e '^u7s-' -e '^$' | sort -u | tr '\n' ' ')"

assert "install.sh's stage_binaries calls resolve to kubectl, kubelet, kube-controller-manager and the CNI plugins (sanity check on the parser)" \
  "$([ "$required" = "bridge host-local kube-controller-manager kubectl kubelet loopback portmap " ] && echo 1 || echo 0)"

mkdir -p "$WORK/fixture" "$WORK/bin"
for f in bridge host-local loopback portmap dhcp; do printf 'fake %s\n' "$f" > "$WORK/fixture/$f"; chmod 0755 "$WORK/fixture/$f"; done
tar -czf "$WORK/cni.tgz" -C "$WORK/fixture" ./bridge ./host-local ./loopback ./portmap ./dhcp
printf 'fake upstream binary\n' > "$WORK/upstream-bin"
printf '#!/bin/sh\nexit 0\n' > "$WORK/bin/cosign"; chmod +x "$WORK/bin/cosign"

RUNNER="$WORK/runner.sh"
cat > "$RUNNER" <<RUN
set -euo pipefail
export PATH="$WORK/bin:\$PATH"
unset GITHUB_ACTIONS
K8S_VERSION=0.0.0
. "$LIB"
CNI_PLUGINS_SHA256_AMD64="$(sha256_of "$WORK/cni.tgz")"
curl() {
  local out="" url=""
  while [ \$# -gt 0 ]; do case "\$1" in -o) out="\$2"; shift ;; https://*) url="\$1" ;; esac; shift; done
  case "\$url" in
    *.sha256) echo "$(sha256_of "$WORK/upstream-bin")" ;;
    *github.com*) cp "$WORK/cni.tgz" "\$out" ;;
    *.sig|*.cert) : > "\$out" ;;
    *) cp "$WORK/upstream-bin" "\$out" ;;
  esac
}
stage_upstream_payload "$WORK/stage" amd64 "$WORK/cache"
RUN
bash "$RUNNER" > "$WORK/run.out" 2>&1 || { cat "$WORK/run.out"; echo "FAIL: stage_upstream_payload errored"; exit 1; }

missing=""
for n in $required; do
  [ -n "$(find "$WORK/stage" -type f -name "$n" -perm -u+x | head -n1)" ] || missing="$missing $n"
done
assert "the staged payload contains every binary/plugin install.sh requires (missing:${missing:- none}); a gap makes install.sh abort and the gate run INVALID-HARNESS" \
  "$([ -z "$missing" ] && echo 1 || echo 0)"
assert "unused CNI plugins (dhcp) stay out of the payload" \
  "$([ -z "$(find "$WORK/stage" -name dhcp | head -n1)" ] && echo 1 || echo 0)"
assert "the experiment builder stages upstream payload through the shared function rather than its own list" \
  "$(grep -q '^stage_upstream_payload "\$STAGE" amd64 "\$CACHE"$' "$BUILDER" && echo 1 || echo 0)"

REPO="$WORK/oldrepo"
mkdir -p "$REPO/scripts/release-gate" "$REPO/scripts/lib" "$WORK/stubbin"
cp "$BUILDER" "$REPO/scripts/release-gate/"
printf '# predates stage_upstream_payload\n' > "$REPO/scripts/lib/release-fetch.sh"
for t in cargo rustup; do printf '#!/bin/sh\necho invoked >> "%s/tool-calls"\n' "$WORK" > "$WORK/stubbin/$t"; chmod +x "$WORK/stubbin/$t"; done
git -C "$REPO" init -q
git -C "$REPO" add -A
git -C "$REPO" -c user.email=t@t -c user.name=t commit -q -m old
old_rc=0
PATH="$WORK/stubbin:$PATH" bash "$REPO/scripts/release-gate/build-experiment-tarball.sh" HEAD "$WORK/old-out" > "$WORK/old.out" 2>&1 || old_rc=$?
assert "a ref without stage_upstream_payload is rejected before any build (rc=$old_rc); otherwise the full cargo build runs and then dies with 'command not found'" \
  "$([ "$old_rc" -ne 0 ] && grep -q 'predates the shared payload list' "$WORK/old.out" && [ ! -e "$WORK/tool-calls" ] && echo 1 || echo 0)"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
