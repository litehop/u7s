#!/usr/bin/env bash
# Logic test for scripts/gcp/{setup,vps}.sh against a stub gcloud on PATH. The scripts
# act on a real, shared GCP project, so what matters is: dry-run can never change it,
# a wrong/missing gcloud configuration never falls through to another project, VPSes
# are always cheap-and-self-limiting Spot VMs, and gc cannot touch unrelated instances.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"

PASS=0; FAIL=0
assert() {
  local label="$1" ok="$2"
  if [[ "$ok" =~ ^1+$ ]]; then echo "PASS: $label"; PASS=$((PASS + 1)); else echo "FAIL: $label"; FAIL=$((FAIL + 1)); fi
}
has() { grep -qF -- "$1" <<<"$2" && echo 1 || echo 0; }
hasnt() { grep -qF -- "$1" <<<"$2" && echo 0 || echo 1; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir "$TMP/bin"
export GCP_DELETE_SLEEP=0 GCP_OPS_SLEEP=0

cat >"$TMP/bin/gcloud" <<'EOF'
#!/usr/bin/env bash
echo "$*" >>"$STUB_LOG"
echo "${CLOUDSDK_ACTIVE_CONFIG_NAME-<unset>}" >>"$STUB_LOG.cfg"
env | grep '^CLOUDSDK_' >>"$STUB_LOG.env" || true
case "$*" in
  "config configurations describe "*) [ "${STUB_NO_CONFIG:-0}" = 1 ] && exit 1; exit 0 ;;
  "config get-value project") echo "${CLOUDSDK_CORE_PROJECT:-${STUB_PROJECT-proj}}"; exit 0 ;;
  "config get-value account") echo "${CLOUDSDK_CORE_ACCOUNT:-${STUB_ACCOUNT-acct@example.com}}"; exit 0 ;;
  "config get-value compute/zone") echo "${CLOUDSDK_COMPUTE_ZONE:-${STUB_ZONE-us-west1-b}}"; exit 0 ;;
  "services list "*) echo "${STUB_SERVICES:-}"; exit 0 ;;
  "compute networks subnets describe "*)
    case "$*" in
      *"describe u7s-test-b "*externalIpv6Prefix*) echo "${STUB_V6_PREFIX_B-2600:1900:4000:2::/64}" ;;
      *externalIpv6Prefix*) echo "${STUB_V6_PREFIX-2600:1900:4000:1::/64}" ;;
      *logConfig.enable*) echo "${STUB_FLOWLOGS-True}" ;;
      *) echo "${STUB_STACK-IPV4_IPV6}" ;;
    esac; exit 0 ;;
  "compute firewall-rules describe u7s-test-allow-internal-v6 "*) echo "${STUB_FW_V6-2600:1900:4000:2::/64;2600:1900:4000:1::/64}"; exit 0 ;;
  "compute firewall-rules describe u7s-test-allow-internal "*) echo "${STUB_FW_V4-10.82.0.0/24;10.80.0.0/24}"; exit 0 ;;
  "compute instances list "*) echo "${STUB_INSTANCES:-}"; exit 0 ;;
  "compute instances describe "*) case "$* " in *" ${STUB_DESCRIBE_FAIL:-<none>} "*) exit 1 ;; *" ${STUB_NOTFOUND:-<none>} "*) echo "ERROR: (gcloud.compute.instances.describe) The resource was not found" >&2; exit 1 ;; esac; echo "${STUB_LABEL-1}"; exit 0 ;;
  "compute operations list "*) [ "${STUB_OPS_FAIL:-0}" = 1 ] && { echo "ERROR: denied on proj" >&2; exit 1; }; echo "${STUB_OPS:-}"; exit 0 ;;
  "compute firewall-rules list "*"-lb-v"*) [ "${STUB_FWLIST_FAIL:-0}" = 1 ] && exit 1; [ -z "${STUB_LB_RULES:-}" ] || echo "$STUB_LB_RULES"; exit 0 ;;
  "compute firewall-rules delete "*) [[ "$*" == *"${STUB_FWDEL_FAIL:-<none>}"* ]] && exit 1; exit 0 ;;
  "compute "*" list "*)
    [ "${STUB_LIST_FAIL:-0}" = 1 ] && exit 1
    for w in ${STUB_EXISTING:-}; do case "$* " in *"name=$w "*) echo "$w" ;; esac; done
    exit 0 ;;
esac
exit 0
EOF
chmod +x "$TMP/bin/gcloud"

