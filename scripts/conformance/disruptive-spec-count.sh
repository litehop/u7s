#!/usr/bin/env bash
# Prints how many [Disruptive] specs the disruptive pass would select: the focus/skip regexes and
# the label filter that pass is given, applied to disruptive-specs.txt. Fails if the list was
# generated for a different conformance image or the label filter is not a shape this can evaluate.
#
# Usage: disruptive-spec-count.sh --image <image> --focus <regex> --label-filter <expr> [--skip <regex>]
#                                 [--list <file>]
# <expr> is "Disruptive" or "(FeatureGate: isSubsetOf {A, B}) && Disruptive".
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LIST="$HERE/disruptive-specs.txt" IMAGE="" FOCUS="" LABEL="" SKIP=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --list) LIST="$2"; shift 2 ;;
    --image) IMAGE="$2"; shift 2 ;;
    --focus) FOCUS="$2"; shift 2 ;;
    --label-filter) LABEL="$2"; shift 2 ;;
    --skip) SKIP="$2"; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 1 ;;
  esac
done
[ -n "$IMAGE" ] && [ -n "$FOCUS" ] && [ -n "$LABEL" ] || {
  echo "usage: $0 --image <image> --focus <regex> --label-filter <expr> [--skip <regex>] [--list <file>]" >&2; exit 1
}

if ! grep -qF "# [Disruptive] specs of ${IMAGE}:" "$LIST"; then
  echo "error: $LIST was not generated for $IMAGE; run scripts/conformance/gen-disruptive-specs.sh --k8s-version ${IMAGE##*:v}" >&2
  exit 1
fi

ALLOWED=""
case "$LABEL" in
  Disruptive) ;;
  "(FeatureGate: isSubsetOf {"*"}) && Disruptive")
    ALLOWED="${LABEL#*\{}"; ALLOWED="${ALLOWED%%\}*}"; ALLOWED="${ALLOWED//,/ }" ;;
  *) echo "error: cannot evaluate label filter '$LABEL' against $LIST" >&2; exit 1 ;;
esac

FOCUS="$FOCUS" SKIP="$SKIP" ALLOWED="$ALLOWED" HAS_GATE_FILTER="$([ -n "$ALLOWED" ] && echo 1 || echo 0)" \
  perl -ne '
    BEGIN {
      %ok = map { $_ => 1 } split " ", $ENV{ALLOWED};
      $n = 0;
    }
    next if /^#/;
    chomp;
    ($text, $gates) = split /\t/, $_, 2;
    next unless $text =~ /$ENV{FOCUS}/;
    next if $ENV{SKIP} ne "" && $text =~ /$ENV{SKIP}/;
    if ($ENV{HAS_GATE_FILTER}) {
      next if grep { !$ok{ s/^FeatureGate://r } } split /,/, ($gates // "");
    }
    $n++;
    END { print "$n\n" }
  ' "$LIST"
