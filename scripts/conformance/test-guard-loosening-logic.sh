#!/usr/bin/env bash
# Only changes that loosen a locked conformance target need the operator. Each case edits one
# pinned input in a throwaway repo and checks the verdict: loosening must fail (else a port PR
# could shrink the spec set unseen), tightening and neutral edits must pass (else the operator
# is pulled into every harmless change).
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
CHECK="$REPO/scripts/conformance/guard-loosening-check.sh"
PASS=0
FAIL=0
ok() { echo "PASS: $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL: $1"; FAIL=$((FAIL + 1)); }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
W="$TMP/w"
mkdir -p "$W/scripts/conformance" "$W/.githooks"
for f in scripts/conformance/kcm-baseline-specs.txt scripts/conformance/kcm-baseline-failures.txt \
  scripts/conformance/kcm-pod-bytes.txt scripts/conformance/sonobuoy-plugin-e2e.yaml \
  scripts/conformance/disruptive-specs.txt \
  scripts/conformance/06-run-sonobuoy.sh scripts/conformance/kcm-mode.sh \
  .githooks/sensitive-conformance-focus.yaml scripts/conformance/guard.sha256 \
  scripts/conformance/guard-check.sh scripts/conformance/guard-loosening-check.sh \
  scripts/conformance/test-guard-loosening-logic.sh .github/workflows/guard-loosening.yaml; do
  mkdir -p "$(dirname "$W/$f")"
  cp "$REPO/$f" "$W/$f"
done
printf 'known flake A\n' > "$W/scripts/conformance/kcm-baseline-failures.txt"
git -C "$W" init -q
git -C "$W" -c user.name=t -c user.email=t@t add -A
git -C "$W" -c user.name=t -c user.email=t@t commit -q -m base

reset() { git -C "$W" checkout -q -- . ; }
# expect <fail|pass> <description>
verdict() {
  local want="$1" desc="$2" rc=0
  "$CHECK" --root "$W" --base HEAD >"$TMP/out" 2>&1 || rc=$?
  if [ "$want" = fail ] && [ "$rc" -eq 1 ]; then ok "$desc"
  elif [ "$want" = pass ] && [ "$rc" -eq 0 ]; then ok "$desc"
  else bad "$desc (want $want, rc=$rc): $(tail -3 "$TMP/out")"; fi
  reset
}

SPECS="$W/scripts/conformance/kcm-baseline-specs.txt"
FAILS="$W/scripts/conformance/kcm-baseline-failures.txt"
BYTES="$W/scripts/conformance/kcm-pod-bytes.txt"
FOCUS="$W/.githooks/sensitive-conformance-focus.yaml"
PLUGIN="$W/scripts/conformance/sonobuoy-plugin-e2e.yaml"

verdict pass "unchanged tree passes"

sed -i.bak '1d' "$SPECS"; rm -f "$SPECS.bak"
verdict fail "removing a baseline spec fails: fewer specs means a smaller locked target"
printf 'passed\t[It] new spec [Conformance]\n' >> "$SPECS"
verdict pass "adding a baseline spec passes: a larger locked set tightens"

DISR="$W/scripts/conformance/disruptive-specs.txt"
sed -i.bak '3d' "$DISR"; rm -f "$DISR.bak"
verdict fail "removing a disruptive spec row fails: focused runs would skip that spec's disruptive pass"
printf '[sig-x] new spec [Disruptive]\t\n' >> "$DISR"
verdict pass "adding a disruptive spec row passes: a larger disruptive set tightens"

printf 'new flake B\n' >> "$FAILS"
verdict fail "adding an expected failure fails: it lets a regression count as baseline"
: > "$FAILS"
verdict pass "removing an expected failure passes: tightening"

sed -i.bak 's/^960$/1024/' "$BYTES"; rm -f "$BYTES.bak"
verdict fail "raising the pod-bytes budget fails: it lets memory regress"
sed -i.bak 's/^960$/896/' "$BYTES"; rm -f "$BYTES.bak"
verdict pass "lowering the pod-bytes budget passes: tightening"
sed -i.bak 's/^# B_chosen.*/# reworded comment only/' "$BYTES"; rm -f "$BYTES.bak"
verdict pass "editing only a pod-bytes comment passes: neutral"