# run <script> args... -> sets OUT, RC, LOG (gcloud calls)
run() {
  : >"$TMP/log"; : >"$TMP/log.cfg"; : >"$TMP/log.env"
  RC=0
  OUT="$(PATH="$TMP/bin:$PATH" STUB_LOG="$TMP/log" "$@" 2>&1)" || RC=$?
  LOG="$(cat "$TMP/log")"
  CFG="$(sort -u "$TMP/log.cfg")"
  ENVS="$(sort -u "$TMP/log.env")"
}

PROBE_EXIST="u7s-probe u7s-probe-allow-iap-ssh"
SETUP="$HERE/setup.sh"
VPS="$HERE/vps.sh"

# --- setup.sh --dry-run
export STUB_SERVICES="compute.googleapis.com"
unset STUB_EXISTING || true
run "$SETUP" --dry-run
assert "dry-run exits 0 on an empty project" "$([ "$RC" = 0 ] && echo 1 || echo 0)"
READ_ONLY_RE='^(config get-value |config configurations describe |services list |compute [a-z-]+( subnets)? (list|describe) )'
admitted="$(grep -E "$READ_ONLY_RE" <<<$'compute instances delete list x\ncompute networks delete describe x\ncompute instances list x' || true)"
assert "the read-only allowlist admits only list/describe verbs, not a delete of a resource named list/describe (else a mutating dry run would pass the check)" \
  "$([ "$admitted" = 'compute instances list x' ] && echo 1 || echo 0)"
not_read_only="$(grep -vE "$READ_ONLY_RE" <<<"$LOG" || true)"
assert "dry-run issues only allowlisted read-only gcloud calls (a mutating dry run would change the operator's project without review); offender: '$not_read_only'" \
  "$([ -z "$not_read_only" ] && [ -n "$LOG" ] && echo 1 || echo 0)"
assert "dry-run prints its target first so the operator approves the real run against the right project" \
  "$([ "$(head -1 <<<"$OUT")" = "target: project=proj account=acct@example.com config=u7s-gcp" ] && echo 1 || echo 0)"
assert "every gcloud call runs under the u7s-gcp configuration (else it hits the operator's default project)" \
  "$([ "$CFG" = u7s-gcp ] && echo 1 || echo 0)"
CLOUDSDK_CORE_PROJECT=evil run "$SETUP" --dry-run
assert "a stray CLOUDSDK_CORE_PROJECT cannot retarget the scripts away from the named configuration" \
  "$(has 'project=proj ' "$OUT")$(hasnt 'evil' "$OUT")"
CLOUDSDK_CORE_ACCOUNT=evil@example.com run "$SETUP" --dry-run
assert "a stray CLOUDSDK_CORE_ACCOUNT cannot change the account" "$(hasnt 'evil@' "$OUT")"
U7S_GCP_CONFIG=other run "$SETUP" --dry-run
assert "U7S_GCP_CONFIG selects the configuration for every call and the target line" \
  "$([ "$CFG" = other ] && echo 1 || echo 0)$(has 'config=other' "$OUT")"
assert "dry-run still queried project state" "$(has 'services list' "$LOG")"
assert "dry-run prints the IAP enable it would run" "$(has 'WOULD RUN: gcloud services enable iap.googleapis.com' "$OUT")"
assert "dry-run does not re-enable compute when already on" "$(hasnt 'enable compute.googleapis.com' "$OUT")"
assert "dry-run prints VPC create (custom mode)" "$(has 'WOULD RUN: gcloud compute networks create u7s-test --subnet-mode=custom' "$OUT")"
assert "dry-run prints the 10.80.0.0/24 us-west1 subnet" "$(has '--range=10.80.0.0/24 --region=us-west1' "$OUT")"
assert "dry-run prints IAP-only ssh firewall" "$(has '--allow=tcp:22 --source-ranges=35.235.240.0/20' "$OUT")"
assert "dry-run prints the intra-VPC firewall sourced from both u7s-test subnets (else cp and w1 on different subnets cannot talk)" \
  "$(has 'create u7s-test-allow-internal --network=u7s-test --direction=INGRESS --allow=all --source-ranges=10.80.0.0/24,10.82.0.0/24' "$OUT")"
assert "dry-run prints the second subnet u7s-test-b on 10.82.0.0/24 in the same VPC and region, dual-stack" \
  "$(has 'WOULD RUN: gcloud compute networks subnets create u7s-test-b --network=u7s-test --range=10.82.0.0/24 --region=us-west1 --stack-type=IPV4_IPV6 --ipv6-access-type=EXTERNAL' "$OUT")"
