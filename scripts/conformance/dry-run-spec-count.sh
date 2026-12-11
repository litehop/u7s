#!/usr/bin/env bash
# Prints how many specs a ginkgo selection would run, from a dry-run of the
# conformance image's e2e.test inside a VM (host network, no cluster needed).
#
# Usage: dry-run-spec-count.sh --vm <vm> --image <image> --focus <regex>
#                              --label-filter <expr> [--skip <regex>]
set -euo pipefail

VM="" IMAGE="" FOCUS="" LABEL="" SKIP=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --vm) VM="$2"; shift 2 ;;
    --image) IMAGE="$2"; shift 2 ;;
    --focus) FOCUS="$2"; shift 2 ;;
    --label-filter) LABEL="$2"; shift 2 ;;
    --skip) SKIP="$2"; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 1 ;;
  esac
done
[ -n "$VM" ] && [ -n "$IMAGE" ] && [ -n "$FOCUS" ] && [ -n "$LABEL" ] || {
  echo "usage: $0 --vm <vm> --image <image> --focus <regex> --label-filter <expr> [--skip <regex>]" >&2; exit 1
}

# JSON built host-side so regex backslashes survive; base64 keeps it intact through ssh quoting.
# e2e.test writes into a host-mounted file: kubelet's sandbox GC removes this unmanaged
# container within seconds of its exit, which would take crictl's copy of the log with it.
CONFIG_B64="$(jq -n --arg image "$IMAGE" --arg focus "$FOCUS" --arg label "$LABEL" --arg skip "$SKIP" '
  {container: {
     metadata: {name: "spec-count"},
     image: {image: $image},
     command: ["/bin/sh", "-c", "exec /usr/local/bin/e2e.test \"$@\" > /out/out.log 2>&1", "sh"],
     args: (["--ginkgo.dry-run", "--ginkgo.no-color", "--provider=local",
             "--ginkgo.focus=" + $focus, "--ginkgo.label-filter=" + $label]
            + (if $skip == "" then [] else ["--ginkgo.skip=" + $skip] end)),
     mounts: [{container_path: "/out", host_path: "/tmp/spec-count"}],
     log_path: "spec-count.log",
     linux: {security_context: {namespace_options: {network: 2}}}},
   pod: {
     metadata: {name: "spec-count", namespace: "default", uid: "spec-count"},
     log_directory: "/tmp/spec-count",
     linux: {security_context: {namespace_options: {network: 2}}}}}' | base64 | tr -d '\n')"

OUT="$(limactl shell "$VM" sudo bash -s "$CONFIG_B64" <<'REMOTE'
set -eu
d=/tmp/spec-count
rm -rf "$d"; mkdir -p "$d"
echo "$1" | base64 -d > "$d/cfg.json"
jq .pod "$d/cfg.json" > "$d/pod.json"
jq .container "$d/cfg.json" > "$d/container.json"
crictl pull "$(jq -r .container.image.image "$d/cfg.json")" >/dev/null
# kubelet housekeeping stops sandboxes it does not manage, which can land between runp and
# start; the attempt is then simply repeated.
started=0; pod=""
for _ in 1 2 3 4 5; do
  if pod="$(crictl runp "$d/pod.json")" \
    && ctr="$(crictl create "$pod" "$d/container.json" "$d/pod.json")" \
    && crictl start "$ctr" >/dev/null; then
    started=1; break
  fi
  crictl stopp "$pod" >/dev/null 2>&1 || true; crictl rmp -f "$pod" >/dev/null 2>&1 || true
done
[ "$started" = 1 ] || { echo "dry-run container never started" >&2; exit 1; }
trap 'crictl stopp "$pod" >/dev/null 2>&1; crictl rmp -f "$pod" >/dev/null 2>&1; rm -rf "$d"' EXIT
for _ in $(seq 1 120); do
  grep -q '^Will run ' "$d/out.log" 2>/dev/null && break
  sleep 1
done
cat "$d/out.log" 2>/dev/null || true
REMOTE
)" || { echo "error: spec dry-run failed on $VM" >&2; exit 1; }

COUNT="$(printf '%s\n' "$OUT" | sed -n '/^Will run [0-9]/{s/^Will run \([0-9]*\) of.*/\1/p;q;}')"
[ -n "$COUNT" ] || { echo "error: no 'Will run N of M specs' line in the dry-run output:" >&2; printf '%s\n' "$OUT" | tail -20 >&2; exit 1; }
echo "$COUNT"