sed -i.bak '/^- file: /,$d' "$FOCUS"; rm -f "$FOCUS.bak"
verdict fail "removing a guarded file from the focus registry fails: the file loses its e2e gate"
sed -i.bak 's/^  focus: "ReplicationController/  focus: "Other/' "$FOCUS"; rm -f "$FOCUS.bak"
verdict fail "changing an existing focus regex fails: tightness cannot be judged mechanically"
printf -- '- file: crates/x/y.rs\n  function: f\n  focus: "Some spec"\n  specs: 1\n' >> "$FOCUS"
verdict pass "adding a focus registry entry passes: a new gate tightens"

sed -i.bak 's/\\\[Disruptive\\\]|NoExecuteTaintManager/NoExecuteTaintManager|Other/' "$PLUGIN"; rm -f "$PLUGIN.bak"
verdict fail "changing E2E_SKIP fails: a wider skip set drops specs from the run"
sed -i.bak 's/value: \\\[Conformance\\\]/value: \\[Conformance\\]|\\[Foo\\]/' "$PLUGIN"; rm -f "$PLUGIN.bak"
verdict fail "changing E2E_FOCUS fails: a narrowed focus drops specs from the run"
awk '/^  - name: E2E_PARALLEL$/ { print "  - name: E2E_NEW_SELECTOR"; print "    value: x" } { print }' "$PLUGIN" > "$PLUGIN.new"
mv "$PLUGIN.new" "$PLUGIN"
verdict fail "adding a plugin env var fails: an unlisted selector variable could narrow the run"
sed -i.bak 's#^  - /run_e2e.sh#  - /run_other.sh#' "$PLUGIN"; rm -f "$PLUGIN.bak"
verdict fail "changing the plugin command fails: a different entrypoint can skip specs"
sed -i.bak 's#^  image: registry.k8s.io/conformance:.*#  image: example.com/fake:v1#' "$PLUGIN"; rm -f "$PLUGIN.bak"
verdict fail "changing the plugin image fails: a different image can run different specs"

PIN="$W/scripts/conformance/guard.sha256"
sed -i.bak '1d' "$PIN"; rm -f "$PIN.bak"
verdict fail "removing a pin line fails: an unpinned file can change unseen"

GC="$W/scripts/conformance/guard-check.sh"
sed -i.bak '/^  scripts\/conformance\/kcm-mode.sh$/d' "$GC"; rm -f "$GC.bak"
verdict fail "removing a PINNED list entry fails: the file stops being guarded"

echo '# weakened' >> "$W/scripts/conformance/guard-loosening-check.sh"
verdict fail "weakening the check in the same PR fails: a PR must not rewrite its own judge"
echo '# weakened' >> "$W/scripts/conformance/test-guard-loosening-logic.sh"
verdict fail "editing the check's test fails: a PR must not rewrite its own judge"
echo '# weakened' >> "$W/.github/workflows/guard-loosening.yaml"
verdict fail "editing the workflow fails: a PR must not rewrite its own judge"

echo '# change' >> "$W/scripts/conformance/06-run-sonobuoy.sh"
verdict pass "pass/fail script edits are not judged mechanically"
"$CHECK" --root "$W" --base HEAD >"$TMP/out" 2>&1 || true
echo '# change' >> "$W/scripts/conformance/06-run-sonobuoy.sh"
"$CHECK" --root "$W" --base HEAD >"$TMP/out" 2>&1 || true
grep -q 'NOTICE.*06-run-sonobuoy.sh' "$TMP/out" && ok "reviewer notice printed for 06-run-sonobuoy.sh" \
  || bad "no reviewer notice for 06-run-sonobuoy.sh; a loosening there would pass unremarked"
reset

WF="$REPO/.github/workflows/guard-loosening.yaml"
missing=""
for f in $(sed -n '/^PINNED=(/,/^)/p' "$REPO/scripts/conformance/guard-check.sh" | grep -v 'PINNED=\|^)'); do
  grep -qF "'$f'" "$WF" || missing="$missing $f"
done
[ -z "$missing" ] && ok "workflow paths cover every pinned file" \
  || bad "workflow paths omit pinned file(s):$missing; a PR editing only those never runs the loosening check"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