assert "both u7s-test subnets are created with flow logs at the coarsest aggregation (flow logs bill per GB ingested)" \
  "$([ "$(grep -c 'subnets create u7s-test.* --enable-flow-logs --logging-aggregation-interval=interval-5-min --logging-flow-sampling=0.5' <<<"$OUT")" = 2 ] && echo 1 || echo 0)$(hasnt 'flow-logs' "$(grep 'u7s-probe' <<<"$OUT")")"
assert "a dry run on an empty project sources the IPv6 internal rule from both subnets' placeholders (the prefixes exist only after creation)" \
  "$(has '--source-ranges=<u7s-test-external-ipv6-prefix>,<u7s-test-b-external-ipv6-prefix>' "$OUT")"

# structural: no mutating gcloud call outside mutate(), so --dry-run cannot reach one
bare="$(grep -nE 'gcloud[^"]* (create|enable|delete|update)( |$)' "$SETUP" | grep -v '^\s*[0-9]*:\s*#' | grep -v 'WOULD RUN' || true)"
assert "setup.sh has no mutating gcloud call except via mutate()" \
  "$([ -z "$bare" ] && [ -z "$(grep -E '&& exists |if \[ .* exists ' "$SETUP" | grep -v ' list')" ] && echo 1 || echo 0)"

# idempotent: everything exists -> nothing to do, in both modes
export STUB_SERVICES=$'compute.googleapis.com\niap.googleapis.com'
export STUB_EXISTING="u7s-test u7s-test-b u7s-test-allow-iap-ssh u7s-test-allow-internal u7s-test-allow-internal-v6 $PROBE_EXIST"
run "$SETUP" --dry-run
assert "a fully set-up project yields no planned changes (setup must be re-runnable)" "$(hasnt 'WOULD RUN' "$OUT")"
run "$SETUP"
assert "real mode on a fully set-up project makes no mutating call" \
  "$([ -z "$(grep -E ' (create|enable)( |$)' <<<"$LOG")" ] && [ "$RC" = 0 ] && echo 1 || echo 0)"

# partial state: only the missing pieces are planned
export STUB_EXISTING="u7s-test u7s-test-b u7s-test-allow-iap-ssh $PROBE_EXIST"
run "$SETUP" --dry-run
assert "partial state plans only the missing internal firewall rule (existing ones must not be recreated)" \
  "$(has 'WOULD RUN: gcloud compute firewall-rules create u7s-test-allow-internal' "$OUT")$(hasnt 'networks create' "$OUT")$(hasnt 'allow-iap-ssh' "$(grep 'WOULD RUN' <<<"$OUT")")$(hasnt 'subnets create' "$OUT")"
export STUB_EXISTING="u7s-test u7s-test-b $PROBE_EXIST"
run "$SETUP" --dry-run
assert "network without firewalls plans both firewall rules but no network" \
  "$(has 'create u7s-test-allow-iap-ssh' "$OUT")$(has 'create u7s-test-allow-internal' "$OUT")$(hasnt 'networks create' "$OUT")"
export STUB_EXISTING="u7s-test-allow-iap-ssh"
run "$SETUP" --dry-run
assert "a name that merely contains another resource's name does not count as existing" \
  "$(has 'networks create u7s-test --subnet-mode=custom' "$OUT")"
export STUB_EXISTING="u7s-test u7s-test-b u7s-test-allow-iap-ssh u7s-test-allow-internal u7s-test-allow-internal-v6 $PROBE_EXIST"
STUB_LIST_FAIL=1 run "$SETUP" --dry-run
assert "a failing gcloud list (e.g. permission denied) aborts instead of reading as 'not found'" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(hasnt 'WOULD RUN' "$OUT")"

# --- dual-stack subnet and IPv6 firewall
export STUB_EXISTING="u7s-test u7s-test-b u7s-test-allow-iap-ssh u7s-test-allow-internal u7s-test-allow-internal-v6 $PROBE_EXIST"
STUB_STACK=IPV4_ONLY run "$SETUP" --dry-run
assert "an IPV4_ONLY subnet is updated in place to external dual-stack (dual-stack VMs cannot get IPv6 otherwise) and not recreated" \
  "$(has 'WOULD RUN: gcloud compute networks subnets update u7s-test --region=us-west1 --stack-type=IPV4_IPV6 --ipv6-access-type=EXTERNAL' "$OUT")$(hasnt 'subnets create' "$OUT")"
