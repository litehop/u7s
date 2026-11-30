#!/usr/bin/env bash
# Running the script suite must not kill a parallel worker's live stack.
#
# Every worker runs scripts/run-script-tests.sh from its own worktree, usually
# with a --stack-only stack up on a slot port. A test that drives run-all.sh /
# reset.sh / u7s-start.sh without a temp --workdir defaults to $PWD/temp/u7s,
# the live stack's own workdir, and kills it.
#
# This test starts decoys that mimic each host process kind (argv only), under
# both this checkout's default workdir and a sibling worktree's, then runs every
# other test that can reach those kill paths and asserts every decoy survives.
# limactl is stubbed so a regression cannot reach a real VM either.
#
# Re-running ~65 tests serially takes minutes, so this runs only with U7S_SCRIPT_GUARD=1
# (the advisory nightly job). Per PR, test-script-tests-kill-scope-static-logic.sh checks the
# same rules statically, including the real-limactl gap this test cannot see.
#
# Two concurrent runs from one checkout are safe: a decoy is only killed by a regression, and
# each run signals only its own PIDs. Decoy argv embeds this checkout's path, so runs from
# different worktrees never share a decoy.
set -uo pipefail

if [ "${U7S_SCRIPT_GUARD:-}" != 1 ]; then
  echo "SKIP: decoy guard is advisory; set U7S_SCRIPT_GUARD=1 to run it (nightly CI does)"
  exit 0
fi

DIR="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$DIR/.." && pwd)"

PASS=0
FAIL=0
assert_true() {
  local label="$1"
  shift
  if "$@"; then echo "PASS: $label"; PASS=$(( PASS + 1 )); else echo "FAIL: $label"; FAIL=$(( FAIL + 1 )); fi
}

T=$(mktemp -d)
NAMES=()
PIDS=()
cleanup() {
  local p
  for p in ${PIDS[@]+"${PIDS[@]}"}; do kill "$p" 2>/dev/null || true; done
  rm -rf "$T"
}
trap cleanup EXIT

mkdir -p "$T/bin"
printf '#!/bin/sh\nexit 0\n' > "$T/bin/limactl"
chmod +x "$T/bin/limactl"

spawn() {
  ( exec -a "$2" sleep 600 ) &
  NAMES+=("$1")
  PIDS+=("$!")
  disown "$!"
}

SIBLING="$REPO/temp/sibling-decoy/temp/u7s"
for wd in "$REPO/temp/u7s" "$SIBLING"; do
  tag="${wd#"$REPO"/}"
  spawn "apiserver $tag" "$REPO/target/release/u7s-apiserver --listen 127.0.0.1:6446 --kubeconfig $wd/kubeconfig --workdir $wd"
  spawn "scheduler $tag" "$REPO/target/release/u7s-scheduler --kubeconfig $wd/kubeconfig-scheduler"
  spawn "konnectivity-server $tag" "konnectivity-server --server-cert=$wd/konnectivity-server.crt --server-port 8136"
  spawn "u7s-kcm $tag" "u7s-kcm --kubeconfig $wd/kubeconfig"
  spawn "kcm-supervisor $tag" "bash /tmp/kcm-supervisor.sh $wd"
done
sleep 0.5

TESTS=()
while IFS= read -r t; do
  TESTS+=("$t")
done < <(
  cd "$DIR" && grep -rlE 'run-all\.sh|reset\.sh|u7s-start\.sh|0[0-9][a-z]?-start-[a-z]+\.sh|worktree-hygiene\.sh' --include='test-*.sh' . \
    | sed 's|^\./||' | grep -vxF "$(basename "$0")" | sort
)
assert_true "found the tests that reach kill paths (a broken discovery would guard nothing)" [ "${#TESTS[@]}" -gt 20 ]

for t in "${TESTS[@]}"; do
  (cd "$REPO" && PATH="$T/bin:$PATH" bash "$DIR/$t") >/dev/null 2>&1 </dev/null
  for i in "${!PIDS[@]}"; do
    [ "${NAMES[$i]}" = dead ] && continue
    if ! kill -0 "${PIDS[$i]}" 2>/dev/null; then
      echo "FAIL: $t killed the live-stack decoy '${NAMES[$i]}'"
      FAIL=$(( FAIL + 1 ))
      NAMES[i]=dead
    fi
  done
done

for i in "${!PIDS[@]}"; do
  [ "${NAMES[$i]}" = dead ] || PASS=$(( PASS + 1 ))
done
echo "survivors: $PASS passed (incl. discovery check), $FAIL failed"
[ "$FAIL" -eq 0 ]
