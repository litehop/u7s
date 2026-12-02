#!/usr/bin/env bash
# Deletes Actions caches nothing can read again, keeping the repo under the 10 GB quota so
# useful entries are never LRU-evicted. Deleted:
#   - everything saved from merge-queue refs (readable only by the queue run that wrote it);
#   - everything saved from the merge ref of a PR that is no longer open;
#   - within one ref, every entry of a key class but the newest. A class is the key with its
#     trailing lockfile hash stripped (v0-rust-*) or all release-bin-* keys together, so a
#     superseded lockfile or source generation is dropped while distinct jobs coexist.
#
# Usage: scripts/ci-cache-gc.sh [--dry-run]   (needs gh auth with actions: write, GH_REPO or a repo checkout)
set -euo pipefail

# select_deletions CACHES_JSON OPEN_PR_NUMBERS_JSON -> one cache id per line.
select_deletions() {
  jq -r --argjson open "$2" '
    def class:
      if startswith("release-bin-") then "release-bin"
      elif startswith("v0-rust-") then sub("-[0-9a-f]{8}$"; "")
      else . end;
    def pr_number: capture("^refs/pull/(?<n>[0-9]+)/merge$").n | tonumber;
    ( [ .[] | select(.ref | startswith("refs/heads/gh-readonly-queue/")) | .id ]
    + [ .[] | select(.ref | test("^refs/pull/[0-9]+/merge$"))
            | select((.ref | pr_number) as $n | $open | index($n) | not) | .id ]
    + ( group_by([.ref, (.key | class)])
        | map(sort_by(.created_at) | reverse | .[1:] | map(.id)) | add // [] )
    ) | unique | .[]' "$1"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  dry_run=0
  [ "${1:-}" = "--dry-run" ] && dry_run=1

  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT

  gh api --paginate 'repos/{owner}/{repo}/actions/caches?per_page=100' --jq '.actions_caches[]' | jq -s . > "$tmp/caches.json"
  open_prs="$(gh pr list --state open --limit 500 --json number --jq '[.[].number]')"

  select_deletions "$tmp/caches.json" "$open_prs" > "$tmp/ids"
  total="$(jq -r '[.[].size_in_bytes] | add // 0' "$tmp/caches.json")"
  jq -s . "$tmp/ids" > "$tmp/ids.json"
  doomed="$(jq -r --slurpfile ids "$tmp/ids.json" \
    '[.[] | select(.id as $i | $ids[0] | index($i)) | .size_in_bytes] | add // 0' "$tmp/caches.json")"
  echo "caches: $(jq length "$tmp/caches.json") entries, $((total / 1000000)) MB; deleting $(wc -l < "$tmp/ids" | tr -d ' ') entries, $((doomed / 1000000)) MB"

  while IFS= read -r id; do
    [ -n "$id" ] || continue
    if [ "$dry_run" -eq 1 ]; then
      echo "would delete cache $id"
    else
      gh api -X DELETE "repos/{owner}/{repo}/actions/caches/$id" > /dev/null || echo "warn: could not delete cache $id" >&2
    fi
  done < "$tmp/ids"
fi