STUB_STACK=IPV4_IPV6 run "$SETUP" --dry-run
assert "an already dual-stack subnet is left alone (setup must be re-runnable)" "$(hasnt 'subnets update' "$OUT")"
export STUB_EXISTING="u7s-test u7s-test-b u7s-test-allow-iap-ssh u7s-test-allow-internal $PROBE_EXIST"
run "$SETUP" --dry-run
assert "the IPv6 internal rule mirrors the IPv4 one (allow all, source restricted to the subnet's own range) and never opens ::/0" \
  "$(has 'WOULD RUN: gcloud compute firewall-rules create u7s-test-allow-internal-v6 --network=u7s-test --direction=INGRESS --allow=all --source-ranges=2600:1900:4000:1::/64,2600:1900:4000:2::/64' "$OUT")$(hasnt '::/0' "$OUT")$(hasnt '0.0.0.0/0' "$OUT")"
assert "there is no IPv6 ssh rule (IAP is IPv4-only, so ssh stays IAP-only)" "$(hasnt 'iap-ssh-v6' "$OUT")"
run "$SETUP"
assert "real mode feeds both subnets' actual external IPv6 /64s into the IPv6 rule (else v6 between subnets is dropped)" \
  "$(has 'firewall-rules create u7s-test-allow-internal-v6 --network=u7s-test --direction=INGRESS --allow=all --source-ranges=2600:1900:4000:1::/64,2600:1900:4000:2::/64' "$LOG")"
STUB_V6_PREFIX= run "$SETUP"
assert "real mode aborts rather than creating an IPv6 rule with an empty source range" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(hasnt 'internal-v6' "$LOG")"
unset STUB_EXISTING
run "$SETUP" --dry-run
assert "a missing subnet is created dual-stack from the start" \
  "$(has '--range=10.80.0.0/24 --region=us-west1 --stack-type=IPV4_IPV6 --ipv6-access-type=EXTERNAL' "$OUT")"

# --- migrating a project set up before u7s-test-b
export STUB_EXISTING="u7s-test u7s-test-allow-iap-ssh u7s-test-allow-internal u7s-test-allow-internal-v6 $PROBE_EXIST"
STUB_FW_V4=10.80.0.0/24 STUB_FW_V6=2600:1900:4000:1::/64 STUB_FLOWLOGS=False run "$SETUP"
plan="$(grep -E ' (create|update) ' <<<"$LOG" || true)"
assert "an existing single-subnet project gains u7s-test-b and both internal rules widen in place to both subnets (recreating a rule would briefly cut intra-VPC traffic)" \
  "$(has 'subnets create u7s-test-b --network=u7s-test --range=10.82.0.0/24' "$plan")$(has 'firewall-rules update u7s-test-allow-internal --source-ranges=10.80.0.0/24,10.82.0.0/24' "$plan")$(has 'firewall-rules update u7s-test-allow-internal-v6 --source-ranges=2600:1900:4000:1::/64,2600:1900:4000:2::/64' "$plan")$(hasnt 'firewall-rules create u7s-test-allow-internal' "$plan")"
assert "an existing subnet without flow logs gets them by update, not by recreating it" \
  "$(has 'subnets update u7s-test --region=us-west1 --enable-flow-logs --logging-aggregation-interval=interval-5-min --logging-flow-sampling=0.5' "$plan")$(hasnt 'subnets create u7s-test ' "$plan")"
export STUB_EXISTING="u7s-test u7s-test-b u7s-test-allow-iap-ssh u7s-test-allow-internal u7s-test-allow-internal-v6 $PROBE_EXIST"
STUB_FW_V4="10.80.0.0/24;10.82.0.0/24;0.0.0.0/0" run "$SETUP" --dry-run
assert "an internal rule with an extra source range is narrowed back to exactly the two subnets (a wider source would admit outsiders)" \
  "$(has 'WOULD RUN: gcloud compute firewall-rules update u7s-test-allow-internal --source-ranges=10.80.0.0/24,10.82.0.0/24' "$OUT")"

# --- probe VPC (outside-VPC source for the external-reachability check)
export STUB_EXISTING="u7s-test u7s-test-b u7s-test-allow-iap-ssh u7s-test-allow-internal u7s-test-allow-internal-v6"
run "$SETUP" --dry-run
assert "a project without the probe VPC plans a custom-mode u7s-probe network (an auto-mode one would add a subnet in every region)" \
  "$(has 'WOULD RUN: gcloud compute networks create u7s-probe --subnet-mode=custom' "$OUT")"
assert "the probe subnet is dual-stack with EXTERNAL IPv6 on a range that does not overlap u7s-test (10.80.0.0/24)" \
  "$(has 'subnets create u7s-probe --network=u7s-probe --range=10.81.0.0/24 --region=us-west1 --stack-type=IPV4_IPV6 --ipv6-access-type=EXTERNAL' "$OUT")"
