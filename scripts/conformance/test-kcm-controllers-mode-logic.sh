#!/usr/bin/env bash
# 04-start-kcm.sh must hand KCM the trimmed --controllers list only in mode T. If the T branch is
# lost, the trim A/B measures the untrimmed KCM and reports a false "no saving"; if R picks it up,
# the baseline is no longer the shipped controller set.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$DIR/../.." && pwd)"
PASS=0
FAIL=0
ok() { echo "PASS: $1"; PASS=$((PASS + 1)); }
bad() { echo "FAIL: $1"; FAIL=$((FAIL + 1)); }

BASE='*,bootstrap-signer-controller,token-cleaner-controller,-clusterrole-aggregation-controller,-service-cidr-controller'
# shellcheck source=scripts/conformance/kcm-mode.sh
source "$DIR/kcm-mode.sh"

eval "$(sed -n '/^# BEGIN kcm_controllers_for_mode$/,/^# END kcm_controllers_for_mode$/p' "$DIR/04-start-kcm.sh")"
declare -F kcm_controllers_for_mode >/dev/null || { echo "FAIL: kcm_controllers_for_mode not found in 04-start-kcm.sh"; exit 1; }

KCM_CONTROLLERS="$BASE"; kcm_controllers_for_mode T
if [ "$KCM_CONTROLLERS" = "$BASE,$KCM_TRIM_EXCLUDE" ]; then ok "mode T appends KCM_TRIM_EXCLUDE to --controllers"; else bad "mode T gave '$KCM_CONTROLLERS'"; fi

KCM_CONTROLLERS="$BASE"; kcm_controllers_for_mode R
if [ "$KCM_CONTROLLERS" = "$BASE" ]; then ok "mode R leaves --controllers untrimmed"; else bad "mode R gave '$KCM_CONTROLLERS'"; fi

KCM_CONTROLLERS="$BASE"; kcm_controllers_for_mode ""
if [ "$KCM_CONTROLLERS" = "$BASE" ]; then ok "no mode leaves --controllers untrimmed"; else bad "empty mode gave '$KCM_CONTROLLERS'"; fi

eval "$(sed -n '/^# BEGIN kcm_ported$/,/^# END kcm_ported$/p' "$DIR/04-start-kcm.sh")"
declare -F kcm_controllers_without_ported >/dev/null || { echo "FAIL: kcm_ported helpers not found in 04-start-kcm.sh"; exit 1; }

got="$(kcm_controllers_without_ported "$BASE" "a-controller,b-controller")"
if [ "$got" = "$BASE,-a-controller,-b-controller" ]; then ok "ported controllers are excluded from Go's --controllers"; else bad "ported exclusion gave '$got'"; fi

got="$(printf '# comment\n\na-controller\n  \nb-controller\n' | kcm_ported_names)"
if [ "$got" = "a-controller,b-controller" ]; then ok "ported file: comments and blanks skipped, names comma-joined"; else bad "ported names gave '$got'"; fi

got="$(printf '' | kcm_ported_names)" || true
if [ -z "$got" ]; then ok "empty ported file is pure Go (no names)"; else bad "empty ported file gave '$got'"; fi

# Go and Rust must never both run a controller: Go's added exclusions are exactly Rust's names.
ported="$(kcm_ported_names < "$DIR/kcm-ported-controllers.txt")"
go_flag="$(kcm_controllers_without_ported "$BASE" "$ported")"
excluded="${go_flag#*,-clusterrole-aggregation-controller,-service-cidr-controller}"
if [ -n "$ported" ] && [ "$excluded" = ",-${ported//,/,-}" ]; then ok "Go's added exclusions equal the Rust list from the shipped ported file"; else bad "exclusions '$excluded' vs ported '$ported'"; fi
for n in ${ported//,/ }; do
  case ",$go_flag," in
    *",$n,"*) bad "Go still lists $n by name ahead of -$n, and Go enables on the first match" ;;
    *) ok "Go does not enable ported $n by name" ;;
  esac
done

rust_block="$(sed -n '/setsid bash \/tmp\/kcm-supervisor.sh \/tmp\/u7s-kcm-rust/,/u7s-kcm-supervisor.log/p' "$DIR/04-start-kcm.sh")"
if grep -q -- '--secure-port=0' <<<"$rust_block"; then ok "rig u7s-kcm beside the Go KCM disables its secure port, so it cannot fail binding 10257"; else bad "rig u7s-kcm launch lacks --secure-port=0: it would crash-loop against the Go KCM on 10257"; fi

echo ""
echo "kcm-controllers-mode logic: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
