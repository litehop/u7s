#!/usr/bin/env bash
# Unit test for scripts/gh-app-review.sh's composition and secret-hygiene.
#
# Exercises the REAL gh-app-review.sh as a subprocess (copied into a scratch
# dir alongside a stub gh-app-token.sh, since the wrapper locates its sibling
# by its own dirname rather than PATH) with `curl` shadowed earlier on PATH
# by a stub that records exactly what it was given and returns canned JSON --
# the same PATH-shadow technique test-gh-app-token-logic.sh uses for curl.
#
# Assertions, each named for what breaks if it regresses:
#   1. Happy path exits 0 and the (stubbed) GitHub API response reaches
#      stdout unchanged.
#   2. The token never appears in curl's argv. This is the one this whole
#      wrapper exists for: if a future edit reverts to
#      `curl -H "Authorization: token $TOKEN"` on the command line, the
#      token becomes visible to `ps` for as long as curl runs.
#   3. ...yet the header IS delivered, via the stdin-fed curl config --
#      proves (2) isn't passing because the request silently lost auth.
#   4. Content-Type is explicit application/json, not curl's
#      data-binary default of form-urlencoded, which GitHub's REST API does
#      not accept for a review payload.
#   5. The review payload piped to the wrapper's stdin reaches curl's request
#      body byte-for-byte.
#   6. A missing PR-number argument exits non-zero with stderr and empty
#      stdout, and curl is never invoked.
#   7. A failing token mint (gh-app-token.sh non-zero) aborts the wrapper
#      before curl ever runs, with empty stdout. A mutation self-check
#      proves this isn't just documenting today's behavior: with `set -e`
#      removed, the same failing stub still lets curl fire with an empty
#      Authorization token -- the plan's Step 5 mint-failure fallback exists
#      precisely because a caller cannot assume this any other way.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$REPO/scripts/gh-app-review.sh"

PASS=0
FAIL=0

assert() {
  local label="$1" ok="$2"
  if [ "$ok" = "1" ]; then
    echo "PASS: $label"
    PASS=$(( PASS + 1 ))
  else
    echo "FAIL: $label"
    FAIL=$(( FAIL + 1 ))
  fi
}

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# --- scratch dir holding a copy of the REAL wrapper + a stub sibling -------
# gh-app-review.sh resolves gh-app-token.sh by its own dirname, not PATH, so
# the stub has to sit next to a copy of the script under test.
SCRATCH="$WORK/scratch"
mkdir -p "$SCRATCH"
cp "$SCRIPT" "$SCRATCH/gh-app-review.sh"
chmod +x "$SCRATCH/gh-app-review.sh"

export STUB_TOKEN="stub-app-review-token-not-a-real-credential"
cat > "$SCRATCH/gh-app-token.sh" <<'STUBEOF'
#!/usr/bin/env bash
if [ -n "${STUB_TOKEN_FAIL:-}" ]; then
  echo "stub gh-app-token: forced failure for test" >&2
  exit 1
fi
printf '%s\n' "$STUB_TOKEN"
STUBEOF
chmod +x "$SCRATCH/gh-app-token.sh"

# --- curl stub on PATH -------------------------------------------------------
# Records argv (to prove the token isn't there) and the piped stdin config
# (to prove the header and body ARE there via the intended channel), then
# returns canned JSON so the wrapper's stdout pass-through can be checked.
STUBDIR="$WORK/stubbin"
mkdir -p "$STUBDIR"
export CANNED_RESPONSE='{"id":555,"user":{"login":"litehop-reviewer"},"state":"CHANGES_REQUESTED"}'
export CURL_ARGV_CAPTURE="$WORK/curl-argv"
export CURL_STDIN_CAPTURE="$WORK/curl-stdin"
export CURL_BODY_CAPTURE="$WORK/curl-body"
export CURL_CALLED_MARKER="$WORK/curl-called"
export CURL_COUNT_FILE="$WORK/curl-count"
cat > "$STUBDIR/curl" <<'STUBEOF'
#!/usr/bin/env bash
touch "$CURL_CALLED_MARKER"
printf '%s\n' "$@" > "$CURL_ARGV_CAPTURE"
CFG=$(cat)
printf '%s' "$CFG" > "$CURL_STDIN_CAPTURE"
BODYPATH=$(printf '%s\n' "$CFG" | sed -n 's/^data-binary = "@\(.*\)"$/\1/p')
if [ -n "$BODYPATH" ] && [ -r "$BODYPATH" ]; then
  cp "$BODYPATH" "$CURL_BODY_CAPTURE"