assert "the probe VPC gets IAP ssh (tcp:22 from IAP's range only) so the harness can reach the probe VM" \
  "$(has 'firewall-rules create u7s-probe-allow-iap-ssh --network=u7s-probe --direction=INGRESS --allow=tcp:22 --source-ranges=35.235.240.0/20' "$OUT")"
probe_plan="$(grep 'WOULD RUN' <<<"$OUT" | grep -E 'u7s-probe' || true)"
assert "the probe VPC gets no allow-internal or any-source rule: it must stay unable to reach u7s-test except as an outsider" \
  "$(hasnt 'allow-internal' "$probe_plan")$(hasnt '0.0.0.0/0' "$probe_plan")$(hasnt '::/0' "$probe_plan")$(hasnt '--allow=all' "$probe_plan")"
export STUB_EXISTING="u7s-test u7s-test-b u7s-test-allow-iap-ssh u7s-test-allow-internal u7s-test-allow-internal-v6 $PROBE_EXIST"
run "$SETUP"
assert "an existing probe VPC is left alone (setup must be re-runnable)" \
  "$(has 'ok: network u7s-probe' "$OUT")$(has 'ok: subnet u7s-probe (dual-stack)' "$OUT")$(has 'ok: firewall u7s-probe-allow-iap-ssh' "$OUT")$(hasnt 'u7s-probe' "$(grep -E ' (create|update) ' <<<"$LOG" || true)")"
STUB_STACK=IPV4_ONLY run "$SETUP" --dry-run
assert "a non-dual-stack probe subnet is updated in place" \
  "$(has 'WOULD RUN: gcloud compute networks subnets update u7s-probe --region=us-west1 --stack-type=IPV4_IPV6 --ipv6-access-type=EXTERNAL' "$OUT")"

# real mode executes what dry-run would print
export STUB_SERVICES="compute.googleapis.com"
unset STUB_EXISTING
run "$SETUP"
assert "real mode runs the IAP enable" "$(has 'services enable iap.googleapis.com' "$LOG")"
assert "real mode runs the VPC create" "$(has 'compute networks create u7s-test --subnet-mode=custom' "$LOG")"

# --- fail loud on missing configuration / project, for every script
for args in "$SETUP --dry-run" "$SETUP" "$VPS list" "$VPS gc" "$VPS up t1" "$VPS down t1"; do
  # shellcheck disable=SC2086
  STUB_NO_CONFIG=1 run $args
  assert "'${args##*/} ' fails when the u7s-gcp configuration is missing (else gcloud would use the default project)" \
    "$([ "$RC" != 0 ] && [ -z "$(grep -E ' (create|delete|enable)( |$)' <<<"$LOG")" ] && echo 1 || echo 0)"
  # shellcheck disable=SC2086
  STUB_PROJECT= run $args
  assert "'${args##*/} ' fails when the configuration has no project" \
    "$([ "$RC" != 0 ] && [ -z "$(grep -E ' (create|delete|enable)( |$)' <<<"$LOG")" ] && echo 1 || echo 0)"
done

# A verified caller's vps.sh calls skip the re-check (two gcloud round trips each), but only for
# the same named configuration, and never for a configuration that was not verified.
run bash -c '. "$1"; gcp_require_config; "$2" list; "$2" list' _ "$HERE/lib.sh" "$VPS"
assert "a verified configuration is not re-checked by nested vps.sh calls (each repeat is two gcloud round trips)" \
  "$([ "$RC" = 0 ] && [ "$(grep -c 'config configurations describe' <<<"$LOG")" = 1 ] && echo 1 || echo 0)"
run env U7S_GCP_CONFIG_VERIFIED=another-config STUB_NO_CONFIG=1 "$VPS" list
assert "a verification recorded for another configuration does not excuse this one (else a missing config falls through to gcloud's default project)" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)"

