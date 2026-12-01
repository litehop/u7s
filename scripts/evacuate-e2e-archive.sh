#!/usr/bin/env bash
# Copies run archives (dirs or .tar.gz) from this worktree's temp/e2e/ into the mayor
# checkout's temp/e2e/ so they outlive the worktree. The destination is always
# <main-worktree>/temp/e2e/<basename>; sources outside this worktree's temp/e2e/ are
# refused, and an existing destination is never overwritten.
#
# Usage: scripts/evacuate-e2e-archive.sh <run-dir-or-tarball>...
set -euo pipefail

[ "$#" -gt 0 ] || { echo "usage: $0 <run-dir-or-tarball>..." >&2; exit 2; }

top="$(realpath "$(git rev-parse --show-toplevel)")"
main="$(realpath "$(git worktree list --porcelain | sed -n '1s/^worktree //p')")"
if [ "$top" = "$main" ]; then
  echo "refusing: running in the main checkout ($main); source and destination are the same tree" >&2
  exit 1
fi
src_root="$top/temp/e2e"
dest_root="$main/temp/e2e"

srcs=()
dests=()
for arg in "$@"; do
  src="$(realpath -- "$arg" 2>/dev/null)" || { echo "refusing: $arg does not exist" >&2; exit 1; }
  case "$src" in
    "$src_root"/*) ;;
    *) echo "refusing: $arg resolves to $src, outside $src_root" >&2; exit 1 ;;
  esac
  dest="$dest_root/$(basename -- "$src")"
  if [ -e "$dest" ] || [ -L "$dest" ]; then
    echo "refusing: destination $dest already exists" >&2
    exit 1
  fi
  for d in ${dests[@]+"${dests[@]}"}; do
    [ "$d" != "$dest" ] || { echo "refusing: two sources map to $dest" >&2; exit 1; }
  done
  srcs+=("$src")
  dests+=("$dest")
done

mkdir -p "$dest_root"
# Copy everything into a staging dir first so a failing cp leaves nothing in the
# mayor's temp/e2e; the renames below stay on one filesystem.
stage="$(mktemp -d "$dest_root/.evacuate.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
for i in "${!srcs[@]}"; do
  cp -R -- "${srcs[$i]}" "$stage/$i"
done
moved=()
for i in "${!srcs[@]}"; do
  # The exists-check above ran before the copy. A directory source moved with mv -n onto
  # a destination directory that appeared since nests inside it and exits 0, so refuse
  # again right before the move and treat a nested "$dest/$i" as a failed move. BSD mv
  # exits 0 on a -n skip and GNU mv 9.x exits 1, so success is judged by the stage.
  rc=0
  if [ -e "${dests[$i]}" ] || [ -L "${dests[$i]}" ]; then
    rc=1
  else
    mv -n -- "$stage/$i" "${dests[$i]}" || rc=$?
  fi
  if [ "$rc" != 0 ] || [ -e "$stage/$i" ] || [ -L "$stage/$i" ] || [ -e "${dests[$i]}/$i" ]; then
    for d in ${moved[@]+"${moved[@]}"}; do rm -rf -- "$d"; done
    echo "failed moving ${dests[$i]} (destination appeared or mv failed); rolled back" >&2
    exit 1
  fi
  moved+=("${dests[$i]}")
done
printf '%s\n' "${dests[@]}"