fi
OUT=""
while [ $# -gt 0 ]; do
  [ "$1" = "-o" ] && OUT="$2"
  shift
done
# STUB_CODES is a space-separated status sequence, one per curl call.
N=$(( $(cat "$CURL_COUNT_FILE" 2>/dev/null || echo 0) + 1 ))
printf '%s' "$N" > "$CURL_COUNT_FILE"
CODE=$(printf '%s\n' "${STUB_CODES:-200}" | awk -v n="$N" '{print $n}')
CODE=${CODE:-200}
if [ "$CODE" = "200" ]; then
  printf '%s\n' "$CANNED_RESPONSE" > "$OUT"
else
  printf '%s\n' "$STUB_ERR_BODY" > "$OUT"
fi
printf '%s' "$CODE"
STUBEOF
chmod +x "$STUBDIR/curl"

PAYLOAD='{"body":"## critical-reviewer findings\n\n**Verdict**: needs-changes","event":"REQUEST_CHANGES"}'

# Runs the scratch copy of the wrapper with $1 as the PR number and $2 (or
# PAYLOAD) piped to stdin, curl stubbed via PATH. Sets RUN_OUT/RUN_ERR/RUN_RC.
run_wrapper() {
  local pr="$1" payload="${2:-$PAYLOAD}"
  RUN_OUT=$(printf '%s' "$payload" | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" "$pr" 2>"$WORK/stderr") \
    && RUN_RC=0 || RUN_RC=$?
  RUN_ERR=$(cat "$WORK/stderr" 2>/dev/null || echo "")
}

# ---------------------------------------------------------------------------
# Happy path, reused by assertions 1-5.
# ---------------------------------------------------------------------------
rm -f "$CURL_ARGV_CAPTURE" "$CURL_STDIN_CAPTURE" "$CURL_BODY_CAPTURE" "$CURL_CALLED_MARKER"
run_wrapper "482"
assert "happy path exits 0" \
  "$([ "$RUN_RC" -eq 0 ] && echo 1 || echo 0)"

# --- 1. stdout pass-through --------------------------------------------------
assert "the (stubbed) GitHub API response reaches the wrapper's stdout unchanged" \
  "$([ "$RUN_OUT" = "$CANNED_RESPONSE" ] && echo 1 || echo 0)"

# --- 2. token never in argv ---------------------------------------------------
assert "the token never appears in curl's argv -- the whole reason this wrapper exists is so \`ps\` cannot observe it while curl runs" \
  "$(! grep -qF "$STUB_TOKEN" "$CURL_ARGV_CAPTURE" && echo 1 || echo 0)"

# --- 3. token IS delivered via stdin config -----------------------------------
assert "...but the Authorization header IS delivered, via curl's stdin-fed config -- proves (2) passing isn't because auth silently went missing" \
  "$(grep -qF "Authorization: token $STUB_TOKEN" "$CURL_STDIN_CAPTURE" && echo 1 || echo 0)"

# --- 4. Content-Type is explicit application/json -----------------------------
assert "Content-Type is explicitly application/json, not curl's data-binary default of form-urlencoded, which GitHub's reviews endpoint rejects" \
  "$(grep -qF 'Content-Type: application/json' "$CURL_STDIN_CAPTURE" && echo 1 || echo 0)"

# --- 5. body round-trips byte for byte -----------------------------------------
assert "the review payload piped to the wrapper's stdin reaches curl's request body byte-for-byte" \
  "$([ "$(cat "$CURL_BODY_CAPTURE" 2>/dev/null)" = "$PAYLOAD" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 5b. Optional owner/repo second argument; default stays litehop/u7s.
# ---------------------------------------------------------------------------
curl_url() { tail -n 1 "$CURL_ARGV_CAPTURE"; }

assert "with no repo argument the review POSTs to litehop/u7s -- existing callers must not change target" \
  "$([ "$(curl_url)" = "https://api.github.com/repos/litehop/u7s/pulls/482/reviews" ] && echo 1 || echo 0)"

rm -f "$CURL_ARGV_CAPTURE" "$CURL_CALLED_MARKER"
RUN_OUT=$(printf '%s' "$PAYLOAD" | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 77 litehop/politeia 2>"$WORK/stderr") \
  && RUN_RC=0 || RUN_RC=$?
assert "an explicit litehop/politeia POSTs to politeia -- otherwise reviews on other repos land on the same-numbered u7s PR" \
  "$([ "$RUN_RC" -eq 0 ] && [ "$(curl_url)" = "https://api.github.com/repos/litehop/politeia/pulls/77/reviews" ] && echo 1 || echo 0)"

for BAD in "politeia" "litehop/politeia/extra" "litehop/po litia" 'litehop/x"y' "/politeia" "litehop/.." "../politeia" "./."; do
  rm -f "$CURL_CALLED_MARKER"
  RUN_OUT=$(printf '%s' "$PAYLOAD" | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 77 "$BAD" 2>"$WORK/stderr") \
    && RUN_RC=0 || RUN_RC=$?
  assert "invalid repo '$BAD' is rejected before any network call -- it is interpolated into an authenticated POST URL" \
    "$([ "$RUN_RC" -ne 0 ] && [ -z "$RUN_OUT" ] && [ ! -e "$CURL_CALLED_MARKER" ] && echo 1 || echo 0)"
done

# ---------------------------------------------------------------------------
# 6. Missing PR-number argument.
# ---------------------------------------------------------------------------
rm -f "$CURL_CALLED_MARKER"
RUN_OUT=$(printf '%s' "$PAYLOAD" | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 2>"$WORK/stderr") \
  && RUN_RC=0 || RUN_RC=$?
RUN_ERR=$(cat "$WORK/stderr" 2>/dev/null || echo "")
assert "a missing PR-number argument exits non-zero with stderr output" \
  "$([ "$RUN_RC" -ne 0 ] && [ -n "$RUN_ERR" ] && echo 1 || echo 0)"
assert "...with empty stdout, and curl is never invoked -- a malformed PR number must not turn into a request against a garbage URL" \
  "$([ -z "$RUN_OUT" ] && [ ! -e "$CURL_CALLED_MARKER" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 6b. Built-payload mode: the wrapper turns markdown + flags into the JSON
#     itself, so a caller with no Write tool needs no `> payload.json`.
# ---------------------------------------------------------------------------
MD=$'## critical-reviewer findings\n\n**Verdict**: needs-changes\n\n- `a.rs:3` has "quotes" and a $dollar'
rm -f "$CURL_BODY_CAPTURE" "$CURL_CALLED_MARKER"
RUN_OUT=$(printf '%s' "$MD" | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 9 litehop/politeia \
  --event REQUEST_CHANGES --comment src/a.rs 3 RIGHT 'inline `note`' 2>"$WORK/stderr") && RUN_RC=0 || RUN_RC=$?
assert "stdin markdown + --event builds a payload whose body round-trips verbatim (backticks, quotes, newlines) and carries the event" \
  "$([ "$RUN_RC" -eq 0 ] && [ "$(jq -r .body "$CURL_BODY_CAPTURE")" = "$MD" ] && [ "$(jq -r .event "$CURL_BODY_CAPTURE")" = "REQUEST_CHANGES" ] && echo 1 || echo 0)"
assert "...and --comment becomes an inline comment object with path/line/side/body, so findings anchor to diff lines" \
  "$([ "$(jq -c '.comments' "$CURL_BODY_CAPTURE")" = '[{"path":"src/a.rs","line":3,"side":"RIGHT","body":"inline `note`"}]' ] && echo 1 || echo 0)"
assert "...and the optional repo positional still selects the target repo when flags follow it" \
  "$([ "$(curl_url)" = "https://api.github.com/repos/litehop/politeia/pulls/9/reviews" ] && echo 1 || echo 0)"

printf '%s' "$MD" > "$WORK/body.md"
RUN_OUT=$(PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 9 --event APPROVE --body-file "$WORK/body.md" </dev/null 2>"$WORK/stderr") && RUN_RC=0 || RUN_RC=$?
assert "--body-file reads the markdown from a file, defaults the repo to litehop/u7s, and an absent --comment yields an empty comments array" \
  "$([ "$RUN_RC" -eq 0 ] && [ "$(jq -r .body "$CURL_BODY_CAPTURE")" = "$MD" ] && [ "$(jq -c .comments "$CURL_BODY_CAPTURE")" = "[]" ] && [ "$(curl_url)" = "https://api.github.com/repos/litehop/u7s/pulls/9/reviews" ] && echo 1 || echo 0)"

for BADARGS in "--event BOGUS" "--event APPROVE --comment p x RIGHT t" "--event APPROVE --comment p 3 MIDDLE t" "--event APPROVE --nope"; do
  rm -f "$CURL_CALLED_MARKER"
  # shellcheck disable=SC2086
  RUN_OUT=$(printf 'body' | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 9 $BADARGS 2>"$WORK/stderr") && RUN_RC=0 || RUN_RC=$?
  assert "invalid builder args '$BADARGS' exit non-zero with no POST -- a malformed review must never reach GitHub" \
    "$([ "$RUN_RC" -ne 0 ] && [ ! -e "$CURL_CALLED_MARKER" ] && echo 1 || echo 0)"
done
rm -f "$CURL_CALLED_MARKER"
RUN_OUT=$(printf '' | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 9 --event APPROVE 2>"$WORK/stderr") && RUN_RC=0 || RUN_RC=$?
assert "an empty body is refused -- the merge loop keys off the findings header in the body" \
  "$([ "$RUN_RC" -ne 0 ] && [ ! -e "$CURL_CALLED_MARKER" ] && echo 1 || echo 0)"

BODY_IN=$'## critical-reviewer findings\n\n**Verdict**: needs-changes\n\n- first finding\n- second finding\n  continued line\n- unanchored finding\n\n**Meta**: x'
rm -f "$CURL_BODY_CAPTURE"
printf '%s\n' "$BODY_IN" | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 9 --event REQUEST_CHANGES \
  --comment a.rs 1 RIGHT 'first finding' --comment b.rs 2 RIGHT $'second finding\n  continued line' >/dev/null 2>&1 && RUN_RC=0 || RUN_RC=$?
GOT=$(jq -r .body "$CURL_BODY_CAPTURE")
WANT=$'## critical-reviewer findings\n\n**Verdict**: needs-changes\n\n- unanchored finding\n\n**Meta**: x'
assert "bullets promoted to inline comments are removed from the body -- otherwise every anchored finding shows up twice in the posted review" \
  "$([ "$RUN_RC" -eq 0 ] && [ "$GOT" = "$WANT" ] && echo 1 || echo 0)"

printf '%s\n' $'## critical-reviewer findings\n\n- only finding' | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 9 --event APPROVE \
  --comment a.rs 1 RIGHT 'not in body' >/dev/null 2>&1 || true
assert "a --comment whose text is not a body bullet leaves the body untouched -- unrelated bullets must never be dropped" \
  "$([ "$(jq -r .body "$CURL_BODY_CAPTURE")" = $'## critical-reviewer findings\n\n- only finding' ] && echo 1 || echo 0)"

for TERM_LINE in "FINDINGS_EOF" "  FINDINGS_EOF"; do
  printf '%s\n%s\n' $'## critical-reviewer findings\n\n**Verdict**: LGTM' "$TERM_LINE" | PATH="$STUBDIR:$PATH" "$SCRATCH/gh-app-review.sh" 9 --event APPROVE >/dev/null 2>&1 || true
  assert "a trailing '$TERM_LINE' line is stripped -- the heredoc terminator must not leak into the posted review body" \
    "$([ "$(jq -r .body "$CURL_BODY_CAPTURE")" = $'## critical-reviewer findings\n\n**Verdict**: LGTM' ] && echo 1 || echo 0)"
done

# ---------------------------------------------------------------------------
# 7. Token-mint failure must abort before curl runs.
# ---------------------------------------------------------------------------
rm -f "$CURL_CALLED_MARKER"
RUN_OUT=$(printf '%s' "$PAYLOAD" | PATH="$STUBDIR:$PATH" STUB_TOKEN_FAIL=1 "$SCRATCH/gh-app-review.sh" "482" 2>"$WORK/stderr") \
  && RUN_RC=0 || RUN_RC=$?
RUN_ERR=$(cat "$WORK/stderr" 2>/dev/null || echo "")
assert "a failing token mint aborts the wrapper (non-zero exit, empty stdout) before curl ever runs" \
  "$([ "$RUN_RC" -ne 0 ] && [ -z "$RUN_OUT" ] && [ ! -e "$CURL_CALLED_MARKER" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 8. A non-2xx response must surface GitHub's message and errors on stderr.
# ---------------------------------------------------------------------------
ERR_422='{"message":"Unprocessable Entity","errors":["Line could not be resolved"]}'
rm -f "$CURL_COUNT_FILE"
RUN_OUT=$(printf 'finding\n' | PATH="$STUBDIR:$PATH" STUB_CODES="422" STUB_ERR_BODY='{"message":"Unprocessable Entity","errors":["Body is too long"]}' \
  "$SCRATCH/gh-app-review.sh" 9 --event COMMENT 2>"$WORK/stderr") && RUN_RC=0 || RUN_RC=$?
RUN_ERR=$(cat "$WORK/stderr")
assert "a 422 exits non-zero and prints GitHub's message and errors -- 'curl: (56)' alone made the failure undiagnosable" \
  "$([ "$RUN_RC" -ne 0 ] && grep -q 'HTTP 422' <<<"$RUN_ERR" && grep -q 'Unprocessable Entity' <<<"$RUN_ERR" && grep -q 'Body is too long' <<<"$RUN_ERR" && echo 1 || echo 0)"
assert "an unrelated 422 is not retried (one curl call)" \
  "$([ "$(cat "$CURL_COUNT_FILE")" = "1" ] && echo 1 || echo 0)"
assert "the error path never echoes the token" \
  "$(! grep -qF "$STUB_TOKEN" <<<"$RUN_ERR" && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# 9. An inline comment outside the diff must not lose the review.
# ---------------------------------------------------------------------------
rm -f "$CURL_COUNT_FILE" "$CURL_BODY_CAPTURE"
RUN_OUT=$(printf 'summary\n' | PATH="$STUBDIR:$PATH" STUB_CODES="422 200" STUB_ERR_BODY="$ERR_422" \
  "$SCRATCH/gh-app-review.sh" 9 --event REQUEST_CHANGES --comment src/a.rs 184 RIGHT 'off-diff finding' 2>"$WORK/stderr") && RUN_RC=0 || RUN_RC=$?
assert "an off-diff inline comment (422 'could not be resolved') is retried once and the review posts (exit 0) -- otherwise the reviewer cannot post at all" \
  "$([ "$RUN_RC" -eq 0 ] && [ "$(cat "$CURL_COUNT_FILE")" = "2" ] && [ "$RUN_OUT" = "$CANNED_RESPONSE" ] && echo 1 || echo 0)"
assert "the retried payload has no inline comments and carries the finding with path:line in the body" \
  "$([ "$(jq '.comments|length' "$CURL_BODY_CAPTURE")" = "0" ] && jq -e '.body | contains("src/a.rs:184") and contains("off-diff finding") and contains("summary")' "$CURL_BODY_CAPTURE" >/dev/null && echo 1 || echo 0)"

# --- mutation self-check (CLAUDE.md rule 14) ---------------------------------
# Without `set -e`, TOKEN=$(gh-app-token.sh) swallows the stub's failure and
# curl fires anyway with an empty Authorization token -- silently posting an
# unauthenticated request instead of aborting. Proves assertion 7 above would
# actually catch a reverted `set -euo pipefail` line, not just document it.
MUTATED="$WORK/gh-app-review-mutated.sh"
sed 's/^set -euo pipefail$/set +e/' "$SCRATCH/gh-app-review.sh" > "$MUTATED"
if diff -q "$SCRATCH/gh-app-review.sh" "$MUTATED" >/dev/null 2>&1; then
  assert "mutation self-check: the set -euo pipefail line exists to mutate (if this fails, it was reshaped and this suite no longer exercises it)" 0
else
  chmod +x "$MUTATED"
  cp "$SCRATCH/gh-app-token.sh" "$WORK/gh-app-token.sh"
  chmod +x "$WORK/gh-app-token.sh"
  rm -f "$CURL_CALLED_MARKER"
  RUN_OUT=$(printf '%s' "$PAYLOAD" | PATH="$STUBDIR:$PATH" STUB_TOKEN_FAIL=1 "$MUTATED" "482" 2>/dev/null) \
    && RUN_RC=0 || RUN_RC=$?
  assert "mutation self-check: with set -euo pipefail removed, a failing token mint wrongly lets curl fire anyway -- proving assertion 7 would fail if that guard were ever reverted" \
    "$([ -e "$CURL_CALLED_MARKER" ] && echo 1 || echo 0)"
fi

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
if [ "$FAIL" -gt 0 ]; then
  exit 1
fi