# --- vps.sh up
unset STUB_EXISTING
run "$VPS" up t1
assert "up succeeds" "$([ "$RC" = 0 ] && echo 1 || echo 0)"
create="$(grep 'compute instances create' <<<"$LOG" || true)"
assert "up uses SPOT (a standard VM would bill continuously)" "$(has '--provisioning-model=SPOT' "$create")"
assert "up stops, not deletes, on preemption (disk/logs survive for post-mortem)" "$(has '--instance-termination-action=STOP' "$create")"
assert "up caps lifetime at 16h (a forgotten VPS stops itself)" "$(has '--max-run-duration=16h' "$create")"
assert "up labels u7s-test=1 (gc and list find it by label)" "$(has '--labels=u7s-test=1' "$create")"
assert "up joins the u7s-test network/subnet (the IAP-only firewall applies there)" "$(has '--network=u7s-test --subnet=u7s-test' "$create")"
assert "up is e2-micro on the ubuntu-2604 family" "$(has '--machine-type=e2-micro' "$create")$(has '--image-family=ubuntu-2604-lts-amd64' "$create")"
U7S_GCP_MACHINE_TYPE=e2-standard-2 run "$VPS" up t1
create="$(grep 'compute instances create' <<<"$LOG" || true)"
assert "U7S_GCP_MACHINE_TYPE overrides the machine type (the dual-stack sonobuoy subset saturates e2-micro) and nothing else" \
  "$(has '--machine-type=e2-standard-2' "$create")$(hasnt 'e2-micro' "$create")$(has '--provisioning-model=SPOT' "$create")"
unset U7S_GCP_BOOT_DISK_TYPE
run "$VPS" up t1
create="$(grep 'compute instances create' <<<"$LOG" || true)"
assert "boot disk defaults to pd-balanced (HDD-class pd-standard wedges a 1 GiB node under pod bursts, so every test VM is SSD-class)" "$(has '--boot-disk-type=pd-balanced' "$create")$(hasnt 'pd-standard' "$create")"
U7S_GCP_BOOT_DISK_TYPE=pd-standard run "$VPS" up t1
create="$(grep 'compute instances create' <<<"$LOG" || true)"
assert "U7S_GCP_BOOT_DISK_TYPE selects the boot disk class (the slow-disk repro needs pd-standard) and nothing else" \
  "$(has '--boot-disk-type=pd-standard' "$create")$(hasnt 'pd-balanced' "$create")$(has '--boot-disk-size=10GB' "$create")"
run "$VPS" up --machine-type n1-custom-1-1024 t1
create="$(grep 'compute instances create' <<<"$LOG" || true)"
assert "up --machine-type reaches gcloud (a tool that cannot pick the shape forces raw gcloud, bypassing labels and the 16h cap)" \
  "$(has '--machine-type=n1-custom-1-1024' "$create")$(hasnt 'e2-micro' "$create")$(has '--labels=u7s-test=1' "$create")"
run "$VPS" up t1
create="$(grep 'compute instances create' <<<"$LOG" || true)"
assert "up tags the VPS u7s-test-vps (a test's narrow firewall rule targets the tag, never every instance on the network)" \
  "$(has '--tags=u7s-test-vps' "$create")"
assert "up pins the configured zone explicitly (else gcloud may prompt for one interactively)" "$(has '--zone=us-west1-b' "$create")"
STUB_ZONE= run "$VPS" up t1
assert "up without a configured zone fails instead of prompting or guessing" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(hasnt 'instances create' "$LOG")"
assert "up adds no firewall rules (ingress stays limited to the IAP and intra-subnet rules from setup)" "$(hasnt 'firewall' "$LOG")"

assert "up defaults to IPV4_ONLY with no IPv6 flags (existing gate/e2e VMs must not change when the subnet is dual-stack)" \
  "$(has '--stack-type=IPV4_ONLY' "$create")$(hasnt 'IPV6' "$(sed 's/IPV4_ONLY//' <<<"$create")")$(hasnt 'ipv6-network-tier' "$create")"
run "$VPS" up --stack-type IPV4_IPV6 t2
create="$(grep 'compute instances create' <<<"$LOG" || true)"
assert "up --stack-type IPV4_IPV6 requests a dual-stack NIC with external IPv6 (premium tier) while staying Spot on the same subnet" \
  "$(has 'instances create t2' "$create")$(has '--stack-type=IPV4_IPV6' "$create")$(has '--ipv6-network-tier=PREMIUM' "$create")$(has '--provisioning-model=SPOT' "$create")$(has '--subnet=u7s-test' "$create")"
run "$VPS" up --stack-type IPV6_ONLY t3
assert "an unsupported stack type is rejected before any instance is created" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(hasnt 'instances create' "$LOG")"

run "$VPS" up --stack-type IPV4_IPV6 --network u7s-probe p1
create="$(grep 'compute instances create' <<<"$LOG" || true)"
assert "up --network u7s-probe puts a Spot, labelled, dual-stack VM in the probe VPC and not in u7s-test (else it is not an outsider and the label-based gc misses it)" \
  "$(has '--network=u7s-probe --subnet=u7s-probe' "$create")$(hasnt 'u7s-test ' "$create")$(has '--labels=u7s-test=1' "$create")$(has '--provisioning-model=SPOT' "$create")$(has '--stack-type=IPV4_IPV6' "$create")"
run "$VPS" up --stack-type IPV4_IPV6 --subnet u7s-test-b w2
create="$(grep 'compute instances create' <<<"$LOG" || true)"
assert "up --subnet u7s-test-b puts a Spot, labelled VM on the second subnet of u7s-test (where a node must sit for the disjoint-subnet path)" \
  "$(has '--network=u7s-test --subnet=u7s-test-b ' "$create")$(has '--labels=u7s-test=1' "$create")$(has '--provisioning-model=SPOT' "$create")"
run "$VPS" up --network u7s-probe --subnet u7s-test-b p3
assert "a subnet that is not in the chosen network is rejected before any instance is created" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(hasnt 'instances create' "$LOG")"
run "$VPS" up --subnet evil-sub p4
assert "an unknown subnet is rejected before any instance is created" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(hasnt 'instances create' "$LOG")"
run "$VPS" up --network evil-net p2
assert "a network other than u7s-test/u7s-probe is rejected before any instance is created" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(hasnt 'instances create' "$LOG")"

# --- ssh / scp go through IAP
run "$VPS" ssh t1 -- free -m
assert "ssh tunnels through IAP (port 22 is closed to the internet)" "$(has 'compute ssh t1 --tunnel-through-iap -- free -m' "$LOG")"
run "$VPS" scp a.txt t1:/tmp/
assert "scp tunnels through IAP" "$(has 'compute scp --tunnel-through-iap a.txt t1:/tmp/' "$LOG")"

# --- gc
export STUB_INSTANCES=$'a\tus-west1-b\nb\tus-east1-c'
run "$VPS" gc
assert "gc lists only labels.u7s-test=1 (other instances in the project must survive)" "$(has 'instances list --filter=labels.u7s-test=1' "$LOG")"
assert "gc deletes every listed instance in the zone it was listed in (a project-wide gc spans zones)" \
  "$(has 'instances delete a --zone=us-west1-b --quiet' "$LOG")$(has 'instances delete b --zone=us-east1-c --quiet' "$LOG")"
assert "gc deletes nothing it did not list" "$([ "$(grep -c 'instances delete' <<<"$LOG")" = 2 ] && echo 1 || echo 0)"
STUB_DESCRIBE_FAIL=a run "$VPS" gc
assert "gc continues past an instance it cannot describe (later instances must not be left running and billing)" \
  "$(has 'instances delete b --zone=us-east1-c --quiet' "$LOG")$(hasnt 'instances delete a ' "$LOG")"
assert "gc reports the failed instance and exits non-zero (a silent partial sweep looks like a clean one)" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(has 'failed to delete: a' "$OUT")$(hasnt 'failed to delete: a b' "$OUT")"
unset STUB_INSTANCES
run "$VPS" gc
assert "gc with no labelled instances deletes nothing" "$(hasnt 'delete' "$LOG")"
export STUB_INSTANCES=$'u7s-e2e-1-probe\tus-west1-b'
run "$VPS" gc
assert "gc sweeps a leftover probe VM in the probe VPC (it carries the u7s-test=1 label like every harness VM)" \
  "$(has 'instances delete u7s-e2e-1-probe --zone=us-west1-b --quiet' "$LOG")"
unset STUB_INSTANCES
export STUB_LB_RULES=$'u7s-e2e-1-lb-v6\nu7s-e2e-1-lb-v4\nu7s-test-allow-internal'
run "$VPS" gc
assert "gc deletes leftover per-run LB firewall rules, both families (a killed run leaves a rule admitting a probe address)" \
  "$(has 'firewall-rules delete u7s-e2e-1-lb-v6 --quiet' "$LOG")$(has 'firewall-rules delete u7s-e2e-1-lb-v4 --quiet' "$LOG")"
assert "gc lists LB rules by the u7s-e2e-*-lb-v4/v6 name pattern only and never deletes a setup rule even if the filter over-matched" \
  "$(has "name~^u7s-e2e-.*-lb-v[46]\$" "$LOG")$(hasnt 'delete u7s-test-allow-internal' "$LOG")"
STUB_FWDEL_FAIL=u7s-e2e-1-lb-v6 run "$VPS" gc
assert "a firewall rule gc cannot delete is reported and fails gc (an open rule must not look swept)" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(has 'failed to delete: u7s-e2e-1-lb-v6' "$OUT")$(has 'firewall-rules delete u7s-e2e-1-lb-v4 --quiet' "$LOG")"
STUB_FWLIST_FAIL=1 run "$VPS" gc
assert "a failing firewall list makes gc fail instead of reporting a clean sweep" "$([ "$RC" != 0 ] && echo 1 || echo 0)"
unset STUB_LB_RULES

# --- down
run "$VPS" down t1
assert "down deletes a u7s-test=1 instance in the configured zone" "$(has 'instances delete t1 --zone=us-west1-b --quiet' "$LOG")"
CLOUDSDK_COMPUTE_ZONE=evil-zone run "$VPS" down t1
assert "a stray CLOUDSDK_COMPUTE_ZONE cannot redirect down to another zone" \
  "$(has 'instances delete t1 --zone=us-west1-b --quiet' "$LOG")$(hasnt 'evil-zone' "$LOG")"
CLOUDSDK_CONFIG=/nonexistent CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT=sa@example.com CLOUDSDK_CORE_PROJECT=evil run "$VPS" list
assert "only CLOUDSDK_ACTIVE_CONFIG_NAME survives into gcloud (config dir / impersonation vars would bypass the named configuration)" \
  "$([ "$ENVS" = 'CLOUDSDK_ACTIVE_CONFIG_NAME=u7s-gcp' ] && echo 1 || echo 0)"
STUB_LABEL= run "$VPS" down t1
assert "down refuses an unlabelled instance (it is not ours to delete)" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(hasnt 'instances delete' "$LOG")"
STUB_ZONE= run "$VPS" down t1
assert "down without a configured zone fails instead of guessing" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(hasnt 'instances delete' "$LOG")"
STUB_NOTFOUND=typo run "$VPS" down typo
assert "down of a nonexistent name fails (a typo must not report success while the real VPS keeps billing)" \
  "$([ "$RC" != 0 ] && echo 1 || echo 0)$(has 'does not exist' "$OUT")"

# --- list
run "$VPS" list
assert "list is restricted to the label and shows status (stopped VPSes still cost money)" \
  "$(has 'labels.u7s-test=1' "$LOG")$(has 'status' "$LOG")"

# --- preemption detection
# shellcheck source=lib.sh
. "$HERE/lib.sh"
export STUB_LOG="$TMP/log" PATH="$TMP/bin:$PATH"
STUB_OPS=op-1 gcp_vps_was_preempted t1 && p=1 || p=0
assert "a compute.instances.preempted operation reads as preempted (so gates report PREEMPTED, not FAIL)" "$p"
STUB_OPS= gcp_vps_was_preempted t1 && p=1 || p=0
assert "no preempted operation reads as not preempted" "$([ "$p" = 0 ] && echo 1 || echo 0)"
: >"$STUB_LOG"
STUB_OPS_FAIL=1 gcp_vps_was_preempted t1 && p=0 || p=$?
assert "a lookup that keeps failing is 'unknown' (2), not 'not preempted' (1): gates must not score a reclaimed VPS as a u7s FAIL" "$([ "$p" = 2 ] && echo 1 || echo 0)"
err="$(STUB_OPS_FAIL=1 gcp_vps_was_preempted t1 2>&1 >/dev/null || true)"
assert "a failing preemption lookup scrubs the project id from its stderr (console output gets pasted into PRs)" \
  "$(has 'denied on <project>' "$err")$(hasnt 'on proj' "$err")"
assert "the preemption lookup is retried before giving up" \
  "$([ "$(grep -c 'compute operations list' "$STUB_LOG")" -ge 3 ] && echo 1 || echo 0)"

# --- delete never exits its caller
: >"$STUB_LOG"
r=0; STUB_DESCRIBE_FAIL=t1 gcp_vps_delete t1 us-west1-b 2>/dev/null || r=$?
assert "a describe that keeps failing makes delete return non-zero, not exit the caller (an aborted gate skips later cleanup and leaks VPSes)" \
  "$([ "$r" = 1 ] && echo 1 || echo 0)"
assert "delete retries a failing describe (a transient API error must not leak a billing VPS)" \
  "$([ "$(grep -c 'instances describe' "$STUB_LOG")" = 4 ] && echo 1 || echo 0)"

r=0; STUB_NOTFOUND=t1 gcp_vps_delete t1 us-west1-b 2>/dev/null || r=$?
assert "a gate's delete of an already-gone VPS counts as deleted (a retried cleanup must not report a phantom leak)" \
  "$([ "$r" = 0 ] && echo 1 || echo 0)"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
