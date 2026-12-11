#!/usr/bin/env bash
# Unit tests for scripts/install.sh's systemd-unit-authoring logic.
#
# Structural (grep-against-literal-source) tests, following the pattern in
# scripts/conformance/test-network-flag-logic.sh: install.sh runs apt-get,
# writes to /etc/systemd/system, and needs root, so it cannot be executed
# directly by a unit test -- these assertions instead pin down the exact
# source text that a future edit must not silently regress.
#
# Primary regression this file exists for: u7s-kcm.service's ExecStart line
# originally wrapped kube-controller-manager in `bash -c '...'` so a single
# ExecStart could both convert the CA (openssl) and exec the real binary.
# That string contained an UNQUOTED `--controllers=*,-cloud-node-lifecycle-
# controller,...` -- when systemd hands a bash -c string to a real shell,
# that shell glob-expands the bare `*` against WorkingDirectory's contents
# (/var/lib/u7s, which is non-empty by the time KCM actually starts: ca.crt,
# kubeconfig, etc. all exist post-apiserver-bootstrap), silently corrupting
# the --controllers flag into a list of filenames instead of the intended
# "every built-in controller except these five" set. The fix splits this
# into ExecStartPre (cert conversion) + a plain ExecStart (no shell, so
# systemd's own line-splitting never globs).
#
# Also covers two smaller review findings: kubelet.service must depend on
# u7s-apiserver.service exactly like scheduler/kcm (all three read files
# that only exist after apiserver's first run), and binary staging must
# reject a non-executable match instead of silently installing it.
#
# Exits 0 on success, 1 on any assertion failure.
# shellcheck disable=SC2016 # file-wide: single-quoted grep patterns below
# intentionally match install.sh's literal, unexpanded source text.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib/drain-grep.sh"
# A command dying under set -e must say so: a silent exit before the Results
# line reads as "no output" in CI instead of a failure.
trap 'echo "FAIL: test script aborted at line $LINENO before reaching Results" >&2' ERR

DIR="$(cd "$(dirname "$0")" && pwd)"
INSTALL="$DIR/install.sh"
ROOT_DIR="$(cd "$DIR/.." && pwd)"
FLANNEL_MANIFEST="$ROOT_DIR/manifests/flannel.yaml"
KUBE_PROXY_MANIFEST="$ROOT_DIR/manifests/kube-proxy.yaml"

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
assert_true() {
  local label="$1"
  shift
  if "$@"; then
    echo "PASS: $label"
    PASS=$(( PASS + 1 ))
  else
    echo "FAIL: $label"
    FAIL=$(( FAIL + 1 ))
  fi
}
assert_false() {
  local label="$1"
  shift
  if ! "$@"; then
    echo "PASS: $label"
    PASS=$(( PASS + 1 ))
  else
    echo "FAIL: $label"
    FAIL=$(( FAIL + 1 ))
  fi
}

# ---------------------------------------------------------------------------
# Regression guard: the bash -c glob-injection bug. This is the load-bearing
# assertion -- it fails if someone reverts the ExecStartPre+plain-ExecStart
# fix back to wrapping kube-controller-manager's launch in a shell.
# ---------------------------------------------------------------------------
assert_false "(regression guard) install.sh no longer wraps any ExecStart in 'bash -c' (the wrapper that let the unquoted --controllers=* glob-expand against WorkingDirectory's contents at runtime)" \
  grep -qF 'ExecStart=/bin/bash -c' "$INSTALL"

assert_true "u7s-kcm.service converts the CA from DER to PEM via ExecStartPre, separately from the real launch" \
  grep -qF 'ExecStartPre=/usr/bin/openssl x509 -inform DER -in $STATE_DIR/ca.crt -out $STATE_DIR/ca.pem' "$INSTALL"

assert_true "u7s-kcm.service's ExecStart invokes kube-controller-manager directly as argv, not through a shell" \
  grep -qF 'ExecStart=$BIN_DIR/kube-controller-manager --kubeconfig=$STATE_DIR/kcm-kubeconfig' "$INSTALL"

# ---------------------------------------------------------------------------
# File-path kubeconfigs: KCM and the kubelet only live-reload a re-issued client
# cert / CA when the kubeconfig names files, so a worker's kubeconfig must never
# embed -data, and KCM's one-shot inputs must have a restart hook.
# ---------------------------------------------------------------------------
kcm_exec_line="$(grep -F 'ExecStart=$BIN_DIR/kube-controller-manager' "$INSTALL")"
assert_false "u7s-kcm.service passes no --service-account-private-key-file: legacy service-account token Secrets are unsupported, so KCM's token controller must stay off" \
  grep -qF -- '--service-account-private-key-file' <<<"$kcm_exec_line"

assert_true "u7s-kcm.service runs each controller as its own system:controller:* service account, so a stolen KCM credential is not one shared identity (CIS 5.1.3)" \
  grep -qF -- '--use-service-account-credentials=true' <<<"$kcm_exec_line"

assert_true "u7s-kcm.service reads --root-ca-file from the apiserver-published ca-bundle.pem, the file the restart hook watches" \
  grep -qF -- '--root-ca-file=$STATE_DIR/ca-bundle.pem' <<<"$kcm_exec_line"

assert_true "u7s-kcm.service delegates authentication to the apiserver via the file-path kcm-kubeconfig -- without it :10257/metrics is 403 for every caller incl. cluster-admin" \
  grep -qF -- '--authentication-kubeconfig=$STATE_DIR/kcm-kubeconfig' <<<"$kcm_exec_line"
assert_true "u7s-kcm.service delegates authorization to the apiserver (SubjectAccessReview), so /metrics honours system:monitoring RBAC" \
  grep -qF -- '--authorization-kubeconfig=$STATE_DIR/kcm-kubeconfig' <<<"$kcm_exec_line"
kcm_unit="$(awk '/^write_private \/etc\/systemd\/system\/u7s-kcm.service/,/^EOF$/' "$INSTALL")"
kcm_unit_section="$(awk '/^\[Unit\]$/{u=1;next} /^\[/{u=0} u' <<<"$kcm_unit")"
assert_true "u7s-kcm.service sets StartLimitIntervalSec=0 in [Unit] (systemd ignores it in [Service]) -- KCM exits until the apiserver publishes extension-apiserver-authentication, and systemd's default 5 starts/10s would leave it failed for good" \
  grep -qx 'StartLimitIntervalSec=0' <<<"$kcm_unit_section"
assert_true "u7s-kcm.service runs at OOMScoreAdjust=-997 so the control plane outlives pods under node OOM (kubeadm static pods are node-critical)" \
  grep -qx 'OOMScoreAdjust=-997' <<<"$kcm_unit"
apiserver_unit="$(awk '/^write_private \/etc\/systemd\/system\/u7s-apiserver.service/,/^EOF$/' "$INSTALL")"
assert_true "u7s-apiserver.service (apiserver+scheduler) runs at OOMScoreAdjust=-997 so the control plane outlives pods under node OOM" \
  grep -qx 'OOMScoreAdjust=-997' <<<"$apiserver_unit"
assert_true "install waits for kube-system/extension-apiserver-authentication before restarting u7s-kcm.service, so KCM does not start into its fatal lookup failure" \
  grep -qF 'wait_for_authentication_configmap "$STATE_DIR/kubeconfig"' "$INSTALL"
cm_wait_line="$(grep -n '^wait_for_authentication_configmap "' "$INSTALL" | cut -d: -f1)"
cm_kcm_line="$(grep -n '^systemctl restart u7s-kcm.service' "$INSTALL" | cut -d: -f1)"
assert "the ConfigMap wait precedes the KCM restart (otherwise it guards nothing)" \
  "$([ -n "$cm_wait_line" ] && [ -n "$cm_kcm_line" ] && [ "$cm_wait_line" -lt "$cm_kcm_line" ] && echo 1 || echo 0)"
assert_false "u7s-kcm.service does not set --authentication-tolerate-lookup-failure: a KCM that silently skips delegated authn would serve /metrics unauthenticated-looking" \
  grep -qF -- '--authentication-tolerate-lookup-failure' <<<"$kcm_exec_line"
assert_false "u7s-kcm.service opens no extra anonymous paths: /metrics must stay RBAC-gated" \
  grep -qF -- '--authorization-always-allow-paths' <<<"$kcm_exec_line"

assert_true "KCM restarts when ca-bundle.pem changes (--root-ca-file is read once, so root succession would otherwise leave KCM publishing a stale kube-root-ca.crt)" \
  grep -qF 'PathChanged=$STATE_DIR/ca-bundle.pem' "$INSTALL"
assert_true "the CA-bundle path unit triggers a restart of u7s-kcm.service" \
  grep -qF 'ExecStart=/bin/systemctl restart u7s-kcm.service' "$INSTALL"

join_kc_body="$(sed -n '/^  cat > "\$STATE_DIR\/kubeconfig" <<EOF$/,/^EOF$/p' "$INSTALL" | sed '1d;$d')"
join_kc="$(STATE_DIR=/var/lib/u7s JOIN_SERVER=https://cp.example:6443 NODE_NAME=w1 bash -c "cat <<EOF
$join_kc_body
EOF")"
assert "a joined worker's kubeconfig carries no embedded -data: the kubelet could not see a re-issued client cert or CA" \
  "$(printf '%s' "$join_kc" | drain_grep -q -- '-data:' && echo 0 || echo 1)"
assert "a joined worker's kubeconfig names the CA, client cert and key files the join wrote" \
  "$(printf '%s' "$join_kc" | drain_grep -qF 'certificate-authority: /var/lib/u7s/ca.pem' && printf '%s' "$join_kc" | drain_grep -qF 'client-certificate: /var/lib/u7s/kubelet-client.crt' && printf '%s' "$join_kc" | drain_grep -qF 'client-key: /var/lib/u7s/kubelet-client.key' && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Without ExecReload=, systemd has no reload mechanism for a plain unit and
# 'systemctl reload u7s-apiserver' fails outright instead of delivering SIGHUP to the running
# apiserver, which is what re-applies /etc/u7s/manifests without a restart.
# ---------------------------------------------------------------------------
assert_true "u7s-apiserver.service declares ExecReload=/bin/kill -HUP \$MAINPID so 'systemctl reload u7s-apiserver' actually delivers SIGHUP instead of failing outright" \
  grep -qF 'ExecReload=/bin/kill -HUP \$MAINPID' "$INSTALL"

apiserver_exec_tmpl="$(grep -E '^ExecStart=.*u7s-apiserver ' "$INSTALL")"
render_apiserver_exec() {
  ALLOW_SERVICE_EXTERNAL_IPS="$1" BIN_DIR=/usr/local/bin IFACE_IP=10.0.0.1 bash -c "cat <<EOF
$apiserver_exec_tmpl
EOF"
}
assert_true "u7s-apiserver.service's ExecStart passes --deny-service-external-ips by default, so installed nodes reject new/changed Service externalIPs (CVE-2020-8554 traffic hijack)" \
  grep -qF -- ' --deny-service-external-ips' <<<"$(render_apiserver_exec 0)"
assert_false "--allow-service-external-ips omits --deny-service-external-ips: install.sh rewrites the unit on every run, so this is the only durable opt-out" \
  grep -qF -- '--deny-service-external-ips' <<<"$(render_apiserver_exec 1)"
assert_true "install.sh parses --allow-service-external-ips (an unknown flag would abort the install)" \
  grep -qF -- '--allow-service-external-ips) ALLOW_SERVICE_EXTERNAL_IPS=1' "$INSTALL"

# ---------------------------------------------------------------------------
# Consistency: every unit that reads a file u7s-apiserver's first run
# generates (kubeconfig, ca.crt, sa.key, ...) must wait on it the same way.
# Previously kubelet.service was missing this despite the script's own
# comment claiming the race applies uniformly to all three dependents.
# ---------------------------------------------------------------------------
requires_apiserver_count="$(grep -cE '^Requires=.*u7s-apiserver\.service' "$INSTALL")"
assert "both apiserver-dependent units (u7s-kcm, kubelet) declare Requires=u7s-apiserver.service, matching the script's own stated bootstrap-race reasoning -- u7s-scheduler is no longer a separate unit at all" \
  "$([ "$requires_apiserver_count" = "2" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Binary staging must fail loud on a non-executable match instead of
# silently installing it (e.g. a stray non-binary file that happens to share
# a required binary's name inside the tarball).
# ---------------------------------------------------------------------------
assert_true "tarball binary staging rejects a found-but-non-executable match instead of installing it" \
  grep -qF 'if [ ! -x "$found" ]; then' "$INSTALL"

# ---------------------------------------------------------------------------
# iface_filter() -- drives its regex from install.sh's OWN source at test
# time, not a hand-duplicated second copy. An earlier version of this test
# hardcoded the regex literal here; critical review proved that copy was
# decoupled from install.sh's real behavior -- reverting install.sh to the
# exact blacklist this whitelist replaced (docker0/veth*/cni*/br-*/virbr*/
# flannel*/cali*, via grep -Ev) only tripped 1 of 9 assertions (a brittle
# literal-string check), while the "matches physical / excludes virtual"
# assertions below stayed green because they were exercising THIS FILE's
# own untouched copy of the regex, not install.sh's. Extracting the pattern
# here closes that gap: these assertions now fail if install.sh's real
# regex regresses, not just if someone edits this file's copy out of sync.
#
# Physical-NIC names cover both systemd predictable naming (en*/wl*/ww*:
# eno1, ens33, enp0s3, enp2s0f1, enx<mac>, wlo1, wlp2s0, wlx<mac>, wwan0,
# wwp0s20u4i6) and the legacy eth0 kernel fallback -- checking our own 5-VM
# Ubuntu 26.04 Lima fleet (identical template) found it split 2/5 enp0s1 vs
# 3/5 eth0, so eth0 is a real, live case, not just a theoretical old-kernel
# one.
# ---------------------------------------------------------------------------
# `|| true`: grep legitimately exits non-zero if install.sh no longer has a
# line shaped like this at all (e.g. reverted to grep -Ev/-v, neither of
# which contain the literal substring "grep -E '") -- this must produce a
# clear FAIL below, not a silent script-wide abort under set -e/pipefail.
iface_regex_line="$(grep -m1 "grep -E '" "$INSTALL")" || true
IFACE_REGEX="${iface_regex_line#*grep -E \'}"
IFACE_REGEX="${IFACE_REGEX%%\'*}"
assert "install.sh's --iface whitelist regex was successfully extracted from its real source line (if this fails, the tests below are testing nothing -- a change to how/where the regex is written broke extraction)" \
  "$([ -n "$IFACE_REGEX" ] && echo 1 || echo 0)"

iface_filter() {
  grep -E "$IFACE_REGEX"
}

PHYSICAL_NAMES="eno1
ens33
enp0s3
enp2s0f1
enx78e7d1ea46da
wlo1
wlp2s0
wlx0013eff01234
wwan0
wwp0s20u4i6
eth0
eth1
enp0s1"

VIRTUAL_NAMES="lo
docker0
veth9cbe0b5c
cni0
br-abcdef123456
virbr0
flannel.1
cali1234abcd
kube-ipvs0
tun0
tailscale0"

# `|| true` on each: iface_filter (grep) legitimately exits non-zero when it
# finds zero matches (the whole point of the "leaked" case below), and that
# would otherwise trip this script's own `set -e`/pipefail before the
# assertion even runs.
matched="$(printf '%s\n' "$PHYSICAL_NAMES" | iface_filter | wc -l | tr -d ' ')" || true
expected="$(printf '%s\n' "$PHYSICAL_NAMES" | wc -l | tr -d ' ')"
assert "default --iface whitelist matches every real physical-NIC naming variant (systemd predictable en*/wl*/ww* plus the eth0 legacy fallback observed live on our own Lima fleet)" \
  "$([ "$matched" = "$expected" ] && echo 1 || echo 0)"

leaked="$(printf '%s\n' "$VIRTUAL_NAMES" | iface_filter | wc -l | tr -d ' ')" || true
assert "default --iface whitelist excludes every virtual/container-runtime/VPN interface (docker0, veth*, cni*, br-*, virbr*, flannel*, cali*, tun*, tailscale*) -- picking one of these as the cluster-traffic interface would be wrong" \
  "$([ "$leaked" = "0" ] && echo 1 || echo 0)"

assert_false "(regression guard) install.sh's default --iface detection uses no negated blacklist (grep -Ev / grep -v) to exclude virtual interfaces -- BOTH prior designs (the naive 'exclude only lo' and the docker0/veth*/cni*/... list) were negated blacklists; a positive whitelist (plain grep -E, asserted above) is what actually closes the class of bug critical review found, so reintroducing either shape must fail this suite" \
  grep -qE 'grep -Ev|grep -v' "$INSTALL"

# ---------------------------------------------------------------------------
# Regression guard: the CRI-O/CNI-plugins gap found running install.sh end to
# end for the first time against a genuinely fresh box. CRI-O's apt package
# only Recommends (does not Depend on) a CNI-plugins package, and Ubuntu
# cloud-image apt defaults disable installing recommends -- so without an
# explicit install, CRI-O validates its bridge CNI config against a plugin
# directory (/opt/cni/bin/) containing zero actual plugin binaries, and every
# node sits NotReady forever ("failed to find plugin \"bridge\""). This never
# showed up in review because it only reproduces on a box that never had
# recommends installed by anything else first -- a full VM run is what caught
# it, and this assertion is what stops a silent revert from reintroducing it
# without another full VM run to catch it again.
# ---------------------------------------------------------------------------
assert_true "install.sh installs the CNI plugins CRI-O's bridge config and flannel's chain reference (bridge host-local loopback portmap) into /opt/cni/bin from the tarball, or nodes sit NotReady with 'failed to find plugin'" \
  grep -qF 'BIN_DIR=/opt/cni/bin stage_binaries $CNI_PLUGINS' "$INSTALL"
assert_true "the shared CNI_PLUGINS list (read by the tarball builders) is exactly bridge host-local loopback portmap" \
  grep -qxF 'CNI_PLUGINS="bridge host-local loopback portmap"' "$INSTALL"
assert_true "kubectl is staged from the tarball into /usr/local/bin (on PATH, unconditionally for control-plane and worker): install.sh and operators call it unqualified, and /opt/u7s/bin is not on PATH" \
  grep -qxF 'BIN_DIR=/usr/local/bin stage_binaries $K8S_CLIENT_BINARIES' "$INSTALL"
assert_true "the shared K8S_CLIENT_BINARIES list (read by the tarball builders) is exactly kubectl" \
  grep -qxF 'K8S_CLIENT_BINARIES="kubectl"' "$INSTALL"
assert_false "install.sh adds no pkgs.k8s.io apt repo or key: its signing key expires and the tarball already carries verified kubectl and CNI plugins" \
  grep -qE 'pkgs\.k8s\.io|signed-by=[^ ]*kubernetes|apt-get install -y kubectl' "$INSTALL"

# Behavioural: run the real stage_binaries against a tarball-shaped tree.
STAGE_WORK="$(mktemp -d)"
mkdir -p "$STAGE_WORK/stage/cni-plugins" "$STAGE_WORK/cni"
for f in bridge host-local loopback portmap; do
  printf '#!/bin/sh\n' > "$STAGE_WORK/stage/cni-plugins/$f"
  chmod 0755 "$STAGE_WORK/stage/cni-plugins/$f"
done
{
  echo 'set -euo pipefail'
  awk '/^stage_binaries\(\) \{/,/^\}/' "$INSTALL"
  echo 'STAGE_DIR="$1"; BIN_DIR="$2" stage_binaries bridge host-local loopback portmap'
} > "$STAGE_WORK/run.sh"
bash "$STAGE_WORK/run.sh" "$STAGE_WORK/stage" "$STAGE_WORK/cni"
modes_ok=1
for f in bridge host-local loopback portmap; do
  [ -x "$STAGE_WORK/cni/$f" ] || modes_ok=0
  [ "$(stat -c %a "$STAGE_WORK/cni/$f" 2>/dev/null || stat -f %Lp "$STAGE_WORK/cni/$f")" = 755 ] || modes_ok=0
done
assert "CNI plugins found in the tarball's cni-plugins/ directory land in the target dir mode 0755 (kubelet/CRI-O execute them as root; a non-executable plugin means NotReady nodes)" "$modes_ok"
rm "$STAGE_WORK/stage/cni-plugins/portmap" "$STAGE_WORK/cni/portmap"
missing_status=0
bash "$STAGE_WORK/run.sh" "$STAGE_WORK/stage" "$STAGE_WORK/cni" >/dev/null 2>&1 || missing_status=$?
assert "a tarball missing a required CNI plugin aborts the install instead of leaving the node NotReady later" \
  "$([ "$missing_status" -ne 0 ] && echo 1 || echo 0)"
rm -rf "$STAGE_WORK"

# ---------------------------------------------------------------------------
# Regression guard: apiserver-to-kubelet proxy (kubectl logs/exec) BadGateway
# on a host-level single-box install. Root cause had two independent halves,
# each with its own live-VM-confirmed failure mode -- both assertions below
# must hold or the specific symptom that was fixed comes back:
#   1. kubelet's default self-signed serving cert on :10250 is untrusted by
#      the apiserver's kubelet-client (pinned to the cluster CA), surfacing
#      as a TLS "unknown CA" alert wrapped in reqwest's opaque "error sending
#      request" -- confirmed via `curl -v https://<node-ip>:10250/`.
#   2. even with a trusted serving cert, kubelet has no clientCAFile to
#      authenticate the apiserver's own client cert against, so it treats
#      the (now-TLS-trusted) request as anonymous and 401s it -- confirmed
#      via a direct unauthenticated curl to kubelet's /containerLogs.
# ---------------------------------------------------------------------------
assert_false "install.sh mints no self-signed-by-script kubelet serving cert: a 10-year file nothing renews outlives the 1-year cluster certs and breaks kubectl logs/exec on expiry" \
  grep -qE 'days 3650|kubelet-serving\.(crt|key)' <(grep -v '^ *#' "$INSTALL" | grep -v 'rm -f')

assert_true "the KCM unit sets --cluster-signing-duration explicitly so kubelet serving and client cert lifetimes are a decision, not upstream's default" \
  grep -qF -- '--cluster-signing-duration=8760h' "$INSTALL"

assert_true "the KCM unit signs with the intermediate (single-certificate PEM + its key), not the root: the root key signs only intermediates and KCM refuses a signing cert file holding more than one certificate" \
  grep -qF -- '--cluster-signing-cert-file=$STATE_DIR/intermediate-cert.pem --cluster-signing-key-file=$STATE_DIR/intermediate.key' "$INSTALL"
assert_false "no KCM flag points the signing key at the root ca.key" \
  grep -qE -- '--cluster-signing-key-file=\$STATE_DIR/ca\.key' "$INSTALL"
assert_true "install.sh waits for the intermediate files the KCM unit reads before starting it" \
  grep -qE 'for f in ca\.crt ca\.key intermediate-cert\.pem intermediate\.key ' "$INSTALL"

assert_true "kubelet-config.yaml sets authentication.x509.clientCAFile to the CA bundle (apiserver-published ca-bundle.pem on the control plane, joined ca.pem on a worker; kubelet live-reloads it), so kubelet can authenticate apiserver's client cert instead of treating proxied requests as anonymous" \
  bash -c 'grep -qF "clientCAFile: \$client_ca" "$1" && grep -qF "local client_ca=\"\$STATE_DIR/ca-bundle.pem\"" "$1" && grep -qF "client_ca=\"\$STATE_DIR/ca.pem\"" "$1"' _ "$INSTALL"

# ---------------------------------------------------------------------------
# Regression guard: install.sh's own documented reset procedure ("stop the
# u7s services, rm -rf $STATE_DIR, and re-run install.sh", below) is only
# true if everything kubelet caches actually lives under $STATE_DIR. kubelet
# has no certDir/certDirectory KubeletConfiguration yaml field (upstream:
# staging/src/k8s.io/kubelet/config/v1beta1/types.go's TLSCertFile doc
# comment names --cert-dir as a CLI flag, not a config key, and no such
# field exists anywhere on the struct) -- an earlier fix set certDir in
# kubelet-config.yaml, which kubelet silently ignored with no warning,
# leaving it on its compiled-in default (/var/lib/kubelet/pki). That default
# survives `rm -rf $STATE_DIR` untouched: a reset that regenerates the CA
# then leaves kubelet presenting a rotated client cert signed by the deleted
# CA, an infinite UnknownIssuer reconnect loop with no node ever registering
# (reproduced live on a fresh-VM reset). This is a source grep against
# install.sh's literal ExecStart line, not a rendered/executed check, so it
# cannot prove kubelet actually reads the flag at runtime -- but it does
# catch a reverted-to-yaml regression (the exact failure mode above) with no
# live VM required. Both kubelet.service blocks (worker-mode join/upgrade and
# control-plane single-node bootstrap) render this ExecStart line, so each
# block is extracted and checked in isolation below -- a file-wide `grep -c`
# count would stay unchanged (and so keep passing) if the flag were deleted
# from one block while an unrelated second copy (e.g. a comment) were added
# anywhere else in the file, which is not the invariant this test exists to
# guard.
# ---------------------------------------------------------------------------
kubelet_service_block() {
  # Extracts the Nth (1-indexed, $2) `write_private .../kubelet.service <<EOF` ...
  # `EOF` heredoc body from install.sh ($1). Both blocks share the identical
  # header line, so awk's range operator alone can't tell them apart -- a
  # counter picks out the one at index $2.
  local install_script="$1" index="$2"
  awk -v want="$index" '
    /^[[:space:]]*write_private \/etc\/systemd\/system\/kubelet\.service <<EOF$/ { n++ }
    n == want { print; if (/^EOF$/) exit }
  ' "$install_script"
}

kubelet_worker_block="$(kubelet_service_block "$INSTALL" 1)"
kubelet_cp_block="$(kubelet_service_block "$INSTALL" 2)"

# `|| true`: grep -c exits 1 on zero matches, which under this file's
# `set -euo pipefail` would abort the whole suite right here instead of
# failing this one assertion -- a count of 0 is itself a real failure mode
# the -eq 1 check below must catch.
kubelet_worker_cert_dir_count="$(printf '%s\n' "$kubelet_worker_block" | grep -cF -- '--cert-dir=$STATE_DIR/kubelet/pki' || true)"
assert "kubelet's worker-mode ExecStart must carry --cert-dir=\$STATE_DIR/kubelet/pki exactly once -- a file-wide count check doesn't catch someone deleting this from the worker-mode block while duplicating the flag elsewhere in install.sh" \
  "$([ "$kubelet_worker_cert_dir_count" -eq 1 ] && echo 1 || echo 0)"

kubelet_cp_cert_dir_count="$(printf '%s\n' "$kubelet_cp_block" | grep -cF -- '--cert-dir=$STATE_DIR/kubelet/pki' || true)"
assert "kubelet's control-plane-mode ExecStart must carry --cert-dir=\$STATE_DIR/kubelet/pki exactly once -- a file-wide count check doesn't catch someone deleting this from the control-plane-mode block while duplicating the flag elsewhere in install.sh" \
  "$([ "$kubelet_cp_cert_dir_count" -eq 1 ] && echo 1 || echo 0)"

assert_false "kubelet-config.yaml must not set a certDir key -- kubelet has no such KubeletConfiguration field and silently ignores it, so leaving it there would misleadingly suggest the reset-path fix lives in the yaml rather than the ExecStart CLI flag" \
  grep -qF 'certDir:' "$INSTALL"

# ---------------------------------------------------------------------------
# Tarball sourcing: --tarball (local path) / --tarball-url / the URL baked in
# at release time. A script piped into `bash` cannot discover the URL it came
# from, so the published copy carries it as a literal that
# .github/workflows/release-tarball.yaml substitutes in -- these assertions
# pin the two halves of that contract together.
# ---------------------------------------------------------------------------

# The single most damaging way this can regress: someone commits a real URL
# here. Every git checkout would then silently fetch and install THAT
# release's binaries instead of failing loud, and `curl | bash` users of a
# later release would get a script pinned to an older one. This literal is
# also the exact anchor the release workflow's sed matches on, so renaming
# the variable breaks publishing -- caught here at commit time rather than
# mid-release.
assert_true "DEFAULT_TARBALL_URL is empty in the repo copy, so a checkout fails loud instead of silently installing whichever release a committed URL pointed at (and the release workflow's sed anchor still matches)" \
  grep -qxF 'DEFAULT_TARBALL_URL=""' "$INSTALL"

# Asserted on the message, not just a non-zero exit: this check has to run
# BEFORE the root gate, or a non-root operator gets "must be run as root",
# fixes that, and only then learns their flags conflict. Exit-code-only would
# pass either way and so could not fail when that ordering regresses.
conflict_out="$(bash "$INSTALL" --tarball /x --tarball-url http://y 2>&1 || true)"
conflict_ok=0
printf '%s' "$conflict_out" | drain_grep -q 'mutually exclusive' && conflict_ok=1
assert "passing both --tarball and --tarball-url is rejected by name before the root check, so the operator learns their flags conflict on the first run rather than after re-running under sudo" \
  "$conflict_ok"

# A local path the operator already has must never trigger a download, even
# on a released copy where DEFAULT_TARBALL_URL is always non-empty (so an
# unguarded fetch would run on every install).
assert_true "--tarball short-circuits the download entirely, rather than fetching the baked URL and discarding it" \
  grep -qF 'if [ -z "$TARBALL" ] && [ -z "$TARBALL_DIR" ]; then' "$INSTALL"

# Ordering guard. The download used to sit next to `tar -xzf`, well after apt
# had installed and started CRI-O -- so a 404 (the expected state until a
# non-prerelease release exists) left the host half-configured. Fetching
# first means a bad URL leaves it untouched.
fetch_line="$(grep -n 'fetch_tarball "$TARBALL_URL"' "$INSTALL" | cut -d: -f1)"
apt_line="$(grep -n '^apt_get update -qq' "$INSTALL" | head -n1 | cut -d: -f1)"
assert "the tarball is downloaded before apt installs anything, so an unreachable or wrong URL aborts with the host untouched instead of half-configured with CRI-O running" \
  "$([ -n "$fetch_line" ] && [ -n "$apt_line" ] && [ "$fetch_line" -lt "$apt_line" ] && echo 1 || echo 0)"

# --tarball-dir: CI hands install.sh the build job's binaries as an unpacked
# tree instead of paying a second cargo build to pack them into a tarball.
# The tree is the caller's: staging must read it in place and the EXIT trap
# must never delete it, or a re-run (or the caller's own cleanup) loses it.
dir_conflict_out="$(bash "$INSTALL" --tarball-dir /x --tarball /y 2>&1 || true)"
dir_conflict_url_out="$(bash "$INSTALL" --tarball-dir /x --tarball-url http://y 2>&1 || true)"
dir_conflict_ok=0
if [[ "$dir_conflict_out" == *"mutually exclusive"* && "$dir_conflict_url_out" == *"mutually exclusive"* ]]; then
  dir_conflict_ok=1
fi
assert "--tarball-dir combined with --tarball or --tarball-url is rejected by name before the root check, so two payload sources never silently pick one" \
  "$dir_conflict_ok"

TD_WORK="$(mktemp -d)"
mkdir -p "$TD_WORK/tree/sub" "$TD_WORK/bin"
printf '#!/bin/sh\n' > "$TD_WORK/tree/sub/kubelet"
chmod 0755 "$TD_WORK/tree/sub/kubelet"
{
  echo 'set -euo pipefail'
  awk '/^mktemp_disk_dir\(\) \{/,/^\}/' "$INSTALL"
  awk '/^stage_binaries\(\) \{/,/^\}/' "$INSTALL"
  echo 'TARBALL=""; DOWNLOAD_DIR=""; TARBALL_DIR="$1"; BIN_DIR="$2"'
  awk '/^if \[ -n "\$TARBALL_DIR" \]; then$/,/^fi$/' "$INSTALL"
  echo 'stage_binaries kubelet'
  echo 'echo "STAGE_DIR=$STAGE_DIR"'
} > "$TD_WORK/run.sh"
td_out="$(bash "$TD_WORK/run.sh" "$TD_WORK/tree" "$TD_WORK/bin" 2>&1)" || td_out="FAILED: $td_out"
assert "--tarball-dir stages binaries from the unpacked tree in place (no extraction into a scratch dir)" \
  "$([ -x "$TD_WORK/bin/kubelet" ] && printf '%s' "$td_out" | drain_grep -qxF "STAGE_DIR=$TD_WORK/tree" && echo 1 || echo 0)"
assert "--tarball-dir leaves the caller's tree intact on exit: the EXIT trap removes only install-owned scratch dirs" \
  "$([ -x "$TD_WORK/tree/sub/kubelet" ] && echo 1 || echo 0)"
rm -rf "$TD_WORK"

# ---------------------------------------------------------------------------
# Regression guard: KCM disabled node-ipam-controller with no
# --cluster-cidr, so Node.spec.podCIDR was never allocated and every node's
# CRI-O bridge plugin picked the same uncoordinated default subnet -- a
# cross-node ClusterIP Service was unreachable. Confirmed live on two Lima
# VMs; this is what stops a silent revert from reintroducing that without
# another full 2-node VM run to catch it again.
# ---------------------------------------------------------------------------
assert_false "(regression guard) node-ipam-controller is not in u7s-kcm.service's --controllers disable-list -- disabling it (with no --cluster-cidr) is exactly what left Node.spec.podCIDR unallocated and broke cross-node Service routing" \
  grep -qF -- '-node-ipam-controller' "$INSTALL"

assert_true "u7s-kcm.service enables the off-by-default bootstrap-signer and token-cleaner controllers -- without them expired join tokens are never deleted and cluster-info is never signed" \
  grep -qF -- '--controllers=*,bootstrap-signer-controller,token-cleaner-controller,' "$INSTALL"

assert_true "u7s-kcm.service's ExecStart allocates per-node pod CIDRs (--allocate-node-cidrs=true --cluster-cidr=...), which node-ipam-controller needs to stamp Node.spec.podCIDR at all" \
  grep -qF -- '--allocate-node-cidrs=true --cluster-cidr=$POD_CLUSTER_CIDR' "$INSTALL"

# ---------------------------------------------------------------------------
# Regression guard: the other half -- fixing IPAM allocation alone
# does not fix cross-node routing, since CRI-O's stock bridge plugin never
# consumes Node.spec.podCIDR for cross-node routing at all. Flannel is the
# actual CNI closing that gap; losing this deployment (or the
# crio-bridge-disable pairing below) silently reintroduces the original
# unreachable-cross-node-Service symptom even with podCIDR correctly
# allocated. Flannel's DaemonSet moved from an install.sh heredoc to
# manifests/flannel.yaml -- assert both halves: install.sh no
# longer embeds it, and the vendored file still deploys it.
# ---------------------------------------------------------------------------
assert_false "(regression guard) install.sh no longer embeds Flannel's DaemonSet as an inline heredoc -- it now lives in manifests/flannel.yaml, applied via the well-known-manifest-folder mechanism" \
  grep -qF 'name: kube-flannel-ds' "$INSTALL"

assert_true "manifests/flannel.yaml exists -- the vendored source-of-truth Flannel's DaemonSet moved into" \
  test -f "$FLANNEL_MANIFEST"

assert_true "manifests/flannel.yaml deploys Flannel's DaemonSet (kube-flannel-ds) as the real CNI, not just relying on CRI-O's default bridge plugin" \
  grep -qF 'name: kube-flannel-ds' "$FLANNEL_MANIFEST"

assert_true "manifests/flannel.yaml's --iface is a __IFACE__ placeholder scripts/install.sh substitutes at install time, not a value hardcoded to whichever node it was vendored from" \
  grep -qF -- '--iface=__IFACE__' "$FLANNEL_MANIFEST"

assert_true "manifests/flannel.yaml's net-conf.json Network is a __POD_CLUSTER_CIDR_IPV4__ placeholder scripts/install.sh substitutes, so it can never drift from kube-controller-manager's own --cluster-cidr" \
  grep -qF '"Network": "__POD_CLUSTER_CIDR_IPV4__"' "$FLANNEL_MANIFEST"

assert_false "manifests/flannel.yaml pulls no image from ghcr.io -- ghcr.io has no AAAA record, so an IPv6-only node could never pull flannel and would never get pod networking" \
  grep -qE 'image: ghcr\.io/' "$FLANNEL_MANIFEST"

assert_true "every manifests/flannel.yaml image is docker.io/flannel/* pinned by sha256 digest -- docker.io is IPv6-reachable and a digest pin keeps the pulled bytes the verified ones even if a tag is re-pushed" \
  test "$(grep -cE '^[[:space:]]+image: docker\.io/flannel/[a-z-]+:[^@ ]+@sha256:[0-9a-f]{64}$' "$FLANNEL_MANIFEST")" = "$(grep -c '^[[:space:]]*image:' "$FLANNEL_MANIFEST")"

assert_true "install.sh disables CRI-O's own default bridge CNI conflist(s) once Flannel supplies the real one -- CRI-O picks whichever CNI config file sorts first alphabetically, so leaving 10-crio-bridge.conflist active would silently keep winning over Flannel's 10-flannel.conflist" \
  grep -qF 'mv "$CNI_DIR/$f" "$CNI_DIR/$f.disabled"' "$INSTALL"

# ---------------------------------------------------------------------------
# Regression guard: Flannel's vxlan backend hard-fails at startup ("Failed to
# check br_netfilter: stat /proc/sys/net/bridge/bridge-nf-call-iptables: no
# such file or directory") on a fresh Ubuntu cloud image, which does not load
# br_netfilter by default -- confirmed live. Losing this would leave every
# Flannel pod crash-looping on any host that has not already loaded the
# module some other way.
# ---------------------------------------------------------------------------
assert_true "install.sh loads br_netfilter, a hard prerequisite for Flannel's vxlan backend that a fresh Ubuntu cloud image doesn't enable by default" \
  grep -qF 'modprobe br_netfilter' "$INSTALL"

assert_true "br_netfilter is persisted via modules-load.d so it survives a reboot, not just the install run" \
  grep -qF '/etc/modules-load.d/u7s-br-netfilter.conf' "$INSTALL"

# ---------------------------------------------------------------------------
# Regression guard: kube-proxy's iptables-mode Service NAT (u7s's default,
# manifests/kube-proxy.yaml) relies on br_netfilter's
# net.bridge.bridge-nf-call-iptables{,6}=1 sysctls being set -- without them,
# frames bridged purely at L2 between two pods on the same node's CNI bridge
# never traverse netfilter, so the DNAT rule mapping a ClusterIP to its
# backend pod is never applied and same-node Service traffic silently times
# out (confirmed live: a kube-dns ClusterIP DNS query). This
# extracts and actually runs the real modprobe/sysctl-file-write statements
# (not a hand-copy or a grep for a literal), with modprobe/sysctl themselves
# stubbed out (no root, no real kernel module needed) and the /etc paths
# redirected into a temp dir, so a future edit that drops the module load or
# either sysctl fails here instead of only on a live VM running a real
# workload against a Service.
# ---------------------------------------------------------------------------
br_netfilter_runner() {
  local install_script="$1" runner="$2" workdir="$3" svc6="${4:-}" pod6="${5:-}"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo "SERVICE_CIDR_IPV6='$svc6'; POD_CLUSTER_CIDR_IPV6='$pod6'"
    echo "modprobe() { echo \"\$*\" >> \"$workdir/modprobe.log\"; }"
    echo 'sysctl() { :; }'
    awk '/^modprobe br_netfilter$/,/^sysctl --system >\/dev\/null$/' "$install_script" \
      | sed "s#/etc/modules-load.d#$workdir/modules-load.d#; s#/etc/sysctl.d#$workdir/sysctl.d#"
  } > "$runner"
}

BR_NETFILTER_WORK="$(mktemp -d)"
mkdir -p "$BR_NETFILTER_WORK/modules-load.d" "$BR_NETFILTER_WORK/sysctl.d"
BR_NETFILTER_RUNNER="$BR_NETFILTER_WORK/br-netfilter.sh"
br_netfilter_runner "$INSTALL" "$BR_NETFILTER_RUNNER" "$BR_NETFILTER_WORK"
bash "$BR_NETFILTER_RUNNER"

assert_true "install.sh's kernel-module step actually invokes modprobe with br_netfilter (not just mentions it in a comment)" \
  grep -qF 'br_netfilter' "$BR_NETFILTER_WORK/modprobe.log"

BR_NETFILTER_SYSCTL_CONF="$BR_NETFILTER_WORK/sysctl.d/u7s-br-netfilter.conf"
assert_true "the sysctl.d config install.sh writes sets net.bridge.bridge-nf-call-iptables=1, which kube-proxy's iptables NAT relies on to see bridged same-node pod-to-pod traffic at all -- missing this breaks Service-to-pod traffic silently, only noticed when a workload actually uses a Service" \
  grep -qxF 'net.bridge.bridge-nf-call-iptables = 1' "$BR_NETFILTER_SYSCTL_CONF"
assert_true "the sysctl.d config install.sh writes also sets the ip6tables counterpart, so IPv6 Service traffic gets the same bridged-netfilter treatment as IPv4" \
  grep -qxF 'net.bridge.bridge-nf-call-ip6tables = 1' "$BR_NETFILTER_SYSCTL_CONF"
assert_false "a single-stack IPv4 install writes no IPv6 forwarding sysctl (its sysctl output stays unchanged)" \
  test -e "$BR_NETFILTER_WORK/sysctl.d/u7s-ipv6-forwarding.conf"
rm -rf "$BR_NETFILTER_WORK"
BR_NETFILTER_WORK="$(mktemp -d)"
mkdir -p "$BR_NETFILTER_WORK/modules-load.d" "$BR_NETFILTER_WORK/sysctl.d"
br_netfilter_runner "$INSTALL" "$BR_NETFILTER_WORK/r.sh" "$BR_NETFILTER_WORK" 'fd00:96::/108' 'fd00:244::/56'
bash "$BR_NETFILTER_WORK/r.sh"
assert_true "a dual-stack install enables net.ipv6.conf.all.forwarding: without it the node drops routed IPv6 pod/Service packets" \
  grep -qxF 'net.ipv6.conf.all.forwarding = 1' "$BR_NETFILTER_WORK/sysctl.d/u7s-ipv6-forwarding.conf"
assert_true "every node writes net.ipv4.ip_forward=1 to sysctl.d: relying on the CNI bridge plugin leaves a node that has not yet run a pod sandbox (or uses another CNI) unable to route pod traffic" \
  grep -qxF 'net.ipv4.ip_forward = 1' "$BR_NETFILTER_WORK/sysctl.d/u7s-ip-forward.conf"
rm -rf "$BR_NETFILTER_WORK"

# A joining worker never sees --cluster-cidr; it learns the families from its
# own Node's spec.podCIDRs. Runs the real function with sysctl stubbed.
worker_ipv6_forwarding_run() {
  local workdir="$1" node_json="$2"
  {
    echo 'set -euo pipefail'
    echo 'sysctl() { echo "$*" >> "'"$workdir"'/sysctl.log"; }'
    awk '/^worker_enable_ipv6_forwarding\(\) \{$/,/^\}$/' "$INSTALL" | sed "s#/etc/sysctl.d#$workdir/sysctl.d#g"
    echo "worker_enable_ipv6_forwarding '$node_json'"
  } > "$workdir/r.sh"
  bash "$workdir/r.sh"
}
WORKER_V6_WORK="$(mktemp -d)"
mkdir -p "$WORKER_V6_WORK/sysctl.d"
worker_ipv6_forwarding_run "$WORKER_V6_WORK" '{"spec":{"podCIDRs":["10.244.1.0/24"]}}'
assert_false "a worker in a single-stack IPv4 cluster writes no IPv6 forwarding sysctl and reloads nothing (its sysctl state stays unchanged)" \
  test -e "$WORKER_V6_WORK/sysctl.d/u7s-ipv6-forwarding.conf" -o -e "$WORKER_V6_WORK/sysctl.log"
worker_ipv6_forwarding_run "$WORKER_V6_WORK" '{"spec":{"podCIDRs":["10.244.1.0/24","fd00:244:0:1::/64"]}}'
assert_true "a worker whose Node carries an IPv6 podCIDR writes net.ipv6.conf.all.forwarding=1: without it its pods get no routed IPv6" \
  grep -qxF 'net.ipv6.conf.all.forwarding = 1' "$WORKER_V6_WORK/sysctl.d/u7s-ipv6-forwarding.conf"
assert_true "the worker applies the new sysctl immediately (sysctl --system), not only at next boot" \
  grep -qxF -- '--system' "$WORKER_V6_WORK/sysctl.log"
rm -rf "$WORKER_V6_WORK"

# ---------------------------------------------------------------------------
# Regression guard: 'systemctl enable --now UNIT' is enable+
# start; start on an already-active unit is a no-op, so a re-run of
# install.sh staged new binaries into place but the running process never
# re-exec'd against them -- an "upgrade" that silently kept the old binary
# running until a manual restart or reboot.
# ---------------------------------------------------------------------------
assert_false "(regression guard) install.sh no longer uses 'systemctl enable --now', which silently no-ops a re-run against an already-active unit instead of restarting it onto the newly staged binary" \
  grep -qF 'enable --now' "$INSTALL"

assert_true "the apiserver restart step fails loud with a systemctl status/journalctl pointer on failure, instead of a bare set -e trace" \
  grep -qF 'error: failed to restart u7s-apiserver.service (check: systemctl status u7s-apiserver, journalctl -u u7s-apiserver)' "$INSTALL"

# ---------------------------------------------------------------------------
# Production defaults to the embedded scheduler instead of a standalone
# u7s-scheduler.service. The double-preemption risk (embedded + standalone
# both running against the same cluster keep independent, uncoordinated
# preemption dedup state) means this is not just a process-count cleanup --
# a fresh install must never provision the standalone unit at all, and an
# in-place upgrade of a host that has one from before this change must have
# it stopped and removed, not left running alongside the newly embedded
# scheduler.
# ---------------------------------------------------------------------------
assert_true "u7s-apiserver.service's ExecStart passes --embedded-scheduler true -- production now schedules inside this process instead of relying on a separate u7s-scheduler binary" \
  grep -qF -- '--embedded-scheduler true' "$INSTALL"

assert_true "u7s-apiserver.service's ExecStart passes --local-node-name \$NODE_NAME -- without it the single-node kubelet's serving CSR (IP SAN == apiserver address) stays Pending and kubectl logs/exec fail" \
  grep -qF -- '--local-node-name $NODE_NAME' "$INSTALL"

line_of() { grep -nF -- "$1" "$INSTALL" | head -1 | cut -d: -f1; }
node_name_defaulted_before_unit_written() {
  local dflt unit
  dflt="$(line_of 'NODE_NAME="$(normalize_node_name "$(hostname)")"')"
  unit="$(line_of '--local-node-name $NODE_NAME')"
  [ -n "$dflt" ] && [ -n "$unit" ] && [ "$dflt" -lt "$unit" ]
}
assert_true "NODE_NAME is defaulted from the hostname before the apiserver unit is written -- an empty --local-node-name would silently disable the single-node serving-CSR exemption" \
  node_name_defaulted_before_unit_written

assert_true "install.sh refuses an empty NODE_NAME after defaulting -- the apiserver must never be started with a blank --local-node-name" \
  grep -qF -- 'refusing to continue: empty node name' "$INSTALL"

assert_false "(regression guard) install.sh no longer writes a u7s-scheduler.service unit file -- running the embedded scheduler AND a standalone u7s-scheduler against the same cluster risks double-preemption, so a fresh install must not provision the standalone unit at all" \
  grep -qF 'write_private /etc/systemd/system/u7s-scheduler.service' "$INSTALL"

assert_false "(regression guard) install.sh no longer enables the standalone u7s-scheduler.service" \
  grep -qF 'systemctl enable u7s-scheduler.service' "$INSTALL"

assert_false "(regression guard) install.sh no longer restarts the standalone u7s-scheduler.service" \
  grep -qF 'systemctl restart u7s-scheduler.service' "$INSTALL"

# Upgrade-path cleanup: extracted verbatim from install.sh's own source (same
# "exercise the real logic" approach as the other extractions in this file).
# SCHEDULER_UNIT_FILE is a variable in install.sh specifically so this test
# can point it at a scratch path instead of the real /etc/systemd/system,
# and systemctl is shimmed via PATH so the real command is never invoked.
write_scheduler_retirement_runner() {
  local install_script="$1" runner="$2"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo 'SCHEDULER_UNIT_FILE="$1"'
    awk '/^if \[ -f "\$SCHEDULER_UNIT_FILE" \]; then$/,/^fi$/' "$install_script"
  } > "$runner"
}

SCHED_WORK="$(mktemp -d)"
# Replaces the earlier EXIT traps above (only the latest fires), so it must
# still cover every dir those relied on cleaning up.
trap 'rm -rf "$DETECT_WORK" "$WORKER_MODE_WORK" "$MANIFEST_WORK" "$PERSIST_WORK" "$SCHED_WORK"' EXIT
SCHED_RUNNER="$SCHED_WORK/retire-scheduler.sh"
write_scheduler_retirement_runner "$INSTALL" "$SCHED_RUNNER"

SCHED_FAKE_BIN="$SCHED_WORK/fakebin"
mkdir -p "$SCHED_FAKE_BIN"
SCHED_SYSTEMCTL_LOG="$SCHED_WORK/systemctl.log"
: > "$SCHED_SYSTEMCTL_LOG"
cat > "$SCHED_FAKE_BIN/systemctl" <<EOF
#!/usr/bin/env bash
echo "\$*" >> "$SCHED_SYSTEMCTL_LOG"
exit 0
EOF
chmod +x "$SCHED_FAKE_BIN/systemctl"

# Case 1: the realistic accidental-double-run scenario -- a host installed
# before this change has u7s-scheduler.service on disk.
# Re-running install.sh (an in-place upgrade) must stop, disable, and remove
# it, and reload systemd, so the standalone scheduler cannot still be active
# once the apiserver restarts into embedded mode.
sched_existing="$SCHED_WORK/existing/u7s-scheduler.service"
mkdir -p "$(dirname "$sched_existing")"
echo '[Unit]' > "$sched_existing"
sched_out="$(PATH="$SCHED_FAKE_BIN:$PATH" bash "$SCHED_RUNNER" "$sched_existing" 2>&1)"
assert_false "an upgrade of a host with a pre-existing u7s-scheduler.service removes the unit file, so it cannot linger and run alongside the newly embedded scheduler" \
  test -f "$sched_existing"
assert "an upgrade with a pre-existing u7s-scheduler.service stops it via systemctl before removing it, closing the window where both the old standalone and new embedded scheduler could be active at once" \
  "$(grep -qF 'stop u7s-scheduler.service' "$SCHED_SYSTEMCTL_LOG" && echo 1 || echo 0)"
assert "an upgrade with a pre-existing u7s-scheduler.service disables it via systemctl, so it cannot come back on the next reboot" \
  "$(grep -qF 'disable u7s-scheduler.service' "$SCHED_SYSTEMCTL_LOG" && echo 1 || echo 0)"
assert "an upgrade with a pre-existing u7s-scheduler.service reloads the systemd unit cache after removing the unit file" \
  "$(grep -qF 'daemon-reload' "$SCHED_SYSTEMCTL_LOG" && echo 1 || echo 0)"
assert "the retirement step tells the operator why -- scheduling moved into the embedded apiserver task" \
  "$(printf '%s' "$sched_out" | drain_grep -qi 'retiring' && echo 1 || echo 0)"

# Case 2: a genuinely fresh install (no prior u7s-scheduler.service on disk)
# must be a silent no-op -- no systemctl calls, no "retiring" message. A
# false positive here would print a confusing message about retiring
# something that was never installed.
: > "$SCHED_SYSTEMCTL_LOG"
sched_fresh_missing="$SCHED_WORK/fresh/u7s-scheduler.service"
fresh_sched_out="$(PATH="$SCHED_FAKE_BIN:$PATH" bash "$SCHED_RUNNER" "$sched_fresh_missing" 2>&1)"
assert "a fresh install (no pre-existing u7s-scheduler.service) makes no systemctl calls at all -- this step must be a true no-op, not merely idempotent" \
  "$([ ! -s "$SCHED_SYSTEMCTL_LOG" ] && echo 1 || echo 0)"
assert "a fresh install prints no 'retiring' message, since there is nothing to retire" \
  "$(printf '%s' "$fresh_sched_out" | drain_grep -qi 'retiring' && echo 0 || echo 1)"

# Mutation self-check (CLAUDE.md rule 14): prove Case 1 above would actually
# catch a reverted/skipped cleanup, not just document today's behavior.
MUTATED_SCHED_INSTALL="$SCHED_WORK/install-mutated.sh"
sed 's/if \[ -f "\$SCHEDULER_UNIT_FILE" \]; then/if false; then/' "$INSTALL" > "$MUTATED_SCHED_INSTALL"
if diff -q "$INSTALL" "$MUTATED_SCHED_INSTALL" > /dev/null 2>&1; then
  assert "mutation self-check: the scheduler-retirement guard's condition line exists in install.sh to mutate (if this fails, the line was renamed/reshaped and this suite no longer exercises it)" 0
else
  MUTATED_SCHED_RUNNER="$SCHED_WORK/retire-scheduler-mutated.sh"
  write_scheduler_retirement_runner "$MUTATED_SCHED_INSTALL" "$MUTATED_SCHED_RUNNER"
  sched_mutated_existing="$SCHED_WORK/existing-mutated/u7s-scheduler.service"
  mkdir -p "$(dirname "$sched_mutated_existing")"
  echo '[Unit]' > "$sched_mutated_existing"
  : > "$SCHED_SYSTEMCTL_LOG"
  PATH="$SCHED_FAKE_BIN:$PATH" bash "$MUTATED_SCHED_RUNNER" "$sched_mutated_existing" >/dev/null 2>&1 || true
  assert "mutation self-check: with the retirement guard bypassed, a pre-existing u7s-scheduler.service is wrongly left in place -- proving Case 1 above would fail if this upgrade-path cleanup were ever reverted, silently reintroducing the realistic double-run risk" \
    "$([ -f "$sched_mutated_existing" ] && echo 1 || echo 0)"
fi

# ---------------------------------------------------------------------------
# Regression guard: kube-proxy's own kubeconfig pointed at the
# "kubernetes" Service's ClusterIP (10.96.0.1:443) -- reachable only via
# iptables DNAT rules that kube-proxy itself is responsible for installing,
# a bootstrap deadlock that left every ClusterIP unreachable cluster-wide.
# kube-proxy's DaemonSet moved from an install.sh heredoc to
# manifests/kube-proxy.yaml -- assert both halves: install.sh
# no longer embeds it, and the vendored file still avoids the ClusterIP.
# ---------------------------------------------------------------------------
assert_false "(regression guard) install.sh no longer embeds kube-proxy's DaemonSet as an inline heredoc -- it now lives in manifests/kube-proxy.yaml, applied via the well-known-manifest-folder mechanism" \
  grep -qF 'name: kube-proxy' "$INSTALL"

assert_true "manifests/kube-proxy.yaml exists -- the vendored source-of-truth kube-proxy's DaemonSet moved into" \
  test -f "$KUBE_PROXY_MANIFEST"

assert_false "(regression guard) kube-proxy's kubeconfig no longer points at the kubernetes Service's ClusterIP (10.96.0.1:443), which is only reachable via DNAT rules kube-proxy itself has not yet installed at bootstrap" \
  grep -qF '10.96.0.1:443' "$KUBE_PROXY_MANIFEST"

assert_true "manifests/kube-proxy.yaml's kubeconfig server is a __IFACE_IP__ placeholder scripts/install.sh substitutes with the real advertised apiserver address, reachable without depending on kube-proxy's own DNAT rules" \
  grep -qF 'server: https://__IFACE_IP__:6443' "$KUBE_PROXY_MANIFEST"

assert_true "manifests/kube-proxy.yaml's image tag is a __KUBE_VERSION__ placeholder scripts/install.sh substitutes with the bundled kubelet's own version, not a fixed tag Renovate/Dependabot could bump independently and out of lockstep with it" \
  grep -qF 'image: registry.k8s.io/kube-proxy:v__KUBE_VERSION__' "$KUBE_PROXY_MANIFEST"

# ---------------------------------------------------------------------------
# Regression guard: `sh install.sh` on Ubuntu (where /bin/sh is
# dash) used to die on the `set -euo pipefail` line with a bare "Illegal
# option -o pipefail", exit 2, before ever reaching fetch_tarball's checksum
# verification -- undermining the "always require a passing checksum" policy
# on the exact invocation deploy/get-u7s/README.md documents. The guard must
# sit before that `set` line so dash lives long enough to print it.
# ---------------------------------------------------------------------------
bash_version_line="$(grep -n 'BASH_VERSION' "$INSTALL" | head -n1 | cut -d: -f1)"
pipefail_line="$(grep -n '^set -euo pipefail' "$INSTALL" | head -n1 | cut -d: -f1)"
assert "the bash-required guard appears before the 'set -euo pipefail' line dash cannot parse, so dash survives long enough to print it instead of dying first" \
  "$([ -n "$bash_version_line" ] && [ -n "$pipefail_line" ] && [ "$bash_version_line" -lt "$pipefail_line" ] && echo 1 || echo 0)"

if command -v dash >/dev/null 2>&1; then
  dash_out="$(dash "$INSTALL" --help 2>&1)" && dash_status=0 || dash_status=$?
  assert "running install.sh under dash (Ubuntu's /bin/sh) exits non-zero with a clear bash-required message, instead of dash's bare 'Illegal option -o pipefail' parse crash" \
    "$([ "$dash_status" -ne 0 ] && printf '%s' "$dash_out" | drain_grep -qi 'requires bash' && echo 1 || echo 0)"
else
  echo "SKIP: dash not installed on this runner -- cannot exercise the dash-rejection path directly"
fi

bash_out="$(bash "$INSTALL" --help 2>&1)" && bash_status=0 || bash_status=$?
assert "running install.sh under bash (a real invocation) is unaffected by the guard and proceeds past it" \
  "$([ "$bash_status" -eq 0 ] && printf '%s' "$bash_out" | drain_grep -q '^Usage:' && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Regression guard: A re-run of install.sh against an existing
# node used to look identical to a fresh install in its own output, giving
# the operator no signal that CA/cluster state was being preserved rather
# than built from scratch. Extracted verbatim from install.sh's own source
# (the same "exercise the real logic, not a hand-copy" approach as
# test-install-checksum.sh's fetch_tarball extraction), so this fails if the
# shipped heuristic regresses, not just a copy of it kept here.
# ---------------------------------------------------------------------------
write_detection_runner() {
  local install_script="$1" runner="$2"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo 'STATE_DIR="$1"'
    awk '/^EXISTING_INSTALL=0$/,/^fi$/' "$install_script"
    echo 'echo "EXISTING_INSTALL=$EXISTING_INSTALL"'
  } > "$runner"
}

DETECT_WORK="$(mktemp -d)"
trap 'rm -rf "$DETECT_WORK"' EXIT
DETECT_RUNNER="$DETECT_WORK/detect.sh"
write_detection_runner "$INSTALL" "$DETECT_RUNNER"

fresh_dir="$DETECT_WORK/fresh"
mkdir -p "$fresh_dir"
fresh_out="$(bash "$DETECT_RUNNER" "$fresh_dir" 2>&1)"
assert "a genuinely fresh node (no ca.key, no kubeconfig on disk yet) is NOT flagged as an existing install -- a false positive here would print a confusing 'upgrading' message on someone's very first run" \
  "$(printf '%s' "$fresh_out" | drain_grep -q '^EXISTING_INSTALL=0$' && ! printf '%s' "$fresh_out" | drain_grep -qi 'existing u7s install detected' && echo 1 || echo 0)"

cp_dir="$DETECT_WORK/control-plane"
mkdir -p "$cp_dir"
touch "$cp_dir/ca.key"
cp_out="$(bash "$DETECT_RUNNER" "$cp_dir" 2>&1)"
assert "a control-plane node with an existing ca.key IS detected as an existing install -- ca.key only exists once apiserver's own load_or_generate_ca has actually run and succeeded, unlike the systemd unit file which install.sh writes even on a failed first attempt" \
  "$(printf '%s' "$cp_out" | drain_grep -q '^EXISTING_INSTALL=1$' && printf '%s' "$cp_out" | drain_grep -qi 'existing u7s install detected' && echo 1 || echo 0)"

worker_dir="$DETECT_WORK/worker"
mkdir -p "$worker_dir"
touch "$worker_dir/kubeconfig"
worker_out="$(bash "$DETECT_RUNNER" "$worker_dir" 2>&1)"
assert "an already-joined worker node (kubeconfig present, ca.key absent -- join_cluster never writes a CA key on a worker) IS detected as an existing install" \
  "$(printf '%s' "$worker_out" | drain_grep -q '^EXISTING_INSTALL=1$' && printf '%s' "$worker_out" | drain_grep -qi 'existing u7s install detected' && echo 1 || echo 0)"

assert_false "(regression guard) the detection message does not reference a --force-reinstall flag, which does not exist in this bead's shipped scope -- mentioning it would send operators looking for a flag install.sh would reject as unknown" \
  grep -qF -- '--force-reinstall' "$INSTALL"

# ---------------------------------------------------------------------------
# Worker-node re-run safety: join_cluster() is one-shot (fresh CSR against a
# single-use bootstrap token, unconditional kubeconfig/kubelet-client.*
# overwrite). Re-running it against an already-joined worker -- an operator
# re-passing --join/--token out of habit, or install.sh naively re-running
# with no flags and guessing wrong -- would silently rotate the node's
# client identity and likely fail outright anyway. Extracted verbatim from
# install.sh's own source, same approach as the EXISTING_INSTALL detection
# test above.
# ---------------------------------------------------------------------------
write_worker_mode_runner() {
  local install_script="$1" runner="$2"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo 'STATE_DIR="$1"'
    echo 'JOIN_SERVER="$2"'
    awk '/^JOIN_MODE=0$/,/^  WORKER_MODE=1$/' "$install_script"
    echo 'fi'
    echo 'echo "JOIN_MODE=$JOIN_MODE"'
    echo 'echo "EXISTING_WORKER=$EXISTING_WORKER"'
    echo 'echo "WORKER_MODE=$WORKER_MODE"'
  } > "$runner"
}

WORKER_MODE_WORK="$(mktemp -d)"
# Replaces the DETECT_WORK-only trap above (only the latest EXIT trap
# fires), so it must still cover DETECT_WORK too.
trap 'rm -rf "$DETECT_WORK" "$WORKER_MODE_WORK"' EXIT
WORKER_MODE_RUNNER="$WORKER_MODE_WORK/worker-mode.sh"
write_worker_mode_runner "$INSTALL" "$WORKER_MODE_RUNNER"

# Case A: the acceptance criterion this bead exists for -- --join against an
# already-joined worker (kubeconfig present, no ca.key) must refuse loudly
# and exit non-zero, rather than re-running the CSR flow and rotating this
# node's identity.
already_joined_dir="$WORKER_MODE_WORK/already-joined"
mkdir -p "$already_joined_dir"
touch "$already_joined_dir/kubeconfig"
rejoin_status=0
rejoin_out="$(bash "$WORKER_MODE_RUNNER" "$already_joined_dir" "https://1.2.3.4:6443" 2>&1)" || rejoin_status=$?
assert "--join against an already-joined worker (kubeconfig present, no ca.key) is refused loudly with a non-zero exit, instead of silently re-running the one-shot CSR flow and rotating the node's client identity" \
  "$([ "$rejoin_status" -ne 0 ] && printf '%s' "$rejoin_out" | drain_grep -qi 'refusing' && echo 1 || echo 0)"

# Case B: --join against a genuinely fresh node (no kubeconfig, no ca.key at
# all) must proceed normally -- the guard must not misfire on the one case
# --join actually exists for.
fresh_join_dir="$WORKER_MODE_WORK/fresh-join"
mkdir -p "$fresh_join_dir"
fresh_join_out="$(bash "$WORKER_MODE_RUNNER" "$fresh_join_dir" "https://1.2.3.4:6443" 2>&1)"
assert "--join against a genuinely fresh node proceeds normally (JOIN_MODE=1, WORKER_MODE=1) -- the refuse-loud guard must not misfire on a real first-time join" \
  "$(printf '%s' "$fresh_join_out" | drain_grep -q '^JOIN_MODE=1$' && printf '%s' "$fresh_join_out" | drain_grep -q '^WORKER_MODE=1$' && echo 1 || echo 0)"

# Case C: a bare re-run (no --join/--token, the "curl | sudo bash" upgrade
# UX) against an already-joined worker must resolve to WORKER_MODE=1 with
# JOIN_MODE=0 -- the upgrade path that stages kubelet alone and never
# re-enters join_cluster(), rather than an operator naively re-running
# install.sh with no flags falling through to the control-plane path.
worker_upgrade_dir="$WORKER_MODE_WORK/worker-upgrade"
mkdir -p "$worker_upgrade_dir"
touch "$worker_upgrade_dir/kubeconfig"
worker_upgrade_out="$(bash "$WORKER_MODE_RUNNER" "$worker_upgrade_dir" "" 2>&1)"
assert "a bare re-run (no --join/--token) against an already-joined worker resolves to WORKER_MODE=1 with JOIN_MODE=0 -- upgrades kubelet in place without ever re-entering join_cluster() or touching kubeconfig/kubelet-client.*" \
  "$(printf '%s' "$worker_upgrade_out" | drain_grep -q '^JOIN_MODE=0$' && printf '%s' "$worker_upgrade_out" | drain_grep -q '^EXISTING_WORKER=1$' && printf '%s' "$worker_upgrade_out" | drain_grep -q '^WORKER_MODE=1$' && echo 1 || echo 0)"

# Case D: a bare re-run against a control-plane node (ca.key present) must
# stay on the full control-plane path (WORKER_MODE=0) -- this guard is
# worker-specific and must not misclassify the other node role.
cp_upgrade_dir="$WORKER_MODE_WORK/cp-upgrade"
mkdir -p "$cp_upgrade_dir"
touch "$cp_upgrade_dir/ca.key"
cp_upgrade_out="$(bash "$WORKER_MODE_RUNNER" "$cp_upgrade_dir" "" 2>&1)"
assert "a bare re-run against a control-plane node (ca.key present) stays on the full control-plane path (WORKER_MODE=0) -- a control-plane upgrade must not be misclassified as a worker one" \
  "$(printf '%s' "$cp_upgrade_out" | drain_grep -q '^WORKER_MODE=0$' && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Mutation self-check (CLAUDE.md rule 14): prove the refuse-loud guard
# assertion above would actually catch a reverted fix, not just document
# today's behavior. Bypass the guard in a scratch copy of install.sh and
# rerun the exact already-joined-worker scenario against it -- if the guard
# is gone, --join must instead proceed (WORKER_MODE=1 printed, no refusal).
# ---------------------------------------------------------------------------
MUTATED_INSTALL="$WORKER_MODE_WORK/install-mutated.sh"
sed 's/if \[ "\$JOIN_MODE" -eq 1 \] && \[ "\$EXISTING_WORKER" -eq 1 \]; then/if false; then/' "$INSTALL" > "$MUTATED_INSTALL"
if diff -q "$INSTALL" "$MUTATED_INSTALL" > /dev/null 2>&1; then
  assert "mutation self-check: the refuse-loud guard's condition line exists in install.sh to mutate (if this fails, the line was renamed/reshaped and this suite no longer exercises it)" 0
else
  MUTATED_RUNNER="$WORKER_MODE_WORK/worker-mode-mutated.sh"
  write_worker_mode_runner "$MUTATED_INSTALL" "$MUTATED_RUNNER"
  mutated_status=0
  mutated_out="$(bash "$MUTATED_RUNNER" "$already_joined_dir" "https://1.2.3.4:6443" 2>&1)" || mutated_status=$?
  assert "mutation self-check: with the refuse-loud guard bypassed, a --join re-run against an already-joined worker is wrongly allowed to proceed -- proving the refusal test above would fail if this fix were ever reverted" \
    "$([ "$mutated_status" -eq 0 ] && printf '%s' "$mutated_out" | drain_grep -q '^WORKER_MODE=1$' && echo 1 || echo 0)"
fi

# ---------------------------------------------------------------------------
# --manifest-output-dir: default value, flag parsing, and env-var fallback
# must match the existing --iface/U7S_IFACE convention -- an operator relying
# on that convention for --iface would reasonably expect the same shape here.
# ---------------------------------------------------------------------------
assert_true "MANIFEST_OUTPUT_DIR defaults to /etc/u7s/manifests (the apiserver's well-known auto-applied folder) when neither the flag nor U7S_MANIFEST_OUTPUT_DIR is set" \
  grep -qF 'MANIFEST_OUTPUT_DIR="${U7S_MANIFEST_OUTPUT_DIR:-/etc/u7s/manifests}"' "$INSTALL"

assert_true "--manifest-output-dir is parsed as a flag, overriding the default/env-var value" \
  grep -qF -- '--manifest-output-dir) MANIFEST_OUTPUT_DIR="$2"; shift 2 ;;' "$INSTALL"

# ---------------------------------------------------------------------------
# Vendored-manifest copy step: extracted verbatim from install.sh's own
# source (same approach as fetch_tarball's extraction in
# test-install-checksum.sh), so these assertions fail if the shipped logic
# regresses, not just a hand-copy kept here.
# ---------------------------------------------------------------------------
write_manifest_copy_runner() {
  local install_script="$1" runner="$2"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo 'STAGE_DIR="$1"'
    echo 'MANIFEST_OUTPUT_DIR="$2"'
    echo 'WORKER_MODE="$3"'
    # $4/$5 (IFACE/POD_CLUSTER_CIDR) and $6/$7 (KUBE_VERSION/IFACE_IP) are
    # only read by flannel.yaml's/kube-proxy.yaml's own substitution branches
    # below -- defaulted so existing callers that don't pass them (no
    # flannel.yaml/kube-proxy.yaml fixture in play) aren't forced to.
    echo 'IFACE="${4:-eth0}"'
    echo 'POD_CLUSTER_CIDR="${5:-10.244.0.0/16}"'
    echo 'KUBE_VERSION="${6:-1.37.3}"'
    echo 'IFACE_IP="${7:-10.0.0.1}"'
    echo 'CLUSTER_DNS="${8:-10.96.0.10}"'
    echo 'POD_MTU=1426'
    echo 'SERVICE_CIDR=10.96.0.0/12; SERVICE_CIDR_IPV4=$SERVICE_CIDR; SERVICE_CIDR_IPV6=""'
    echo 'POD_CLUSTER_CIDR_IPV4=$POD_CLUSTER_CIDR; POD_CLUSTER_CIDR_IPV6=""'
    awk '/^render_flannel\(\) \{$/,/^\}$/' "$install_script"
    awk '/^render_vendored_manifests\(\) \{$/,/^\}$/' "$install_script"
    awk '/^if \[ "\$WORKER_MODE" -eq 0 \]; then$/,/^fi$/' "$install_script"
  } > "$runner"
}

MANIFEST_WORK="$(mktemp -d)"
# Replaces the DETECT_WORK-only trap above (only the latest EXIT trap fires),
# so it must still cover DETECT_WORK too.
trap 'rm -rf "$DETECT_WORK" "$MANIFEST_WORK"' EXIT
MANIFEST_RUNNER="$MANIFEST_WORK/manifest-copy.sh"
write_manifest_copy_runner "$INSTALL" "$MANIFEST_RUNNER"

# Case 1: tarball carries manifests/*.yaml, default well-known destination --
# the common case once the release-pipeline vendoring bead lands. Files must
# actually reach the folder apiserver's own boot-time scan reads.
stage1="$MANIFEST_WORK/stage1"
mkdir -p "$stage1/manifests"
printf 'kind: Service\nspec:\n  clusterIP: 10.96.0.10\n' > "$stage1/manifests/coredns.yaml"
dest1="$MANIFEST_WORK/dest1"
bash "$MANIFEST_RUNNER" "$stage1" "$dest1" 0
assert_true "a manifests/*.yaml file found in the extracted tarball is copied into the (default well-known) output directory" \
  test -f "$dest1/coredns.yaml"

# Case 2: operator points --manifest-output-dir elsewhere (GitOps entry
# point) -- the well-known folder must end up with NOTHING, not a partial
# copy, or apiserver's boot-time scan would auto-apply files the operator
# meant to manage themselves.
stage2="$MANIFEST_WORK/stage2"
mkdir -p "$stage2/manifests"
echo 'kind: ConfigMap' > "$stage2/manifests/kube-proxy.yaml"
wellknown2="$MANIFEST_WORK/wellknown2"
altdest2="$MANIFEST_WORK/altdest2"
mkdir -p "$wellknown2"
bash "$MANIFEST_RUNNER" "$stage2" "$altdest2" 0
assert_true "an alternate --manifest-output-dir receives the vendored manifest file" \
  test -f "$altdest2/kube-proxy.yaml"
assert "an alternate --manifest-output-dir leaves the well-known folder untouched (empty) -- the GitOps contract this bead exists for: apiserver's own scan of the well-known folder must find nothing to auto-apply" \
  "$([ -z "$(ls -A "$wellknown2" 2>/dev/null)" ] && echo 1 || echo 0)"

# Case 3: WORKER_MODE=1 (a --join worker install, or an upgrade re-run
# against an already-joined worker -- no apiserver on either to apply
# anything) must skip the copy entirely, even if the tarball happens to
# carry a manifests/ dir.
stage3="$MANIFEST_WORK/stage3"
mkdir -p "$stage3/manifests"
echo 'kind: ConfigMap' > "$stage3/manifests/flannel.yaml"
dest3="$MANIFEST_WORK/dest3"
bash "$MANIFEST_RUNNER" "$stage3" "$dest3" 1
assert_false "a worker node (WORKER_MODE=1: fresh --join or an already-joined worker's upgrade) skips the manifest copy step entirely -- neither runs an apiserver, so there is nothing to auto-apply" \
  test -e "$dest3"

# Case 4: a checkout's tarball with no manifests/ dir at all (true until the
# release-pipeline vendoring bead lands separately) must be a silent no-op,
# not a fatal error that breaks every install in the meantime.
stage4="$MANIFEST_WORK/stage4"
mkdir -p "$stage4"
dest4="$MANIFEST_WORK/dest4"
copy_status=0
bash "$MANIFEST_RUNNER" "$stage4" "$dest4" 0 || copy_status=$?
assert "a tarball with no manifests/ dir at all is treated as an empty set, not an error -- required until the release-pipeline vendoring bead actually lands manifests into the tarball" \
  "$([ "$copy_status" -eq 0 ] && echo 1 || echo 0)"

# Case 5: flannel.yaml's __IFACE__/__POD_CLUSTER_CIDR__
# placeholders must be resolved to install.sh's own real values on the way
# into the well-known folder -- a plain byte-for-byte copy (correct for every
# other manifest) would ship these tokens unresolved, and flanneld would
# fail to find a real --iface or net-conf.json Network.
stage5="$MANIFEST_WORK/stage5"
mkdir -p "$stage5/manifests"
printf '        - --iface=__IFACE__\n  cni-conf.json: |\n    {}\n  net-conf.json: |\n    "Network": "__POD_CLUSTER_CIDR__",\n' \
  > "$stage5/manifests/flannel.yaml"
dest5="$MANIFEST_WORK/dest5"
bash "$MANIFEST_RUNNER" "$stage5" "$dest5" 0 "eth7" "10.99.0.0/16"
assert_true "flannel.yaml's __IFACE__ placeholder is substituted with install.sh's own resolved --iface value on the way into the well-known folder" \
  grep -qF -- '--iface=eth7' "$dest5/flannel.yaml"
assert_true "flannel.yaml's __POD_CLUSTER_CIDR__ placeholder is substituted with node-ipam-controller's own --cluster-cidr on the way into the well-known folder" \
  grep -qF '"Network": "10.99.0.0/16"' "$dest5/flannel.yaml"
assert_false "flannel.yaml carries no unresolved __IFACE__/__POD_CLUSTER_CIDR__ token once it reaches the well-known folder apiserver auto-applies at boot" \
  grep -qE '__IFACE__|__POD_CLUSTER_CIDR__' "$dest5/flannel.yaml"

# Mutation self-check (CLAUDE.md rule 14): prove the three assertions above
# would actually catch a reverted substitution step, not just document
# today's behavior.
MUTATED_FLANNEL_SUB_INSTALL="$MANIFEST_WORK/install-mutated-flannel-sub.sh"
sed 's/if \[ -f "\$dir\/flannel.yaml" \]; then/if false; then/' "$INSTALL" \
  > "$MUTATED_FLANNEL_SUB_INSTALL"
if diff -q "$INSTALL" "$MUTATED_FLANNEL_SUB_INSTALL" > /dev/null 2>&1; then
  assert "mutation self-check: flannel.yaml's substitution guard exists in install.sh to mutate (if this fails, the line was renamed/reshaped and this suite no longer exercises it)" 0
else
  MUTATED_FLANNEL_SUB_RUNNER="$MANIFEST_WORK/manifest-copy-mutated-flannel-sub.sh"
  write_manifest_copy_runner "$MUTATED_FLANNEL_SUB_INSTALL" "$MUTATED_FLANNEL_SUB_RUNNER"
  mutated_dest5="$MANIFEST_WORK/dest5-mutated"
  bash "$MUTATED_FLANNEL_SUB_RUNNER" "$stage5" "$mutated_dest5" 0 "eth7" "10.99.0.0/16"
  assert "mutation self-check: with flannel.yaml's substitution step bypassed, __IFACE__ ships unresolved -- proving the resolved-value assertions above would fail if this substitution were ever reverted" \
    "$(grep -qF '__IFACE__' "$mutated_dest5/flannel.yaml" && echo 1 || echo 0)"
fi

# Case 6: kube-proxy.yaml's __KUBE_VERSION__/__IFACE_IP__
# placeholders must be resolved to install.sh's own real values on the way
# into the well-known folder -- a plain byte-for-byte copy (correct for every
# other manifest) would ship these tokens unresolved, and kube-proxy would
# pull a nonexistent image tag and point its kubeconfig at a bogus host.
stage6="$MANIFEST_WORK/stage6"
mkdir -p "$stage6/manifests"
printf '        image: registry.k8s.io/kube-proxy:v__KUBE_VERSION__\n        server: https://__IFACE_IP__:6443\n' \
  > "$stage6/manifests/kube-proxy.yaml"
dest6="$MANIFEST_WORK/dest6"
bash "$MANIFEST_RUNNER" "$stage6" "$dest6" 0 "eth0" "10.244.0.0/16" "1.99.9" "192.0.2.5"
assert_true "kube-proxy.yaml's __KUBE_VERSION__ placeholder is substituted with the bundled kubelet's own resolved version on the way into the well-known folder" \
  grep -qF 'image: registry.k8s.io/kube-proxy:v1.99.9' "$dest6/kube-proxy.yaml"
assert_true "kube-proxy.yaml's __IFACE_IP__ placeholder is substituted with the real advertised apiserver address on the way into the well-known folder" \
  grep -qF 'server: https://192.0.2.5:6443' "$dest6/kube-proxy.yaml"
assert_false "kube-proxy.yaml carries no unresolved __KUBE_VERSION__/__IFACE_IP__ token once it reaches the well-known folder apiserver auto-applies at boot" \
  grep -qE '__KUBE_VERSION__|__IFACE_IP__' "$dest6/kube-proxy.yaml"

# Mutation self-check (CLAUDE.md rule 14): prove the three assertions above
# would actually catch a reverted substitution step, not just document
# today's behavior.
MUTATED_KUBE_PROXY_SUB_INSTALL="$MANIFEST_WORK/install-mutated-kube-proxy-sub.sh"
sed 's/if \[ -f "\$dir\/kube-proxy.yaml" \]; then/if false; then/' "$INSTALL" \
  > "$MUTATED_KUBE_PROXY_SUB_INSTALL"
if diff -q "$INSTALL" "$MUTATED_KUBE_PROXY_SUB_INSTALL" > /dev/null 2>&1; then
  assert "mutation self-check: kube-proxy.yaml's substitution guard exists in install.sh to mutate (if this fails, the line was renamed/reshaped and this suite no longer exercises it)" 0
else
  MUTATED_KUBE_PROXY_SUB_RUNNER="$MANIFEST_WORK/manifest-copy-mutated-kube-proxy-sub.sh"
  write_manifest_copy_runner "$MUTATED_KUBE_PROXY_SUB_INSTALL" "$MUTATED_KUBE_PROXY_SUB_RUNNER"
  mutated_dest6="$MANIFEST_WORK/dest6-mutated"
  bash "$MUTATED_KUBE_PROXY_SUB_RUNNER" "$stage6" "$mutated_dest6" 0 "eth0" "10.244.0.0/16" "1.99.9" "192.0.2.5"
  assert "mutation self-check: with kube-proxy.yaml's substitution step bypassed, __KUBE_VERSION__ ships unresolved -- proving the resolved-value assertions above would fail if this substitution were ever reverted" \
    "$(grep -qF '__KUBE_VERSION__' "$mutated_dest6/kube-proxy.yaml" && echo 1 || echo 0)"
fi

# Case 7: the REAL manifests/beep.yaml run through install.sh's substitution
# must leave no placeholder token behind. An unresolved --pod-cidr makes beep
# reject every backend Pod, and an unresolved --uplink-iface leaves
# LoadBalancer traffic unadmitted -- both ship silently as Pending/dead VIPs.
BEEP_MANIFEST="$ROOT_DIR/manifests/beep.yaml"
stage7="$MANIFEST_WORK/stage7"
mkdir -p "$stage7/manifests"
cp "$BEEP_MANIFEST" "$stage7/manifests/beep.yaml"
dest7="$MANIFEST_WORK/dest7"
bash "$MANIFEST_RUNNER" "$stage7" "$dest7" 0 "enp0s9" "10.99.0.0/16"
assert_true "beep.yaml's --pod-cidr is substituted with install.sh's POD_CLUSTER_CIDR so it cannot drift from KCM's --cluster-cidr" \
  grep -qF -- '--pod-cidr=10.99.0.0/16' "$dest7/beep.yaml"
assert_true "beep.yaml's --uplink-iface is substituted with install.sh's resolved --iface so beep admits LoadBalancer traffic on the node's real NIC" \
  grep -qF -- '--uplink-iface=enp0s9' "$dest7/beep.yaml"
assert_false "beep.yaml carries no unresolved __IFACE__/__POD_CLUSTER_CIDR__ token once it reaches the well-known folder" \
  grep -qE '__[A-Z_]+__' "$dest7/beep.yaml"
assert "beep.yaml's images are all digest-pinned, not a floating tag (:latest would change the privileged node-prep image under a running cluster)" \
  "$([ "$(grep -E '^[[:space:]]+image: ' "$BEEP_MANIFEST" | grep -vc '@sha256:[0-9a-f]\{64\}$' || true)" = 0 ] && echo 1 || echo 0)"
MUTATED_BEEP_SUB_INSTALL="$MANIFEST_WORK/install-mutated-beep-sub.sh"
sed 's/if \[ -f "\$dir\/beep.yaml" \]; then/if false; then/' "$INSTALL" \
  > "$MUTATED_BEEP_SUB_INSTALL"
if diff -q "$INSTALL" "$MUTATED_BEEP_SUB_INSTALL" > /dev/null 2>&1; then
  assert "mutation self-check: beep.yaml's substitution guard exists in install.sh to mutate" 0
else
  MUTATED_BEEP_SUB_RUNNER="$MANIFEST_WORK/manifest-copy-mutated-beep-sub.sh"
  write_manifest_copy_runner "$MUTATED_BEEP_SUB_INSTALL" "$MUTATED_BEEP_SUB_RUNNER"
  bash "$MUTATED_BEEP_SUB_RUNNER" "$stage7" "$MANIFEST_WORK/dest7-mutated" 0 "enp0s9" "10.99.0.0/16"
  assert "mutation self-check: with beep.yaml's substitution bypassed, placeholders ship unresolved -- proving the assertions above fail if the substitution is reverted" \
    "$(grep -qF '__POD_CLUSTER_CIDR__' "$MANIFEST_WORK/dest7-mutated/beep.yaml" && echo 1 || echo 0)"
fi

# beep's eBPF dataplane needs kernel >= 6.6; installing on an older kernel
# would leave every LoadBalancer Service Pending with only a crash-looping
# DaemonSet pod to show for it, so the installer must refuse up front.
KERNEL_FN="$MANIFEST_WORK/kernel-fn.sh"
awk '/^kernel_supports_beep\(\) \{$/,/^\}$/' "$INSTALL" > "$KERNEL_FN"
assert_true "kernel_supports_beep is present in install.sh" test -s "$KERNEL_FN"
kernel_ok() { bash -c '. "$1"; kernel_supports_beep "$2"' _ "$KERNEL_FN" "$1"; }
assert_true "kernel 6.6.0 (the floor) is accepted" kernel_ok "6.6.0"
assert_true "kernel 6.8.0-31-generic is accepted (suffix ignored)" kernel_ok "6.8.0-31-generic"
assert_true "kernel 7.0.0-31 is accepted (a higher major beats a lower minor)" kernel_ok "7.0.0-31"
assert_true "kernel 6.12+deb is accepted (a suffixed minor must not make the integer compare error and falsely refuse the install)" kernel_ok "6.12+deb"
assert_false "kernel 6.5+deb is still rejected (the suffix strip must not weaken the floor)" kernel_ok "6.5+deb"
assert_false "kernel 6.5.13 is rejected" kernel_ok "6.5.13"
assert_false "kernel 5.15.0-100-generic is rejected (a high minor does not beat a lower major)" kernel_ok "5.15.0-100-generic"
kernel_quiet_reject() { [ -z "$(bash -c '. "$1"; kernel_supports_beep "$2"' _ "$KERNEL_FN" "$1" 2>&1 >/dev/null)" ] && ! kernel_ok "$1"; }
assert_true "kernel '6' (no minor) is rejected without an 'integer expression expected' stderr line" kernel_quiet_reject "6"
assert_true "an empty kernel string is rejected without stderr noise" kernel_quiet_reject ""
assert_true "install.sh refuses to proceed when the kernel check fails" \
  grep -qF 'if ! kernel_supports_beep "$(uname -r)"; then' "$INSTALL"

# ---------------------------------------------------------------------------
# Regression guard: both migrations remove
# install.sh's own kubectl-apply heredocs entirely -- CoreDNS never had one
# (bootstrap_apply.rs applies its compiled-in bundle), and kube-proxy/Flannel
# now go through the same well-known-manifest-folder mechanism. If a future
# addon reintroduces this shape, that's a sign it should be a manifests/*.yaml
# file instead.
# ---------------------------------------------------------------------------
assert_false "(regression guard) install.sh no longer applies any manifest via an inline 'kubectl apply -f - <<EOF' heredoc" \
  grep -qF 'apply -f - <<EOF' "$INSTALL"

# ---------------------------------------------------------------------------
# Persisted install config ($STATE_DIR/config): IFACE/NODE_NAME feed into
# --advertise-address, which the apiserver embeds into every kubeconfig it
# rewrites (tls.rs). Regression this guards: a re-run with a different
# --iface used to silently rebake a different address into a live cluster,
# breaking any kubeconfig already distributed off-box. Operator
# decision (2026-08-26): refuse loudly on a mismatch rather than silently
# override or auto-wipe state -- deleting $CONFIG_FILE is the only escape
# hatch. Both the write step and the read-back+refusal logic are extracted
# verbatim from install.sh's own source, same approach as the other
# extractions in this file.
# ---------------------------------------------------------------------------

write_persist_config_write_runner() {
  local install_script="$1" runner="$2"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo 'STATE_DIR="$1"'
    echo 'CONFIG_FILE="$STATE_DIR/config"'
    echo 'NODE_NAME="$2"'
    echo 'IFACE="$3"'
    echo 'NODE_IP="${4:-}"; NODE_IPS_EXPLICIT=0; [ -z "$NODE_IP" ] || NODE_IPS_EXPLICIT=1'
    echo 'POD_MTU="${5:-}"; POD_MTU_EXPLICIT=0; [ -z "$POD_MTU" ] || POD_MTU_EXPLICIT=1'
    echo 'ENABLE_CONTROLLERS="${6:-}"'
    echo 'WORKER_MODE=0; CLUSTER_DNS=10.96.0.10; SERVICE_CIDR=10.96.0.0/12; POD_CLUSTER_CIDR=10.244.0.0/16'
    awk 'prev == "{" && /NODE_NAME=/ {p=1; print prev} p {print} p && /^} > "\$CONFIG_FILE"$/ {exit} {prev=$0}' "$install_script"
  } > "$runner"
}

write_persist_config_check_runner() {
  local install_script="$1" runner="$2"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo 'STATE_DIR="$1"'
    echo 'CONFIG_FILE="$STATE_DIR/config"'
    echo 'EXISTING_INSTALL="$2"'
    echo 'NODE_NAME="$3"'
    echo 'IFACE="$4"'
    echo 'NODE_IP="${5:-}"'
    echo 'POD_MTU="${6:-}"'
    echo 'ENABLE_CONTROLLERS="${7:-}"; ENABLE_CONTROLLERS_EXPLICIT=0; [ -z "${8:-}" ] || ENABLE_CONTROLLERS_EXPLICIT=1'
    sed -n '/^# BEGIN kcm_controller_excludes$/,/^# END kcm_controller_excludes$/p' "$install_script"
    sed -n '/^KCM_DISABLED_CONTROLLERS=/p' "$install_script"
    echo 'KCM_CONTROLLER_EXCLUDES="$(kcm_controller_excludes "$ENABLE_CONTROLLERS")"'
    awk '/^PERSISTED_NODE_NAME=""$/,/^# --- Network ranges: defaults/ { if ($0 !~ /^# --- Network ranges: defaults/) print }' "$install_script"
    grep -F '|| POD_MTU="$PERSISTED_POD_MTU"' "$install_script" || true
    awk '/^  if \[ "\$ENABLE_CONTROLLERS_EXPLICIT" -eq 0 \]; then$/,/^  fi$/' "$install_script"
    echo 'echo "ENABLE=$ENABLE_CONTROLLERS"'
    echo 'echo "EXCL=$KCM_CONTROLLER_EXCLUDES"'
    echo 'echo "POD_MTU=$POD_MTU"'
    echo 'echo "NODE_NAME=$NODE_NAME"'
    echo 'echo "IFACE=$IFACE"'
    echo 'echo "NODE_IP=$NODE_IP"'
  } > "$runner"
}

PERSIST_WORK="$(mktemp -d)"
# Replaces the earlier EXIT traps above (only the latest fires), so it must
# still cover every dir those relied on cleaning up.
trap 'rm -rf "$DETECT_WORK" "$WORKER_MODE_WORK" "$MANIFEST_WORK" "$PERSIST_WORK"' EXIT
PERSIST_WRITE_RUNNER="$PERSIST_WORK/persist-write.sh"
PERSIST_CHECK_RUNNER="$PERSIST_WORK/persist-check.sh"
write_persist_config_write_runner "$INSTALL" "$PERSIST_WRITE_RUNNER"
write_persist_config_check_runner "$INSTALL" "$PERSIST_CHECK_RUNNER"

# Case 1: a fresh install writes the resolved node-name/iface to
# $STATE_DIR/config -- the write half of the contract; nothing to read back
# on the very next run without this.
fresh_write_dir="$PERSIST_WORK/fresh-write"
mkdir -p "$fresh_write_dir"
bash "$PERSIST_WRITE_RUNNER" "$fresh_write_dir" "node-a" "eth0"
assert_true "a fresh install persists the resolved node-name to \$STATE_DIR/config" \
  grep -qF 'NODE_NAME="node-a"' "$fresh_write_dir/config"
assert_true "a fresh install persists the resolved iface to \$STATE_DIR/config" \
  grep -qF 'IFACE="eth0"' "$fresh_write_dir/config"

# An explicit --pod-mtu is persisted and reused by a bare re-run; a derived one
# is not (it must follow the NIC). Without it, a bare re-run re-renders flannel
# with the derived value and silently resets the cluster-wide CNI MTU.
mtu_persist_dir="$PERSIST_WORK/mtu-persist"
mkdir -p "$mtu_persist_dir" "$PERSIST_WORK/mtu-derived"
bash "$PERSIST_WRITE_RUNNER" "$mtu_persist_dir" "node-a" "eth0" "" 1300
bash "$PERSIST_WRITE_RUNNER" "$PERSIST_WORK/mtu-derived" "node-a" "eth0"
assert_true "an explicit --pod-mtu is persisted to \$STATE_DIR/config" \
  grep -qF 'POD_MTU="1300"' "$mtu_persist_dir/config"
assert_false "a derived pod MTU is not persisted, so it keeps following the NIC" \
  grep -q 'POD_MTU' "$PERSIST_WORK/mtu-derived/config"
assert "a re-run without --pod-mtu reuses the persisted explicit value (else the cluster-wide flannel MTU silently resets)" \
  "$(printf "%s\n" "$(bash "$PERSIST_CHECK_RUNNER" "$mtu_persist_dir" 1 "" "" "" "" 2>&1)" | drain_grep -qx 'POD_MTU=1300' && echo 1 || echo 0)"
assert "a new --pod-mtu overrides the persisted one" \
  "$(printf "%s\n" "$(bash "$PERSIST_CHECK_RUNNER" "$mtu_persist_dir" 1 "" "" "" 1400 2>&1)" | drain_grep -qx 'POD_MTU=1400' && echo 1 || echo 0)"
assert "with nothing persisted, a re-run without --pod-mtu stays unset (derived)" \
  "$(printf "%s\n" "$(bash "$PERSIST_CHECK_RUNNER" "$PERSIST_WORK/mtu-derived" 1 "" "" "" "" 2>&1)" | drain_grep -qx 'POD_MTU=' && echo 1 || echo 0)"

# --enable-controller persists like --pod-mtu: without it a bare re-run or upgrade
# silently turns a re-enabled controller (and its feature) off again. A flag on
# a re-run replaces the saved value; an explicit empty one resets to the default.
ctl_dir="$PERSIST_WORK/ctl-persist"
mkdir -p "$ctl_dir"
bash "$PERSIST_WRITE_RUNNER" "$ctl_dir" "node-a" "eth0" "" "" "ttl"
assert_true "--enable-controller is persisted to \$STATE_DIR/config" \
  grep -qF 'ENABLE_CONTROLLERS="ttl"' "$ctl_dir/config"
ctl_out="$(bash "$PERSIST_CHECK_RUNNER" "$ctl_dir" 1 "" "" "" "" "" "" 2>&1)"
assert "a bare re-run still enables ttl, i.e. does not exclude -ttl-controller (else an upgrade silently turns the controller off)" \
  "$(printf '%s\n' "$ctl_out" | drain_grep -qx 'ENABLE=ttl' && ! printf '%s\n' "$ctl_out" | drain_grep -qF -- '-ttl-controller' && printf '%s\n' "$ctl_out" | drain_grep -qF -- '-resourceclaim-controller' && echo 1 || echo 0)"
ctl_out="$(bash "$PERSIST_CHECK_RUNNER" "$ctl_dir" 1 "" "" "" "" "resourceclaim" 1 2>&1)"
assert "a new --enable-controller replaces the saved set" \
  "$(printf '%s\n' "$ctl_out" | drain_grep -qx 'ENABLE=resourceclaim' && printf '%s\n' "$ctl_out" | drain_grep -qF -- '-ttl-controller' && echo 1 || echo 0)"
ctl_out="$(bash "$PERSIST_CHECK_RUNNER" "$ctl_dir" 1 "" "" "" "" "" 1 2>&1)"
assert "an explicit empty value resets to all controllers disabled, so there is a way back to the default" \
  "$(printf '%s\n' "$ctl_out" | drain_grep -qx 'ENABLE=' && printf '%s\n' "$ctl_out" | drain_grep -qF -- '-ttl-controller' && echo 1 || echo 0)"
mkdir -p "$PERSIST_WORK/ctl-default"
bash "$PERSIST_WRITE_RUNNER" "$PERSIST_WORK/ctl-default" "node-a" "eth0"
assert_false "nothing re-enabled writes no ENABLE_CONTROLLERS line" \
  grep -q 'ENABLE_CONTROLLERS' "$PERSIST_WORK/ctl-default/config"
# Upgrade from a config written before --enable-controller existed: no
# ENABLE_CONTROLLERS line, so all disabled controllers stay disabled and the
# persisted node settings are still honoured.
ctl_out="$(bash "$PERSIST_CHECK_RUNNER" "$PERSIST_WORK/ctl-default" 1 "" "" "" "" "" "" 2>&1)"
assert "upgrading a pre-existing config with no ENABLE_CONTROLLERS line keeps all 12 controllers disabled" \
  "$([ "$(printf '%s\n' "$ctl_out" | sed -n 's/^EXCL=//p' | tr ',' '\n' | grep -c -e '^-.*-controller$')" -eq 12 ] && printf '%s\n' "$ctl_out" | drain_grep -qx 'ENABLE=' && echo 1 || echo 0)"
assert "the pre-existing config upgrade still restores the persisted node-name and iface (the rest of the re-run is unchanged)" \
  "$(printf '%s\n' "$ctl_out" | drain_grep -qx 'NODE_NAME=node-a' && printf '%s\n' "$ctl_out" | drain_grep -qx 'IFACE=eth0' && echo 1 || echo 0)"

# Case 2: an upgrade re-run with no --iface/--node-name flags (NODE_NAME/IFACE
# arrive empty, exactly as install.sh's own flag-parsing leaves them unset)
# must default to what a prior install persisted, not fall through to
# hostname/auto-detection as if this were a fresh box.
upgrade_no_flags_dir="$PERSIST_WORK/upgrade-no-flags"
mkdir -p "$upgrade_no_flags_dir"
{
  echo 'NODE_NAME="old-node"'
  echo 'IFACE="eth0"'
} > "$upgrade_no_flags_dir/config"
no_flags_out="$(bash "$PERSIST_CHECK_RUNNER" "$upgrade_no_flags_dir" 1 "" "" 2>&1)"
assert "an upgrade re-run with no --iface/--node-name defaults both to the values persisted at install time, instead of recomputing a fresh hostname/auto-detected interface" \
  "$(printf '%s' "$no_flags_out" | drain_grep -q '^NODE_NAME=old-node$' && printf '%s' "$no_flags_out" | drain_grep -q '^IFACE=eth0$' && echo 1 || echo 0)"

# Case 3: an upgrade re-run with an explicit --iface that DISAGREES with the
# persisted value must refuse loudly and exit non-zero, naming $CONFIG_FILE
# as the file to delete -- the acceptance criterion this bead exists for.
# Silently overriding here is exactly what would rebake a different
# --advertise-address into a live cluster, breaking any kubeconfig already
# distributed off-box.
upgrade_mismatch_dir="$PERSIST_WORK/upgrade-mismatch"
mkdir -p "$upgrade_mismatch_dir"
{
  echo 'NODE_NAME="node-a"'
  echo 'IFACE="eth0"'
} > "$upgrade_mismatch_dir/config"
mismatch_status=0
mismatch_out="$(bash "$PERSIST_CHECK_RUNNER" "$upgrade_mismatch_dir" 1 "node-a" "eth1" 2>&1)" || mismatch_status=$?
assert "an upgrade with a --iface that disagrees with the persisted value is refused loudly (non-zero exit, mentions the persisted 'eth0'), instead of silently rebaking a new --advertise-address into a live cluster" \
  "$([ "$mismatch_status" -ne 0 ] && printf '%s' "$mismatch_out" | drain_grep -qi 'conflicts' && printf '%s' "$mismatch_out" | drain_grep -q 'eth0' && echo 1 || echo 0)"
assert "the --iface mismatch refusal names the exact file to delete (\$STATE_DIR/config), per the operator's decision that this is the only escape hatch (no override flag)" \
  "$(printf '%s' "$mismatch_out" | drain_grep -qF "$upgrade_mismatch_dir/config" && echo 1 || echo 0)"

# Case 3b: the same guard on --node-name -- a distinct if-block in
# install.sh, not exercised by the --iface case above.
upgrade_name_mismatch_dir="$PERSIST_WORK/upgrade-name-mismatch"
mkdir -p "$upgrade_name_mismatch_dir"
{
  echo 'NODE_NAME="node-a"'
  echo 'IFACE="eth0"'
} > "$upgrade_name_mismatch_dir/config"
name_mismatch_status=0
name_mismatch_out="$(bash "$PERSIST_CHECK_RUNNER" "$upgrade_name_mismatch_dir" 1 "node-b" "eth0" 2>&1)" || name_mismatch_status=$?
assert "an upgrade with a --node-name that disagrees with the persisted value is refused loudly (non-zero exit, mentions the persisted 'node-a'), instead of silently rebaking a new kubelet --hostname-override into a live cluster" \
  "$([ "$name_mismatch_status" -ne 0 ] && printf '%s' "$name_mismatch_out" | drain_grep -qi 'conflicts' && printf '%s' "$name_mismatch_out" | drain_grep -q 'node-a' && echo 1 || echo 0)"

# Case 4: an upgrade re-run with an explicit --iface that MATCHES the
# persisted value is not a real mismatch -- it must proceed normally, or
# every upgrade script that always passes --iface explicitly (rather than
# relying on the env-var/no-flags convention) would be refused every time.
upgrade_match_dir="$PERSIST_WORK/upgrade-match"
mkdir -p "$upgrade_match_dir"
{
  echo 'NODE_NAME="node-a"'
  echo 'IFACE="eth0"'
} > "$upgrade_match_dir/config"
match_out="$(bash "$PERSIST_CHECK_RUNNER" "$upgrade_match_dir" 1 "node-a" "eth0" 2>&1)"
assert "an upgrade with an explicit --iface/--node-name that MATCHES the persisted value proceeds normally -- the guard only fires on a genuine mismatch, not on any explicit flag" \
  "$(printf '%s' "$match_out" | drain_grep -q '^NODE_NAME=node-a$' && printf '%s' "$match_out" | drain_grep -q '^IFACE=eth0$' && echo 1 || echo 0)"

# Case 5: a genuinely fresh install (EXISTING_INSTALL=0, no persisted config
# file at all) must never trigger the mismatch guard, even with explicit
# flags passed -- this guard is upgrade-only.
fresh_install_dir="$PERSIST_WORK/fresh-install"
mkdir -p "$fresh_install_dir"
fresh_install_out="$(bash "$PERSIST_CHECK_RUNNER" "$fresh_install_dir" 0 "node-a" "eth0" 2>&1)"
assert "a genuinely fresh install (no persisted config, EXISTING_INSTALL=0) never trips the mismatch guard, even with explicit --iface/--node-name flags -- the guard is upgrade-only" \
  "$(printf '%s' "$fresh_install_out" | drain_grep -q '^NODE_NAME=node-a$' && printf '%s' "$fresh_install_out" | drain_grep -q '^IFACE=eth0$' && echo 1 || echo 0)"

# Case 6: a host named with capitals (the release-gate VMs are
# u7s-rg-<stamp with T/Z>) must still install. The kubelet CSR name and the
# CSR subject CN are derived from NODE_NAME and the apiserver rejects any
# uppercase in them, so NODE_NAME must be lowercased like upstream kubelet's
# GetHostname, for both the explicit override and the hostname default.
UPPER_HOST="U7S-RG-20261021T053138Z-1"
LOWER_HOST="u7s-rg-20261021t053138z-1"
upper_runner="$PERSIST_WORK/upper-name.sh"
{
  echo '#!/usr/bin/env bash'
  echo 'set -euo pipefail'
  echo 'STATE_DIR="$1"; CONFIG_FILE="$STATE_DIR/config"; EXISTING_INSTALL="${3:-0}"'
  echo 'NODE_NAME="$2"; IFACE=eth0'
  echo "hostname() { echo \"  $UPPER_HOST\"; }"
  awk '/^PERSISTED_NODE_NAME=""$/,/^# --- Network ranges: defaults/ { if ($0 !~ /^# --- Network ranges: defaults/) print }' "$INSTALL"
  awk '/^# --- Defaults: node name/{f=1} f{print} f&&/^fi$/{exit}' "$INSTALL"
  echo 'echo "NODE_NAME=$NODE_NAME"'
} > "$upper_runner"
mkdir -p "$PERSIST_WORK/upper"
upper_default_out="$(bash "$upper_runner" "$PERSIST_WORK/upper" "" 2>&1)"
assert "a host named with capitals still gets a lowercase, trimmed node name from hostname (otherwise the kubelet CSR name is invalid and install fails)" \
  "$(printf '%s' "$upper_default_out" | drain_grep -qx "NODE_NAME=$LOWER_HOST" && echo 1 || echo 0)"
upper_flag_out="$(bash "$upper_runner" "$PERSIST_WORK/upper" "$UPPER_HOST" 2>&1)"
assert "an uppercase --node-name is lowercased too, so an explicit override cannot produce an invalid CSR name" \
  "$(printf '%s' "$upper_flag_out" | drain_grep -qx "NODE_NAME=$LOWER_HOST" && echo 1 || echo 0)"
# A host that already hit the uppercase bug persisted the uppercase name (config
# is written before the kubelet identity CSR fails). It must recover by simply
# re-running install, with or without a lowercase --node-name.
mkdir -p "$PERSIST_WORK/upper-persisted"
printf 'NODE_NAME="%s"\nIFACE="eth0"\n' "$UPPER_HOST" > "$PERSIST_WORK/upper-persisted/config"
recover_noflag_out="$(bash "$upper_runner" "$PERSIST_WORK/upper-persisted" "" 1 2>&1 || true)"
assert "a persisted UPPERCASE node name is lowercased on re-run with no flag (otherwise a host broken by the uppercase bug fails the same way forever)" \
  "$(printf '%s' "$recover_noflag_out" | drain_grep -qx "NODE_NAME=$LOWER_HOST" && echo 1 || echo 0)"
recover_flag_out="$(bash "$upper_runner" "$PERSIST_WORK/upper-persisted" "$LOWER_HOST" 1 2>&1 || true)"
assert "a lowercase --node-name does not conflict with the persisted uppercase spelling of the same name (operator can recover by passing the fix explicitly)" \
  "$(printf '%s' "$recover_flag_out" | drain_grep -qx "NODE_NAME=$LOWER_HOST" && ! printf '%s' "$recover_flag_out" | drain_grep -q 'conflicts with the node name persisted' && echo 1 || echo 0)"
assert_false "the join/kubelet CSR names no longer embed NODE_NAME: a 253-char node name would push 'join-<name>-<ts>' past the 253-char object-name limit and the CSR create would be rejected" \
  grep -qE 'csr_name="(join|kubelet)-\$\{NODE_NAME\}' "$INSTALL"
assert_true "the join CSR name is a short unique DNS-1123 name" \
  grep -qF 'csr_name="join-$(date +%s)-$(openssl rand -hex 4)"' "$INSTALL"
assert_true "the control-plane kubelet CSR name is a short unique DNS-1123 name" \
  grep -qF 'csr_name="kubelet-$(date +%s)-$(openssl rand -hex 4)"' "$INSTALL"
assert_false "(regression guard) install.sh no longer builds the node identity CSR with 'openssl req', whose 64-byte CN cap rejects node names over 52 chars" \
  grep -qE 'openssl req ' "$INSTALL"
assert "both CSR sites (join and control-plane self-join) go through generate_node_csr, which passes NODE_NAME to 'u7s-apiserver node-csr'" \
  "$([ "$(grep -c '^  generate_node_csr "\$STATE_DIR/kubelet-client.key" "\$STATE_DIR/kubelet-client.csr"$' "$INSTALL")" = 2 ] && grep -qF '"$tool" node-csr --node-name "$NODE_NAME"' "$INSTALL" && echo 1 || echo 0)"

# Case 6a: a GCP FQDN hostname (<name>.c.<project>.internal) can push the
# identity CN past X.509's 64 chars. Names up to 63 chars (the hostname label
# limit) must be accepted and longer ones refused -- via --node-name, via the
# hostname default, or when persisted by an earlier install.
long_runner="$PERSIST_WORK/long-name.sh"
{
  echo '#!/usr/bin/env bash'
  echo 'set -euo pipefail'
  echo 'STATE_DIR="$1"; CONFIG_FILE="$STATE_DIR/config"; EXISTING_INSTALL="${3:-0}"'
  echo 'NODE_NAME="$2"; IFACE=eth0'
  echo 'hostname() { echo "$LONG_HOST"; }'
  awk '/^PERSISTED_NODE_NAME=""$/,/^# --- Network ranges: defaults/ { if ($0 !~ /^# --- Network ranges: defaults/) print }' "$INSTALL"
  awk '/^# --- Defaults: node name/{f=1} f&&/^if \[ -z "\$IFACE" \]/{exit} f{print}' "$INSTALL"
  echo 'echo "NODE_NAME=$NODE_NAME"'
} > "$long_runner"
mkdir -p "$PERSIST_WORK/long"
for len in 52 53 63 64 253; do
  long_name="$(printf 'a%.0s' $(seq 1 "$len"))"
  rc=0
  out="$(LONG_HOST=x bash "$long_runner" "$PERSIST_WORK/long" "$long_name" 2>&1)" || rc=$?
  want=$([ "$len" -le 63 ] && echo 0 || echo 1)
  assert "a $len-char --node-name is $([ "$want" -eq 0 ] && echo accepted || echo refused) (kubernetes.io/hostname label value limit is 63)" \
    "$([ "$rc" -eq "$want" ] && { [ "$want" -eq 1 ] || printf '%s' "$out" | drain_grep -qx "NODE_NAME=$long_name"; } && echo 1 || echo 0)"
  rc=0
  out="$(LONG_HOST="$(printf '%s' "$long_name" | tr a A)" bash "$long_runner" "$PERSIST_WORK/long" "" 2>&1)" || rc=$?
  assert "a $len-char hostname is $([ "$want" -eq 0 ] && echo 'becomes the (lowercased) node name' || echo refused) via the real derivation path" \
    "$([ "$rc" -eq "$want" ] && { [ "$want" -eq 1 ] || printf '%s' "$out" | drain_grep -qx "NODE_NAME=$long_name"; } && echo 1 || echo 0)"
done
persisted_long="$(printf 'b%.0s' $(seq 1 100))"
mkdir -p "$PERSIST_WORK/long-persisted"
printf 'NODE_NAME="%s"\nIFACE="eth0"\n' "$persisted_long" > "$PERSIST_WORK/long-persisted/config"
rc=0
out="$(LONG_HOST=x bash "$long_runner" "$PERSIST_WORK/long-persisted" "" 1 2>&1)" || rc=$?
assert "a persisted node name over 63 chars is refused on re-run: it could never register as a Node" \
  "$([ "$rc" -eq 1 ] && printf '%s' "$out" | drain_grep -qF 'limit is 63' && echo 1 || echo 0)"

# Case 6b: the control-plane Node must carry node-role.kubernetes.io/control-plane
# (empty value) like kubeadm's mark-control-plane. The kubelet cannot label
# itself under NodeRestriction, so install.sh does it with the admin kubeconfig.
LABEL_WORK="$PERSIST_WORK/label"
mkdir -p "$LABEL_WORK"
label_runner="$LABEL_WORK/label.sh"
{
  echo '#!/usr/bin/env bash'
  echo 'set -euo pipefail'
  echo 'STATE_DIR="$1"; NODE_NAME="$2"'
  echo 'sleep() { :; }'
  echo 'kubectl() { echo "$*" >> "$STATE_DIR/kubectl.log"; if [ -f "$STATE_DIR/kubectl-fail" ]; then echo "nodes \"$NODE_NAME\" not found" >&2; return 1; fi; }'
  awk '/^label_control_plane_node\(\) \{/{f=1} f{print} f&&/^}$/{exit}' "$INSTALL"
  echo 'label_control_plane_node'
} > "$label_runner"
label_ok_out="$(bash "$label_runner" "$LABEL_WORK" "$LOWER_HOST" 2>&1 || true)"
assert "install labels the lowercase Node with node-role.kubernetes.io/control-plane= via the admin kubeconfig (otherwise tooling that selects control-plane nodes by this label finds none, and kubectl get nodes shows no ROLES)" \
  "$(grep -qxF -- "--kubeconfig=$LABEL_WORK/kubeconfig label node $LOWER_HOST --overwrite node-role.kubernetes.io/control-plane=" "$LABEL_WORK/kubectl.log" && echo 1 || echo 0)"
assert "labelling uses --overwrite so an install.sh re-run on a labelled Node is a no-op instead of an error" \
  "$(grep -qF -- '--overwrite' "$LABEL_WORK/kubectl.log" && echo 1 || echo 0)"
assert "labelling reports success on the happy path" \
  "$(printf '%s' "$label_ok_out" | drain_grep -q 'labelled node-role.kubernetes.io/control-plane' && echo 1 || echo 0)"
assert_false "install does not add a control-plane NoSchedule taint (u7s is single-node-first; workloads must schedule on the only node)" \
  grep -qE 'kubectl.*taint|NoSchedule' <(awk '/^label_control_plane_node\(\) \{/{f=1} f&&!/^#/{print} f&&/^}$/{exit}' "$INSTALL")
touch "$LABEL_WORK/kubectl-fail"
if bash "$label_runner" "$LABEL_WORK" "$LOWER_HOST" > "$LABEL_WORK/fail.out" 2>&1; then
  assert "a Node that never accepts the label fails the install loudly (silent success would leave no control-plane-labelled Node)" 0
else
  assert "a Node that never accepts the label fails the install loudly (silent success would leave no control-plane-labelled Node)" \
    "$(grep -q 'could not label node' "$LABEL_WORK/fail.out" && echo 1 || echo 0)"
fi
assert "the control-plane install path calls label_control_plane_node exactly once, and join_cluster does not (joined workers must not carry the control-plane role)" \
  "$([ "$(grep -c '^label_control_plane_node || exit 1$' "$INSTALL")" = 1 ] && ! awk '/^join_cluster\(\) \{/{f=1} f{print} f&&/^}$/{exit}' "$INSTALL" | drain_grep -q label_control_plane_node && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Mutation self-check (CLAUDE.md rule 14): prove the --iface refusal assertion
# above would actually catch a reverted fix. Bypass the guard in a scratch
# copy of install.sh and rerun the exact mismatch scenario -- if the guard is
# gone, the mismatched --iface must instead win silently (IFACE=eth1 printed,
# no refusal), which is precisely the silent-override behavior the operator
# rejected in favor of refuse-loud.
# ---------------------------------------------------------------------------
MUTATED_PERSIST_INSTALL="$PERSIST_WORK/install-mutated.sh"
sed 's/elif \[ "\$IFACE" != "\$PERSISTED_IFACE" \]; then/elif false; then/' "$INSTALL" > "$MUTATED_PERSIST_INSTALL"
if diff -q "$INSTALL" "$MUTATED_PERSIST_INSTALL" > /dev/null 2>&1; then
  assert "mutation self-check: the --iface mismatch guard's condition line exists in install.sh to mutate (if this fails, the line was renamed/reshaped and this suite no longer exercises it)" 0
else
  MUTATED_PERSIST_RUNNER="$PERSIST_WORK/persist-check-mutated.sh"
  write_persist_config_check_runner "$MUTATED_PERSIST_INSTALL" "$MUTATED_PERSIST_RUNNER"
  mutated_persist_status=0
  mutated_persist_out="$(bash "$MUTATED_PERSIST_RUNNER" "$upgrade_mismatch_dir" 1 "node-a" "eth1" 2>&1)" || mutated_persist_status=$?
  assert "mutation self-check: with the --iface mismatch guard bypassed, a disagreeing --iface is wrongly allowed to silently win -- proving the refusal test above would fail if this fix were ever reverted" \
    "$([ "$mutated_persist_status" -eq 0 ] && printf '%s' "$mutated_persist_out" | drain_grep -q '^IFACE=eth1$' && echo 1 || echo 0)"
fi

# ---------------------------------------------------------------------------
# kubelet resolvConf: "" gives dnsPolicy Default pods (CoreDNS) nameserver
# 127.0.0.1, so CoreDNS forwards every external query to itself. kubeadm's
# rule: systemd-resolved active -> its non-stub file, else /etc/resolv.conf.
# ---------------------------------------------------------------------------
RESOLV_WORK="$(mktemp -d)"
trap 'rm -rf "$DETECT_WORK" "$WORKER_MODE_WORK" "$MANIFEST_WORK" "$PERSIST_WORK" "$RESOLV_WORK"' EXIT
mkdir -p "$RESOLV_WORK/bin-active" "$RESOLV_WORK/bin-inactive"
printf '#!/bin/sh\nexit 0\n' > "$RESOLV_WORK/bin-active/systemctl"
printf '#!/bin/sh\nexit 3\n' > "$RESOLV_WORK/bin-inactive/systemctl"
chmod +x "$RESOLV_WORK/bin-active/systemctl" "$RESOLV_WORK/bin-inactive/systemctl"
{
  echo 'STATE_DIR="$1"'
  awk '/^write_private\(\) \{$/,/^}$/' "$INSTALL"
  awk '/^write_kubelet_config_yaml\(\) \{$/,/^}$/' "$INSTALL"
  echo 'write_kubelet_config_yaml'
} > "$RESOLV_WORK/runner.sh"
mkdir -p "$RESOLV_WORK/out-active" "$RESOLV_WORK/out-inactive"
PATH="$RESOLV_WORK/bin-active:$PATH" bash "$RESOLV_WORK/runner.sh" "$RESOLV_WORK/out-active"
PATH="$RESOLV_WORK/bin-inactive:$PATH" bash "$RESOLV_WORK/runner.sh" "$RESOLV_WORK/out-inactive"
assert_true "with systemd-resolved active, kubelet resolvConf is its non-stub file so pods (and CoreDNS) get the real upstream, not the 127.0.0.53 stub" \
  grep -qxF 'resolvConf: /run/systemd/resolve/resolv.conf' "$RESOLV_WORK/out-active/kubelet-config.yaml"
assert_true "without systemd-resolved, kubelet resolvConf is /etc/resolv.conf (already the real upstream list)" \
  grep -qxF 'resolvConf: /etc/resolv.conf' "$RESOLV_WORK/out-inactive/kubelet-config.yaml"
assert_false "kubelet resolvConf must never be empty: CoreDNS would get nameserver 127.0.0.1 and forward queries to itself" \
  grep -qxF 'resolvConf: ""' "$RESOLV_WORK/out-active/kubelet-config.yaml" "$RESOLV_WORK/out-inactive/kubelet-config.yaml"

COREDNS_MANIFEST="$ROOT_DIR/manifests/coredns.yaml"
assert_true "CoreDNS forward block caps max_concurrent so a loop or upstream stall cannot spawn unbounded goroutines (OOM)" \
  awk '/forward \. \/etc\/resolv.conf \{/{f=1} f&&/max_concurrent 1000/{ok=1} /\}/{f=0} END{exit !ok}' "$COREDNS_MANIFEST"
assert_true "CoreDNS Corefile keeps the loop plugin (kubeadm default) so a self-forward config fails loudly instead of silently melting down" \
  awk '/^  Corefile: \|/{f=1; next} f&&/^[^ ]|^  [^ ]/{f=0} f&&/^ +loop$/{ok=1} END{exit !ok}' "$COREDNS_MANIFEST"

SET_RC="$ROOT_DIR/scripts/set-kubelet-resolvconf.sh"
printf 'address: 0.0.0.0\nresolvConf: ""\n' > "$RESOLV_WORK/kc-ok.yaml"
printf 'address: 0.0.0.0\n' > "$RESOLV_WORK/kc-missing.yaml"
assert_true "set-kubelet-resolvconf rewrites an existing resolvConf line so a golden image baked with \"\" stops self-forwarding" \
  bash -c 'PATH="$1/bin-inactive:$PATH" "$2" "$1/kc-ok.yaml" && grep -qxF "resolvConf: /etc/resolv.conf" "$1/kc-ok.yaml"' _ "$RESOLV_WORK" "$SET_RC"
assert_false "set-kubelet-resolvconf must exit non-zero when the config has no resolvConf line, else the sed no-ops silently and CoreDNS self-forwards" \
  env PATH="$RESOLV_WORK/bin-inactive:$PATH" "$SET_RC" "$RESOLV_WORK/kc-missing.yaml"

assert_false "install.sh unquoted heredoc bodies must not contain backticks: bash command-substitutes them and prints 'command not found' at install time" \
  awk '/<<-?[A-Za-z_]+$/{h=1; next} /^EOF$/{h=0} h&&/`/{bad=1} END{exit !bad}' "$INSTALL"

# Release payload scratch dirs must be disk-backed: on Ubuntu 26.04 /tmp is
# tmpfs, so extracting the tarball there OOMs the 1 GiB hosts u7s targets.
# Only discover_cluster_ca's small, public cluster-info scratch dir may stay on
# plain mktemp.
assert_true "install.sh payload dirs (download + stage) use mktemp_disk_dir, not tmpfs-backed mktemp -d, or install OOMs on 1 GiB hosts" \
  bash -c 'test "$(grep -c "mktemp -d" "$1")" -eq 2 && grep -q "DOWNLOAD_DIR=\"\$(mktemp_disk_dir)\"" "$1" && grep -q "STAGE_DIR=\"\$(mktemp_disk_dir)\"" "$1"' _ "$INSTALL"
MKDISK_RUNNER="$(mktemp)"
{
  echo 'set -euo pipefail'
  awk '/^mktemp_disk_dir\(\) \{/,/^\}/' "$INSTALL"
  echo 'd="$(mktemp_disk_dir)"; trap "rm -rf $d" EXIT; findmnt -n -o FSTYPE -T "$d"'
} > "$MKDISK_RUNNER"
if command -v findmnt >/dev/null 2>&1 && [ -d /var/tmp ]; then
  assert_false "mktemp_disk_dir must not return a tmpfs/ramfs path (RAM-backed extraction OOMs 1 GiB hosts)" \
    bash -c 'bash "$1" | drain_grep -qE "^(tmpfs|ramfs)$"' _ "$MKDISK_RUNNER"
fi
rm -f "$MKDISK_RUNNER"

# ---------------------------------------------------------------------------
# Join tokens: Secret-backed, 24h, minted without an apiserver restart; the
# joiner discovers the CA through cluster-info (JWS + SPKI hash pin) and never
# receives or sends a private key. Functions are extracted from install.sh's
# own source and run against stubbed kubectl/curl, with GNU-only base64 -w0 and
# date -d shimmed so the logic runs on a macOS host too.
# ---------------------------------------------------------------------------
JOIN_WORK="$(mktemp -d)"
trap 'rm -rf "$DETECT_WORK" "$WORKER_MODE_WORK" "$JOIN_WORK"' EXIT

write_join_runner() {
  local runner="$1" body="$2"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo 'STATE_DIR="$1"; JOIN_SERVER="https://cp.example:6443"; CA_CERT_HASH="${CA_CERT_HASH:-}"; JOIN_TOKEN="${JOIN_TOKEN:-}"'
    echo 'base64() { local a=() x; if ! command base64 -w0 </dev/null >/dev/null 2>&1; then for x in "$@"; do [ "$x" = -w0 ] || a+=("$x"); done; set -- ${a[@]+"${a[@]}"}; fi; command base64 "$@"; }'
    echo 'date() { if [ "$1" = -u ] && [ "$2" = -d ] && ! command date -u -d @0 +%s >/dev/null 2>&1; then command date -u -r "${3#@}" "${@:4}"; else command date "$@"; fi; }'
    echo 'sleep() { :; }'
    echo 'ensure_jq() { :; }'
    echo 'CONFIG_FILE="$STATE_DIR/config"; DEFAULT_SERVICE_CIDR=10.96.0.0/12'
    grep '^JOIN_TOKEN_TTL_SECONDS=' "$INSTALL"
    for fn in ipv4_to_int int_to_ipv4 ip6_to_hex ip6_hex_to_str ip6_mask_hex ip6_prefix_equal ip6_add_hex parse_cidr parse_cidr_list cidrs_overlap kcm_node_cidr_mask_flags default_cluster_dns cluster_families_from_cidrs generate_node_csr issue_cp_kubelet_identity current_client_cert worker_enable_ipv6_forwarding wait_for_joined_node b64url hmac_pad hmac_sha256 cluster_info_ca_pem discover_cluster_ca read_join_token rand_alnum mint_join_token; do
      awk "/^${fn}\\(\\) \\{/,/^\\}/" "$INSTALL"
    done
    echo "$body"
  } > "$runner"
}

JOIN_CA_DIR="$JOIN_WORK/cp-state"
mkdir -p "$JOIN_CA_DIR"
openssl ecparam -name prime256v1 -genkey -noout -out "$JOIN_WORK/ca.key"
openssl req -x509 -new -key "$JOIN_WORK/ca.key" -subj "/CN=u7s-test-ca" -days 2 -out "$JOIN_CA_DIR/ca.pem" 2>/dev/null
touch "$JOIN_CA_DIR/kubeconfig"
EXPECTED_CA_HASH="sha256:$(openssl x509 -in "$JOIN_CA_DIR/ca.pem" -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 | sed 's/^.* //')"

MINT_RUNNER="$JOIN_WORK/mint.sh"
write_join_runner "$MINT_RUNNER" '
kubectl() {
  printf "%s\n" "$*" >> "$STATE_DIR/kubectl-argv"
  case "$*" in
    *"config view"*) printf "https://cp.example:6443" ;;
    *"create -f -"*) cat > "$STATE_DIR/created-secret.json" ;;
  esac
}
systemctl() { echo "$*" >> "$STATE_DIR/systemctl-calls"; }
mint_join_token'
mint_out="$(bash "$MINT_RUNNER" "$JOIN_CA_DIR" 2>&1)" || {
  echo "FAIL: mint runner crashed, so no mint assertion can run: $mint_out"
  exit 1
}
SECRET_JSON="$JOIN_CA_DIR/created-secret.json"
mint_field() { jq -r ".stringData[\"$1\"]" "$SECRET_JSON"; }

JOIN_CA_DIR_CUSTOM="$JOIN_WORK/cp-state-custom"
cp -R "$JOIN_CA_DIR" "$JOIN_CA_DIR_CUSTOM"
printf 'CLUSTER_DNS="fd00:96::a"\nSERVICE_CIDR="fd00:96::/108,10.96.0.0/12"\n' > "$JOIN_CA_DIR_CUSTOM/config"
mint_custom_out="$(bash "$MINT_RUNNER" "$JOIN_CA_DIR_CUSTOM" 2>&1)"
assert "the join command carries no network flags even for a non-default dual-stack cluster: the worker reads DNS and families from the cluster, so a forgotten or stale flag cannot make it single-stack" \
  "$(printf '%s%s' "$mint_out" "$mint_custom_out" | drain_grep -qE -- '--cluster-dns|--cluster-ip-families' && echo 0 || echo 1)"

mint_release_out="$(DEFAULT_TARBALL_URL=https://example.invalid/u7s.tar.gz bash "$MINT_RUNNER" "$JOIN_CA_DIR_CUSTOM" 2>&1)"
assert "the join hint asks for --tarball only when the script has no baked release URL (a release copy fetches its own tarball, so a worker told to supply one follows the wrong recipe)" \
  "$(printf '%s' "$mint_out" | drain_grep -qF -- '--tarball <path>' && ! printf '%s' "$mint_release_out" | drain_grep -qF -- '--tarball' && echo 1 || echo 0)"

assert "mint creates a bootstrap.kubernetes.io/token Secret named bootstrap-token-<id> in kube-system -- the type and name are what the apiserver authenticator, tokencleaner and bootstrapsigner key on, so a wrong shape means a minted token no node can use" \
  "$([ "$(jq -r .type "$SECRET_JSON")" = bootstrap.kubernetes.io/token ] && [ "$(jq -r .metadata.namespace "$SECRET_JSON")" = kube-system ] && [ "$(jq -r .metadata.name "$SECRET_JSON")" = "bootstrap-token-$(mint_field token-id)" ] && echo 1 || echo 0)"
assert "mint enables authentication AND signing usage -- without signing the joiner cannot verify cluster-info, without authentication the token is rejected" \
  "$([ "$(mint_field usage-bootstrap-authentication)" = true ] && [ "$(mint_field usage-bootstrap-signing)" = true ] && echo 1 || echo 0)"
exp_epoch="$(date -u -j -f '%Y-%m-%dT%H:%M:%SZ' "$(mint_field expiration)" +%s 2>/dev/null || date -u -d "$(mint_field expiration)" +%s)"
now_epoch="$(date +%s)"
assert "mint sets expiration to now+24h (a leaked, never-used join token must stop working by itself within a day)" \
  "$([ "$exp_epoch" -ge $(( now_epoch + 86400 - 120 )) ] && [ "$exp_epoch" -le $(( now_epoch + 86400 + 120 )) ] && echo 1 || echo 0)"
assert "mint never restarts the apiserver (a restart drops every in-flight request cluster-wide for each node added)" \
  "$([ ! -e "$JOIN_CA_DIR/systemctl-calls" ] && echo 1 || echo 0)"
assert "mint writes no static token-auth-file (a file entry never expires and is never consumed, so a leaked token would join nodes forever)" \
  "$([ ! -e "$JOIN_CA_DIR/token-auth-file" ] && echo 1 || echo 0)"
assert "mint passes the Secret to kubectl on stdin, never argv (token secret visible to every local user via ps otherwise)" \
  "$(grep -qF "$(mint_field token-secret)" "$JOIN_CA_DIR/kubectl-argv" && echo 0 || echo 1)"
mint_token="$(mint_field token-id).$(mint_field token-secret)"
assert "mint token id is 6 and secret 16 chars of [a-z0-9] (the apiserver rejects any other shape, so a mint outside it makes every join fail)" \
  "$(grep -qE '^[a-z0-9]{6}\.[a-z0-9]{16}$' <<<"$mint_token" && echo 1 || echo 0)"
MANY_RUNNER="$JOIN_WORK/many.sh"
write_join_runner "$MANY_RUNNER" '
kubectl() {
  case "$*" in
    *"config view"*) printf "https://cp.example:6443" ;;
    *"create -f -"*) cat >> "$STATE_DIR/many-secrets.jsonl" ;;
  esac
}
for _ in $(seq 300); do mint_join_token; done >/dev/null'
many_state="$JOIN_WORK/cp-state-many"
cp -R "$JOIN_CA_DIR" "$many_state"
bash "$MANY_RUNNER" "$many_state" >/dev/null 2>&1
many_secrets="$(jq -r '.stringData["token-secret"]' "$many_state/many-secrets.jsonl")"
many_ids="$(jq -r '.stringData["token-id"]' "$many_state/many-secrets.jsonl")"
assert "300 mints all yield a 16-char [a-z0-9] secret and 6-char [a-z0-9] id" \
  "$([ "$(printf '%s\n' "$many_secrets" | grep -cE '^[a-z0-9]{16}$')" = 300 ] && [ "$(printf '%s\n' "$many_ids" | grep -cE '^[a-z0-9]{6}$')" = 300 ] && echo 1 || echo 0)"
assert "every one of the 36 alphabet chars shows up in the minted secrets (a hex-only alphabet leaves the secret at 64 bits, brute-forceable offline via the HS256 cluster-info signature)" \
  "$([ "$(printf '%s' "$many_secrets" | fold -w1 | sort -u | grep -c '[a-z0-9]')" = 36 ] && echo 1 || echo 0)"
assert "nearly every minted secret holds a non-hex char (hex-only output means rand -hex crept back)" \
  "$([ "$(printf '%s\n' "$many_secrets" | grep -c '[g-z]')" -ge 295 ] && echo 1 || echo 0)"
assert "mint prints the CA pin matching the cluster CA's SPKI hash in the join command, so the operator never has to compute it" \
  "$(printf '%s' "$mint_out" | drain_grep -qF -- "--ca-cert-hash $EXPECTED_CA_HASH" && echo 1 || echo 0)"
assert "the printed join command carries no token (a token in the command line lands in shell history and ps); the token is printed once, separately" \
  "$(printf '%s\n' "$mint_out" | grep -F 'install.sh --join' | drain_grep -qF "$mint_token" && echo 0 || { printf '%s' "$mint_out" | drain_grep -qF "$mint_token" && echo 1 || echo 0; })"
assert_false "install.sh no longer passes --token-auth-file to the apiserver unit (static tokens survive restarts forever and cannot be revoked without editing a file)" \
  grep -q -- '--token-auth-file \$STATE_DIR' "$INSTALL"
assert_false "no join artifact exists any more: nothing in install.sh packs a serving private key into a base64(JSON) blob passed on a command line" \
  grep -qE 'servingKey|artifact' "$INSTALL"
assert_false "the join script no longer generates a serving key/CSR or asks an operator to approve one: the approver checks SANs against the Node, which only exists after the kubelet starts, so a pre-start CSR deadlocks the join" \
  grep -qE 'request_serving_cert|join-serving|certificate approve' "$INSTALL"

# Worker kubelet config: serverTLSBootstrap and no static serving cert; the
# control-plane kubelet keeps its minted cert.
WORKER_CFG_RUNNER="$JOIN_WORK/cfg.sh"
{
  echo 'STATE_DIR="$1"'
  echo 'systemctl() { return 3; }'
  awk '/^write_private\(\) \{$/,/^}$/' "$INSTALL"
  awk '/^write_kubelet_config_yaml\(\) \{$/,/^}$/' "$INSTALL"
  echo 'write_kubelet_config_yaml'
} > "$WORKER_CFG_RUNNER"
mkdir -p "$JOIN_WORK/cfg-worker" "$JOIN_WORK/cfg-cp"
bash "$WORKER_CFG_RUNNER" "$JOIN_WORK/cfg-worker" 1
bash "$WORKER_CFG_RUNNER" "$JOIN_WORK/cfg-cp" 0
assert_true "a worker's kubelet sets serverTLSBootstrap so it files its own serving CSR once registered (the join cannot request one before the Node exists)" \
  grep -qxF 'serverTLSBootstrap: true' "$JOIN_WORK/cfg-worker/kubelet-config.yaml"
assert_false "a worker's kubelet config has no tlsCertFile/tlsPrivateKeyFile (a missing file stops the kubelet from starting, and a stale one would be served instead of the issued cert)" \
  grep -qE '^tls(Cert|PrivateKey)File:' "$JOIN_WORK/cfg-worker/kubelet-config.yaml"
assert_true "the control-plane kubelet also requests its serving cert by CSR (a static file is never renewed, so kubectl logs/exec would die when it expires)" \
  grep -qxF 'serverTLSBootstrap: true' "$JOIN_WORK/cfg-cp/kubelet-config.yaml"
assert_false "the control-plane kubelet config has no static tlsCertFile/tlsPrivateKeyFile" \
  grep -qE '^tls(Cert|PrivateKey)File:' "$JOIN_WORK/cfg-cp/kubelet-config.yaml"
assert_true "the control-plane kubelet rotates its own client cert (a node identity that never renews is a time bomb at cert expiry)" \
  grep -qxF 'rotateCertificates: true' "$JOIN_WORK/cfg-cp/kubelet-config.yaml"

# ---------------------------------------------------------------------------
# A compromised control-plane kubelet must not be cluster-admin: it runs on its
# own system:node:<name> client cert, never the admin kubeconfig, so the Node
# authorizer / NodeRestriction apply to it.
# ---------------------------------------------------------------------------
assert_false "the control-plane kubelet.service must not be handed the admin kubeconfig (system:masters would bypass the Node authorizer and NodeRestriction, and the admin cert never rotates)" \
  grep -qF -- '--kubeconfig=$STATE_DIR/kubeconfig' <<<"$kubelet_cp_block"
assert_true "the control-plane kubelet.service uses the dedicated node kubeconfig" \
  grep -qF -- '--kubeconfig=$STATE_DIR/kubelet-kubeconfig' <<<"$kubelet_cp_block"

CPID_DIR="$JOIN_WORK/cp-identity"
mkdir -p "$CPID_DIR"
cp "$JOIN_CA_DIR/ca.pem" "$CPID_DIR/ca.pem"
touch "$CPID_DIR/kubeconfig"
CPID_RUNNER="$JOIN_WORK/cpid.sh"
write_join_runner "$CPID_RUNNER" '
NODE_NAME=cp1
STAGE_DIR="$STATE_DIR/stage"; mkdir -p "$STAGE_DIR"
cat > "$STAGE_DIR/u7s-apiserver" <<'"'"'STUB'"'"'
#!/usr/bin/env bash
[ "$1" = node-csr ] && [ "$2" = --node-name ] && [ "$4" = --key-out ] && [ "$6" = --csr-out ] || exit 2
openssl ecparam -name prime256v1 -genkey -noout -out "$5"
openssl req -new -key "$5" -subj "/O=system:nodes/CN=system:node:$3" -out "$7"
STUB
chmod +x "$STAGE_DIR/u7s-apiserver"
kubectl() {
  printf "%s\n" "$*" >> "$STATE_DIR/kubectl-argv"
  case "$*" in
    *"config view"*) printf "https://cp.example:6443" ;;
    *"create -f -"*) cat > "$STATE_DIR/created-csr.json" ;;
    *"get csr"*)
      jq -r .spec.request "$STATE_DIR/created-csr.json" | command base64 -d > "$STATE_DIR/stub.csr"
      openssl x509 -req -in "$STATE_DIR/stub.csr" -CA "$STATE_DIR/ca.pem" -CAkey "$CPID_CA_KEY" -CAcreateserial -days 1 -out "$STATE_DIR/stub.crt" 2>/dev/null
      command base64 < "$STATE_DIR/stub.crt" | tr -d "\n" ;;
  esac
}
issue_cp_kubelet_identity'
cpid_out="$(CPID_CA_KEY="$JOIN_WORK/ca.key" bash "$CPID_RUNNER" "$CPID_DIR" 2>&1)" || {
  echo "FAIL: control-plane identity runner crashed: $cpid_out"
  exit 1
}
cpid_csr_subject="$(openssl req -in "$CPID_DIR/stub.csr" -noout -subject 2>/dev/null)"
assert "the control-plane kubelet CSR asks for CN=system:node:<name> in O=system:nodes (the identity the Node authorizer recognises)" \
  "$(printf '%s' "$cpid_csr_subject" | drain_grep -q 'system:node:cp1' && printf '%s' "$cpid_csr_subject" | drain_grep -q 'system:nodes' && echo 1 || echo 0)"
assert "the control-plane kubelet CSR uses the kubelet-client signer, the only one csrapproving auto-approves for nodes" \
  "$([ "$(jq -r .spec.signerName "$CPID_DIR/created-csr.json")" = kubernetes.io/kube-apiserver-client-kubelet ] && echo 1 || echo 0)"
assert "the node kubeconfig points at the issued kubelet client cert/key, not the admin cert" \
  "$(grep -qF "client-certificate: $CPID_DIR/kubelet-client.crt" "$CPID_DIR/kubelet-kubeconfig" && ! grep -q 'admin' "$CPID_DIR/kubelet-kubeconfig" && echo 1 || echo 0)"
assert "the node kubeconfig is not world-readable (it holds a node credential)" \
  "$([ "$(stat -c %a "$CPID_DIR/kubelet-kubeconfig" 2>/dev/null || stat -f %Lp "$CPID_DIR/kubelet-kubeconfig")" = 600 ] && echo 1 || echo 0)"
cpid_csr_before="$(grep -c 'create -f -' "$CPID_DIR/kubectl-argv")"
CPID_CA_KEY="$JOIN_WORK/ca.key" bash "$CPID_RUNNER" "$CPID_DIR" >/dev/null 2>&1 || true
assert "a re-run keeps the existing valid identity instead of issuing another CSR (kubelet may already have rotated it)" \
  "$([ "$(grep -c 'create -f -' "$CPID_DIR/kubectl-argv")" -eq "$cpid_csr_before" ] && echo 1 || echo 0)"
openssl req -x509 -new -key "$CPID_DIR/kubelet-client.key" -subj "/CN=old-ca-issued" -days 30 -out "$CPID_DIR/kubelet-client.crt" 2>/dev/null
CPID_CA_KEY="$JOIN_WORK/ca.key" bash "$CPID_RUNNER" "$CPID_DIR" >/dev/null 2>&1 || true
assert "a re-run re-issues the identity when the stored cert does not chain to the current CA (a restored/reset CA would otherwise leave the kubelet on a cert the apiserver rejects)" \
  "$([ "$(grep -c 'create -f -' "$CPID_DIR/kubectl-argv")" -eq $((cpid_csr_before + 1)) ] && echo 1 || echo 0)"
FLAGS_RUNNER="$JOIN_WORK/flags.sh"
{
  awk '/^kubelet_round2_flags\(\) \{$/,/^}$/' "$INSTALL"
  echo 'kubelet_round2_flags "$@"'
} > "$FLAGS_RUNNER"
assert_false "no kubelet may disable RotateKubeletServerCertificate, which serverTLSBootstrap needs to rotate its serving cert" \
  bash -c 'bash "$1" 1.37 | drain_grep -q RotateKubeletServerCertificate' _ "$FLAGS_RUNNER"

# The join succeeds only when the Node is Ready AND the kubelet-filed serving
# CSR is approved and issued.
WAIT_RUNNER="$JOIN_WORK/wait.sh"
write_join_runner "$WAIT_RUNNER" '
NODE_NAME=n1; JOIN_STARTED_AT=2026-10-16T10:00:00Z
sleep() { :; }
worker_enable_ipv6_forwarding() { printf "%s\n" "$1" >> "$STATE_DIR/fwd.log"; }
curl() {
  case "$*" in
    *"/api/v1/nodes/n1"*)
      n=$(( $(cat "$STATE_DIR/node-gets" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$STATE_DIR/node-gets"
      if [ "$n" -ge 4 ] && [ -n "${NODE_JSON_LATE:-}" ]; then printf "%s" "$NODE_JSON_LATE"; else printf "%s" "$NODE_JSON"; fi ;;
    *certificatesigningrequests*) printf "%s" "$CSR_JSON" ;;
  esac
}
wait_for_joined_node'
READY_NODE='{"spec":{"podCIDRs":["10.244.1.0/24"]},"status":{"conditions":[{"type":"Ready","status":"True"}]}}'
READY_NO_CIDR_NODE='{"spec":{},"status":{"conditions":[{"type":"Ready","status":"True"}]}}'
READY_DUAL_NODE='{"spec":{"podCIDRs":["10.244.1.0/24","fd00:244:0:1::/64"]},"status":{"conditions":[{"type":"Ready","status":"True"}]}}'
NOTREADY_NODE='{"status":{"conditions":[{"type":"Ready","status":"False"}]}}'
ISSUED_CSR='{"items":[{"spec":{"signerName":"kubernetes.io/kubelet-serving","username":"system:node:n1"},"metadata":{"creationTimestamp":"2026-10-16T10:00:05Z"},"status":{"certificate":"Q0VSVA==","conditions":[{"type":"Approved"}]}}]}'
PENDING_CSR='{"items":[{"spec":{"signerName":"kubernetes.io/kubelet-serving","username":"system:node:n1"},"metadata":{"creationTimestamp":"2026-10-16T10:00:05Z"},"status":{}}]}'
CLIENT_ONLY_CSR='{"items":[{"spec":{"signerName":"kubernetes.io/kube-apiserver-client-kubelet","username":"system:node:n1"},"metadata":{"creationTimestamp":"2026-10-16T10:00:05Z"},"status":{"certificate":"Q0VSVA==","conditions":[{"type":"Approved"}]}}]}'
run_wait() { rm -f "$JOIN_WORK/node-gets" "$JOIN_WORK/fwd.log"; NODE_JSON="$1" CSR_JSON="$2" NODE_JSON_LATE="${3:-}" bash "$WAIT_RUNNER" "$JOIN_WORK" 2>&1; }
ok_status=0; run_wait "$READY_NODE" "$ISSUED_CSR" >/dev/null || ok_status=$?
assert "join succeeds when the Node is Ready and its kubelet-serving CSR is approved and issued" \
  "$([ "$ok_status" -eq 0 ] && echo 1 || echo 0)"
assert "the join poll hands the Node it fetched to the IPv6-forwarding check (a worker joined to a dual-stack cluster otherwise routes no IPv6)" \
  "$([ "$(head -n1 "$JOIN_WORK/fwd.log" 2>/dev/null)" = "$READY_NODE" ] && echo 1 || echo 0)"
nocidr_status=0; run_wait "$READY_NO_CIDR_NODE" "$ISSUED_CSR" >/dev/null || nocidr_status=$?
assert "join does not report success while the Node has no podCIDRs, even if Ready and the serving cert is issued (its forwarding would be decided from an incomplete Node)" \
  "$([ "$nocidr_status" -ne 0 ] && echo 1 || echo 0)"
late_status=0; run_wait "$READY_NO_CIDR_NODE" "$ISSUED_CSR" "$READY_DUAL_NODE" >/dev/null || late_status=$?
assert "the join poll keeps reading the Node after Ready until podCIDRs appear, and forwards on the later v6 podCIDR (stopping at Ready would skip IPv6 forwarding permanently)" \
  "$([ "$late_status" -eq 0 ] && tail -n1 "$JOIN_WORK/fwd.log" | drain_grep -qF 'fd00:244:0:1::/64' && echo 1 || echo 0)"
pend_status=0; pend_out="$(run_wait "$READY_NODE" "$PENDING_CSR")" || pend_status=$?
assert "join fails loud with recovery text when the serving CSR stays Pending (logs/exec would be broken on a node reported as joined)" \
  "$([ "$pend_status" -ne 0 ] && printf '%s' "$pend_out" | drain_grep -q 'mint a new token' && echo 1 || echo 0)"
nr_status=0; run_wait "$NOTREADY_NODE" "$ISSUED_CSR" >/dev/null || nr_status=$?
assert "join fails when the Node never becomes Ready even though the serving cert was issued" \
  "$([ "$nr_status" -ne 0 ] && echo 1 || echo 0)"
cl_status=0; run_wait "$READY_NODE" "$CLIENT_ONLY_CSR" >/dev/null || cl_status=$?
assert "the issued client-cert CSR does not count as the serving certificate" \
  "$([ "$cl_status" -ne 0 ] && echo 1 || echo 0)"
STALE_CSR='{"items":[{"spec":{"signerName":"kubernetes.io/kubelet-serving","username":"system:node:n1"},"metadata":{"creationTimestamp":"2026-10-15T09:00:00Z"},"status":{"certificate":"Q0VSVA==","conditions":[{"type":"Approved"}]}}]}'
stale_status=0; run_wait "$READY_NODE" "$STALE_CSR" >/dev/null || stale_status=$?
assert "a serving CSR issued to an earlier join of the same node name does not satisfy this join (a stale CSR would report a join as successful before the new kubelet's own serving cert exists)" \
  "$([ "$stale_status" -ne 0 ] && echo 1 || echo 0)"
MIXED_CSR='{"items":[{"spec":{"signerName":"kubernetes.io/kubelet-serving","username":"system:node:n1"},"metadata":{"creationTimestamp":"2026-10-15T09:00:00Z"},"status":{"certificate":"Q0VSVA==","conditions":[{"type":"Approved"}]}},{"spec":{"signerName":"kubernetes.io/kubelet-serving","username":"system:node:n1"},"metadata":{"creationTimestamp":"2026-10-16T10:00:05Z"},"status":{"certificate":"Q0VSVA==","conditions":[{"type":"Approved"}]}}]}'
mixed_status=0; run_wait "$READY_NODE" "$MIXED_CSR" >/dev/null || mixed_status=$?
assert "a stale serving CSR beside this join's own issued one does not block the join (a re-joined node name keeps its old CSR objects)" \
  "$([ "$mixed_status" -eq 0 ] && echo 1 || echo 0)"
assert_true "join_cluster records the apiserver's creationTimestamp of its client CSR as the lower bound for the serving CSR wait" \
  grep -qF 'JOIN_STARTED_AT="$(curl' "$INSTALL"

# Token input: flag, "-" and absent all work; stdin keeps the secret off argv.
TOKEN_RUNNER="$JOIN_WORK/token.sh"
write_join_runner "$TOKEN_RUNNER" 'read_join_token'
GOOD_TOKEN="abcdef.0123456789abcdef"
assert "join reads the token from stdin when --token is '-' (keeps it out of ps, /proc/<pid>/cmdline and shell history)" \
  "$([ "$(printf '%s\n' "$GOOD_TOKEN" | JOIN_TOKEN=- bash "$TOKEN_RUNNER" "$JOIN_WORK" 2>&1)" = "$GOOD_TOKEN" ] && echo 1 || echo 0)"
assert "join reads the token from stdin when --token is absent" \
  "$([ "$(printf '%s\n' "$GOOD_TOKEN" | bash "$TOKEN_RUNNER" "$JOIN_WORK" 2>&1)" = "$GOOD_TOKEN" ] && echo 1 || echo 0)"
assert "join accepts the token directly from the --token flag value" \
  "$([ "$(JOIN_TOKEN=$GOOD_TOKEN bash "$TOKEN_RUNNER" "$JOIN_WORK" </dev/null 2>&1)" = "$GOOD_TOKEN" ] && echo 1 || echo 0)"
bad_status=0
printf 'not-a-token\n' | bash "$TOKEN_RUNNER" "$JOIN_WORK" >/dev/null 2>&1 || bad_status=$?
assert "a malformed token is rejected before any network call" \
  "$([ "$bad_status" -ne 0 ] && echo 1 || echo 0)"
empty_status=0
empty_out="$(bash "$TOKEN_RUNNER" "$JOIN_WORK" </dev/null 2>&1)" || empty_status=$?
assert "empty non-TTY stdin fails with a clear 'no join token' message instead of a silent set -e exit (an unattended join otherwise dies with no explanation)" \
  "$([ "$empty_status" -ne 0 ] && printf '%s' "$empty_out" | drain_grep -q 'no join token on stdin' && echo 1 || echo 0)"

# Discovery: the cluster-info JWS must verify under the token and the CA must
# match the pinned hash -- either failing means trusting an impostor endpoint.
b64u() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
DISCOVER_KUBECONFIG="$(printf 'apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: %s\n    server: https://cp.example:6443\n  name: ""\n' "$(openssl base64 -A -in "$JOIN_CA_DIR/ca.pem")")"
sign_cluster_info() {
  local secret="$1" hdr payload
  hdr="$(printf '{"alg":"HS256","kid":"abcdef"}' | b64u)"
  payload="$(printf '%s\n' "$DISCOVER_KUBECONFIG" | b64u)"
  printf '%s..%s' "$hdr" "$(printf '%s.%s' "$hdr" "$payload" | openssl dgst -sha256 -hmac "$secret" -binary | b64u)"
}
write_cluster_info() {
  jq -n --arg kc "$DISCOVER_KUBECONFIG
" --arg jws "$1" '{data: {kubeconfig: $kc, "jws-kubeconfig-abcdef": $jws}}' > "$JOIN_WORK/cluster-info.json"
}
DISCOVER_RUNNER="$JOIN_WORK/discover.sh"
write_join_runner "$DISCOVER_RUNNER" '
curl() { cat "$CLUSTER_INFO"; }
discover_cluster_ca abcdef "$TOKEN_SECRET"'
export CLUSTER_INFO="$JOIN_WORK/cluster-info.json"

write_cluster_info "$(sign_cluster_info 0123456789abcdef)"
worker_state="$JOIN_WORK/worker-ok"; mkdir -p "$worker_state"
ok_status=0
TOKEN_SECRET=0123456789abcdef CA_CERT_HASH="$EXPECTED_CA_HASH" bash "$DISCOVER_RUNNER" "$worker_state" >/dev/null 2>&1 || ok_status=$?
assert "discovery with a validly signed cluster-info and the right CA hash trusts and stores the CA" \
  "$([ "$ok_status" -eq 0 ] && cmp -s "$worker_state/ca.pem" "$JOIN_CA_DIR/ca.pem" && echo 1 || echo 0)"

# CA succession: cluster-info carries a bundle. The pin may match any cert in it
# (kubeadm semantics) and the joiner must store ALL of them, or a node joined during
# the overlap would reject leaves issued by the successor CA.
openssl ecparam -name prime256v1 -genkey -noout -out "$JOIN_WORK/ca2.key"
openssl req -x509 -new -key "$JOIN_WORK/ca2.key" -subj "/CN=u7s-test-ca-2" -days 2 -out "$JOIN_WORK/ca2.pem" 2>/dev/null
cat "$JOIN_CA_DIR/ca.pem" "$JOIN_WORK/ca2.pem" > "$JOIN_WORK/bundle.pem"
CA2_HASH="sha256:$(openssl x509 -in "$JOIN_WORK/ca2.pem" -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 | sed 's/^.* //')"
SINGLE_CA_KUBECONFIG="$DISCOVER_KUBECONFIG"
DISCOVER_KUBECONFIG="$(printf 'apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: %s\n    server: https://cp.example:6443\n  name: ""\n' "$(openssl base64 -A -in "$JOIN_WORK/bundle.pem")")"
write_cluster_info "$(sign_cluster_info 0123456789abcdef)"
for pin in "$EXPECTED_CA_HASH" "$CA2_HASH"; do
  bundle_state="$JOIN_WORK/worker-bundle-${pin##*:}"; mkdir -p "$bundle_state"
  bundle_status=0
  TOKEN_SECRET=0123456789abcdef CA_CERT_HASH="$pin" bash "$DISCOVER_RUNNER" "$bundle_state" >/dev/null 2>&1 || bundle_status=$?
  assert "discovery of a two-CA bundle pinned to ${pin:7:12}... stores both CAs, so a joined node verifies leaves from either" \
    "$([ "$bundle_status" -eq 0 ] && cmp -s "$bundle_state/ca.pem" "$JOIN_WORK/bundle.pem" && echo 1 || echo 0)"
done
bundle_wrong_state="$JOIN_WORK/worker-bundle-wrong"; mkdir -p "$bundle_wrong_state"
bundle_wrong_status=0
TOKEN_SECRET=0123456789abcdef CA_CERT_HASH="sha256:$(printf '0%.0s' $(seq 1 64))" bash "$DISCOVER_RUNNER" "$bundle_wrong_state" >/dev/null 2>&1 || bundle_wrong_status=$?
assert "discovery refuses a bundle none of whose certs match --ca-cert-hash" \
  "$([ "$bundle_wrong_status" -ne 0 ] && [ ! -e "$bundle_wrong_state/ca.pem" ] && echo 1 || echo 0)"
DISCOVER_KUBECONFIG="$SINGLE_CA_KUBECONFIG"
write_cluster_info "$(sign_cluster_info 0123456789abcdef)"

wrong_sig_state="$JOIN_WORK/worker-wrong-sig"; mkdir -p "$wrong_sig_state"
wrong_sig_status=0
TOKEN_SECRET=ffffffffffffffff CA_CERT_HASH="$EXPECTED_CA_HASH" bash "$DISCOVER_RUNNER" "$wrong_sig_state" >/dev/null 2>&1 || wrong_sig_status=$?
assert "discovery refuses cluster-info whose JWS does not verify under the token -- an impostor endpoint cannot hand the joiner its own CA (and with it, the token)" \
  "$([ "$wrong_sig_status" -ne 0 ] && [ ! -e "$wrong_sig_state/ca.pem" ] && echo 1 || echo 0)"

wrong_hash_state="$JOIN_WORK/worker-wrong-hash"; mkdir -p "$wrong_hash_state"
wrong_hash_status=0
TOKEN_SECRET=0123456789abcdef CA_CERT_HASH="sha256:$(printf '0%.0s' $(seq 1 64))" bash "$DISCOVER_RUNNER" "$wrong_hash_state" >/dev/null 2>&1 || wrong_hash_status=$?
assert "discovery refuses a CA that does not match --ca-cert-hash even when the signature verifies (a stolen token must not be enough to substitute the CA)" \
  "$([ "$wrong_hash_status" -ne 0 ] && [ ! -e "$wrong_hash_state/ca.pem" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Upgrade in place: a joined worker re-runs install.sh with no token, and the
# control plane re-runs it without re-minting its CA / service-account keys.
# ---------------------------------------------------------------------------
UPG_WORK="$(mktemp -d)"
trap 'rm -rf "$DETECT_WORK" "$WORKER_MODE_WORK" "$JOIN_WORK" "$UPG_WORK"' EXIT

write_upgrade_runner() {
  local runner="$1" body="$2"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo 'STATE_DIR="$1"; NODE_NAME=n1'
    echo 'sleep() { :; }'
    for fn in current_client_cert verify_worker_identity worker_api_get worker_upgrade_ipv6_forwarding worker_ready_heartbeat client_cert_fingerprint wait_for_upgraded_worker cp_identity_fingerprint verify_cp_identity_preserved; do
      awk "/^${fn}\\(\\) \\{/,/^\\}/" "$INSTALL"
    done
    echo "$body"
  } > "$runner"
}

# A cert whose notAfter is in the past, and a valid one, sharing one key.
UPG_KEY="$UPG_WORK/client.key"
openssl ecparam -name prime256v1 -genkey -noout -out "$UPG_KEY"
openssl req -new -key "$UPG_KEY" -subj "/O=system:nodes/CN=system:node:n1" -out "$UPG_WORK/client.csr"
openssl x509 -req -in "$UPG_WORK/client.csr" -CA "$JOIN_CA_DIR/ca.pem" -CAkey "$JOIN_WORK/ca.key" -CAcreateserial -days 1 -out "$UPG_WORK/valid.crt" 2>/dev/null
openssl req -x509 -new -key "$UPG_KEY" -subj "/CN=valid" -days 30 -out "$UPG_WORK/foreign-ca.crt" 2>/dev/null
mkdir -p "$UPG_WORK/ca"
: > "$UPG_WORK/ca/index.txt"
echo 01 > "$UPG_WORK/ca/serial"
cat > "$UPG_WORK/ca.cnf" <<EOF
[ca]
default_ca = d
[d]
database = $UPG_WORK/ca/index.txt
new_certs_dir = $UPG_WORK/ca
serial = $UPG_WORK/ca/serial
default_md = sha256
policy = p
unique_subject = no
[p]
commonName = supplied
EOF
openssl ca -config "$UPG_WORK/ca.cnf" -selfsign -keyfile "$UPG_KEY" -in "$UPG_WORK/client.csr" \
  -startdate 20200101000000Z -enddate 20200102000000Z -batch -notext -out "$UPG_WORK/expired.crt" >/dev/null 2>&1
openssl ca -config "$UPG_WORK/ca.cnf" -selfsign -keyfile "$UPG_KEY" -in "$UPG_WORK/client.csr" \
  -startdate 20210101000000Z -enddate 20210102000000Z -batch -notext -out "$UPG_WORK/expired-rotated.crt" >/dev/null 2>&1
assert "test setup: the fixture client cert really is expired (otherwise the expiry tests below prove nothing)" \
  "$(openssl x509 -in "$UPG_WORK/expired.crt" -noout -checkend 0 >/dev/null 2>&1 && echo 0 || echo 1)"

new_worker_state() {
  local d="$UPG_WORK/$1" cert="$2"
  mkdir -p "$d/kubelet/pki"
  echo 'server: https://cp.example:6443' > "$d/kubeconfig"
  cp "$JOIN_CA_DIR/ca.pem" "$d/ca.pem"
  cp "$UPG_KEY" "$d/kubelet-client.key"
  cp "$cert" "$d/kubelet-client.crt"
  printf '%s' "$d"
}
VERIFY_RUNNER="$UPG_WORK/verify.sh"
write_upgrade_runner "$VERIFY_RUNNER" 'verify_worker_identity'

ok_dir="$(new_worker_state valid "$UPG_WORK/valid.crt")"
ok_status=0; bash "$VERIFY_RUNNER" "$ok_dir" >/dev/null 2>&1 || ok_status=$?
assert "a joined worker with a valid client identity passes the pre-upgrade check (no token is asked for)" \
  "$([ "$ok_status" -eq 0 ] && echo 1 || echo 0)"

CURRENT_RUNNER="$UPG_WORK/current.sh"
write_upgrade_runner "$CURRENT_RUNNER" 'current_client_cert'
foreign_dir="$(new_worker_state foreign "$UPG_WORK/foreign-ca.crt")"
foreign_status=0; bash "$CURRENT_RUNNER" "$foreign_dir" >/dev/null 2>&1 || foreign_status=$?
assert "an unexpired client cert NOT signed by the current CA is not treated as current (after a CA reset the kubelet would 401 and the control plane would never re-issue)" \
  "$([ "$foreign_status" -ne 0 ] && echo 1 || echo 0)"
cp "$UPG_WORK/foreign-ca.crt" "$ok_dir/ca-bundle.pem"
bundle_status=0; bash "$CURRENT_RUNNER" "$ok_dir" >/dev/null 2>&1 || bundle_status=$?
assert "ca-bundle.pem, when present, is the trust anchor: a cert it does not chain to is rejected even if ca.pem signed it" \
  "$([ "$bundle_status" -ne 0 ] && echo 1 || echo 0)"
rm -f "$ok_dir/ca-bundle.pem"

# KCM signs node certs with an intermediate and returns leaf+intermediate in one file;
# the worker trusts only the root (ca.pem).
INT_KEY="$UPG_WORK/int.key"
openssl ecparam -name prime256v1 -genkey -noout -out "$INT_KEY"
openssl req -new -key "$INT_KEY" -subj "/CN=u7s-intermediate-test" -out "$UPG_WORK/int.csr"
printf 'basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign\n' > "$UPG_WORK/int.ext"
openssl x509 -req -in "$UPG_WORK/int.csr" -CA "$JOIN_CA_DIR/ca.pem" -CAkey "$JOIN_WORK/ca.key" -CAcreateserial -days 30 -extfile "$UPG_WORK/int.ext" -out "$UPG_WORK/int.crt" 2>/dev/null
openssl x509 -req -in "$UPG_WORK/client.csr" -CA "$UPG_WORK/int.crt" -CAkey "$INT_KEY" -CAcreateserial -days 1 -out "$UPG_WORK/int-leaf.crt" 2>/dev/null
cat "$UPG_WORK/int-leaf.crt" "$UPG_WORK/int.crt" > "$UPG_WORK/int-chain.crt"
assert "test setup: the intermediate-signed leaf chains to the root only through the intermediate (otherwise the chain tests below prove nothing)" \
  "$(openssl verify -CAfile "$JOIN_CA_DIR/ca.pem" "$UPG_WORK/int-leaf.crt" >/dev/null 2>&1 && echo 0 || echo 1)"

int_dir="$(new_worker_state intermediate "$UPG_WORK/int-chain.crt")"
int_status=0; bash "$VERIFY_RUNNER" "$int_dir" >/dev/null 2>&1 || int_status=$?
assert "a worker whose client cert is signed by the intermediate (leaf+intermediate in the cert file, root-only ca.pem) passes the pre-upgrade check, so an upgrade-in-place does not demand a re-join of a healthy node" \
  "$([ "$int_status" -eq 0 ] && echo 1 || echo 0)"

intleaf_dir="$(new_worker_state intermediate-leaf-only "$UPG_WORK/int-leaf.crt")"
intleaf_status=0; bash "$CURRENT_RUNNER" "$intleaf_dir" >/dev/null 2>&1 || intleaf_status=$?
assert "the intermediate is only an untrusted chain element: a leaf with no intermediate supplied still fails against the root, so the check keeps verifying the full chain" \
  "$([ "$intleaf_status" -ne 0 ] && echo 1 || echo 0)"

cp "$UPG_WORK/foreign-ca.crt" "$int_dir/ca.pem"
intforeign_status=0; bash "$CURRENT_RUNNER" "$int_dir" >/dev/null 2>&1 || intforeign_status=$?
assert "an intermediate-signed chain is rejected when the root is not the worker's trusted CA (the supplied intermediate must not become a trust anchor)" \
  "$([ "$intforeign_status" -ne 0 ] && echo 1 || echo 0)"

exp_dir="$(new_worker_state expired "$UPG_WORK/expired.crt")"
exp_status=0; exp_out="$(bash "$VERIFY_RUNNER" "$exp_dir" 2>&1)" || exp_status=$?
assert "an expired client identity fails the upgrade with a re-join-with-a-fresh-token message naming the state to clear (a silently restarted kubelet would crash-loop on 401 with no hint)" \
  "$([ "$exp_status" -ne 0 ] && printf '%s' "$exp_out" | drain_grep -q 'expired' && printf '%s' "$exp_out" | drain_grep -qF "rm -rf $exp_dir" && printf '%s' "$exp_out" | drain_grep -q 'fresh token' && echo 1 || echo 0)"

chain_status=0; chain_out="$(bash "$VERIFY_RUNNER" "$foreign_dir" 2>&1)" || chain_status=$?
assert "an unexpired cert that fails chain verification is reported as a chain/issuer failure with openssl's error, not as expired (a wrong 'expired' message hid a real chain bug)" \
  "$([ "$chain_status" -ne 0 ] && printf '%s' "$chain_out" | drain_grep -q 'does not chain to the cluster CA' && printf '%s' "$chain_out" | drain_grep -q 'openssl: .*error' && ! printf '%s' "$chain_out" | drain_grep -q 'has expired' && echo 1 || echo 0)"
assert "an expired cert is not reported as a chain failure" \
  "$(printf '%s' "$exp_out" | drain_grep -q 'does not chain' && echo 0 || echo 1)"

bothexp_dir="$(new_worker_state both-expired "$UPG_WORK/expired.crt")"
cp "$UPG_WORK/expired-rotated.crt" "$bothexp_dir/kubelet/pki/kubelet-client-current.pem"
bothexp_out="$(bash "$VERIFY_RUNNER" "$bothexp_dir" 2>&1)" || true
assert "the expired-identity message reports the notAfter of the rotated cert the kubelet actually uses, not the stale join-time cert (an operator comparing dates would otherwise misdiagnose when the node lost access)" \
  "$(printf '%s' "$bothexp_out" | drain_grep -qF "$bothexp_dir/kubelet/pki/kubelet-client-current.pem: notAfter Jan  2 00:00:00 2021" && ! printf '%s' "$bothexp_out" | drain_grep -q '2020' && echo 1 || echo 0)"
assert "the expired-identity message names the join-time cert's notAfter when no rotated cert exists" \
  "$(printf '%s' "$exp_out" | drain_grep -qF "$exp_dir/kubelet-client.crt: notAfter Jan  2 00:00:00 2020" && echo 1 || echo 0)"

rot_dir="$(new_worker_state rotated "$UPG_WORK/expired.crt")"
cp "$UPG_WORK/valid.crt" "$rot_dir/kubelet/pki/kubelet-client-current.pem"
rot_status=0; bash "$VERIFY_RUNNER" "$rot_dir" >/dev/null 2>&1 || rot_status=$?
assert "a node whose join-time cert expired but whose kubelet rotated a valid one still upgrades (rotation keeps long-lived nodes alive; demanding a re-join would force a fresh token on every node after a year)" \
  "$([ "$rot_status" -eq 0 ] && echo 1 || echo 0)"

miss_dir="$UPG_WORK/missing"
mkdir -p "$miss_dir"
echo 'server: https://cp.example:6443' > "$miss_dir/kubeconfig"
miss_status=0; miss_out="$(bash "$VERIFY_RUNNER" "$miss_dir" 2>&1)" || miss_status=$?
assert "a worker kubeconfig without its client cert/key/CA means a join is required, said plainly (upgrading it would start a kubelet that can never authenticate)" \
  "$([ "$miss_status" -ne 0 ] && printf '%s' "$miss_out" | drain_grep -q 'a join is required' && printf '%s' "$miss_out" | drain_grep -qF "$miss_dir/kubelet-client.crt" && echo 1 || echo 0)"
nokc_dir="$UPG_WORK/missing-all"; mkdir -p "$nokc_dir"
nokc_out="$(bash "$VERIFY_RUNNER" "$nokc_dir" 2>&1)" || true
assert "kubeconfig is not listed as a missing join identity: without it the node is not detected as an existing worker, so the entry could never fire" \
  "$(printf '%s' "$nokc_out" | drain_grep -qF "$nokc_dir/kubelet-client.crt" && ! printf '%s' "$nokc_out" | drain_grep -qF "$nokc_dir/kubeconfig" && echo 1 || echo 0)"

# The install.sh worker branch, extracted: with an existing identity it must
# skip the join, never read a token, and restart kubelet.
write_worker_branch_runner() {
  local runner="$1" unit_dir="$2"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    echo 'STATE_DIR="$1"; JOIN_MODE="$2"; BIN_DIR=/opt/u7s/bin; NODE_NAME=n1; IFACE_IP=10.0.0.2; NODE_IPS=10.0.0.2; KUBELET_ROUND2_FLAGS=""'
    awk '/^write_private\(\) \{$/,/^}$/' "$INSTALL"
    echo 'join_cluster() { echo join_cluster >> "$STATE_DIR/calls"; }'
    echo 'read_join_token() { echo read_join_token >> "$STATE_DIR/calls"; return 1; }'
    echo 'install_ca_refresh_timer() { echo install_ca_refresh_timer >> "$STATE_DIR/calls"; }'
    echo 'ensure_jq() { :; }'
    echo 'CONFIG_FILE="$STATE_DIR/config"; DEFAULT_SERVICE_CIDR=10.96.0.0/12'
    echo 'worker_ready_heartbeat() { echo "${HB_BEFORE-1000}"; }'
    echo 'worker_api_get() { echo "{}"; }'
    echo 'worker_upgrade_ipv6_forwarding() { echo worker_upgrade_ipv6_forwarding >> "$STATE_DIR/calls"; }'
    echo 'client_cert_fingerprint() { echo FP1; }'
    echo 'wait_for_joined_node() { echo wait_for_joined_node >> "$STATE_DIR/calls"; }'
    echo 'wait_for_upgraded_worker() { echo "wait_for_upgraded_worker $*" >> "$STATE_DIR/calls"; }'
    echo 'systemctl() { echo "systemctl $*" >> "$STATE_DIR/calls"; }'
    echo 'if true; then'
    awk '/^  # --- Join an existing cluster via the CSR API/,/^  exit 0$/' "$INSTALL" \
      | sed "s#/etc/systemd/system/#$unit_dir/#"
    echo 'fi'
  } > "$runner"
}
BRANCH_UNITS="$UPG_WORK/units"; mkdir -p "$BRANCH_UNITS"
BRANCH_RUNNER="$UPG_WORK/branch.sh"
write_worker_branch_runner "$BRANCH_RUNNER" "$BRANCH_UNITS"

up_dir="$UPG_WORK/upgrade-branch"; mkdir -p "$up_dir"
up_status=0; bash "$BRANCH_RUNNER" "$up_dir" 0 >/dev/null 2>&1 || up_status=$?
assert "re-running install.sh on a joined worker with no token skips the join and restarts kubelet (an upgrade must not force minting a token for every node)" \
  "$([ "$up_status" -eq 0 ] && ! grep -qE '^(join_cluster|read_join_token)$' "$up_dir/calls" && grep -qx 'systemctl restart kubelet.service' "$up_dir/calls" && echo 1 || echo 0)"
assert "a worker join or upgrade installs the CA refresh timer before anything irreversible (a spent join token cannot be retried if it fails afterwards)" \
  "$([ "$(head -n1 "$up_dir/calls")" = install_ca_refresh_timer ] && echo 1 || echo 0)"
assert "the upgrade waits for the Node to report Ready after the restart, passing the pre-restart Ready heartbeat and cert fingerprint (otherwise a stale Ready or a lost identity is reported as a successful upgrade)" \
  "$(grep -qx 'wait_for_upgraded_worker 1000 FP1' "$up_dir/calls" && echo 1 || echo 0)"

noapi_dir="$UPG_WORK/upgrade-no-api"; mkdir -p "$noapi_dir"
noapi_status=0; HB_BEFORE= bash "$BRANCH_RUNNER" "$noapi_dir" 0 >/dev/null 2>&1 || noapi_status=$?
assert "an unreachable API server before the restart aborts the upgrade untouched (an empty baseline would let any stale Ready heartbeat pass the post-restart wait)" \
  "$([ "$noapi_status" -ne 0 ] && ! grep -q 'systemctl restart' "$noapi_dir/calls" 2>/dev/null && echo 1 || echo 0)"

jn_dir="$UPG_WORK/join-branch"; mkdir -p "$jn_dir"
jn_status=0; bash "$BRANCH_RUNNER" "$jn_dir" 1 >/dev/null 2>&1 || jn_status=$?
assert "a fresh --join still runs join_cluster and the join wait (the tokenless path must not swallow real joins)" \
  "$([ "$jn_status" -eq 0 ] && grep -qx join_cluster "$jn_dir/calls" && grep -qx wait_for_joined_node "$jn_dir/calls" && ! grep -q '^wait_for_upgraded_worker' "$jn_dir/calls" && echo 1 || echo 0)"
assert "an in-place worker upgrade runs the IPv6 forwarding check, so workers joined before the check existed get forwarding" \
  "$(grep -qx worker_upgrade_ipv6_forwarding "$up_dir/calls" && echo 1 || echo 0)"
assert "a fresh join leaves the forwarding check to the join poll, not the upgrade path (the Node has no podCIDRs yet at that point)" \
  "$(! grep -qx worker_upgrade_ipv6_forwarding "$jn_dir/calls" && echo 1 || echo 0)"

# The upgrade-path forwarding check: a failed Node read must be loud.
FWD_RUNNER="$UPG_WORK/fwd.sh"
write_upgrade_runner "$FWD_RUNNER" '
worker_enable_ipv6_forwarding() { printf "%s\n" "$1" >> "$STATE_DIR/fwd.log"; }
worker_api_get() { if [ "${GET_FAIL:-0}" = 1 ]; then echo "curl: (7) connection refused" >&2; return 7; fi; printf "%s" "$GET_BODY"; }
worker_upgrade_ipv6_forwarding'
run_fwd() { rm -f "$UPG_WORK/fwd.log"; GET_FAIL="$1" GET_BODY="$2" bash "$FWD_RUNNER" "$UPG_WORK" 2>&1; }
fwd_ok_status=0; fwd_ok_out="$(run_fwd 0 '{"spec":{"podCIDRs":["fd00::/64"]}}')" || fwd_ok_status=$?
assert "the upgrade path passes the Node it read to the forwarding check without warning" \
  "$([ "$fwd_ok_status" -eq 0 ] && [ "$(cat "$UPG_WORK/fwd.log")" = '{"spec":{"podCIDRs":["fd00::/64"]}}' ] && ! printf '%s' "$fwd_ok_out" | drain_grep -q warning && echo 1 || echo 0)"
fwd_get_status=0; fwd_get_out="$(run_fwd 1 '')" || fwd_get_status=$?
assert "a failed Node GET on upgrade warns naming the node and the curl error, and does not abort the kubelet upgrade (silently skipping leaves a dual-stack worker without IPv6 forwarding)" \
  "$([ "$fwd_get_status" -eq 0 ] && printf '%s' "$fwd_get_out" | drain_grep -q 'warning: could not read node n1' && printf '%s' "$fwd_get_out" | drain_grep -q 'connection refused' && [ ! -e "$UPG_WORK/fwd.log" ] && echo 1 || echo 0)"
fwd_jq_status=0; fwd_jq_out="$(run_fwd 0 'not json')" || fwd_jq_status=$?
assert "a Node GET that returns unparseable JSON also warns instead of passing garbage to the forwarding check" \
  "$([ "$fwd_jq_status" -eq 0 ] && printf '%s' "$fwd_jq_out" | drain_grep -q 'warning: could not read node n1' && [ ! -e "$UPG_WORK/fwd.log" ] && echo 1 || echo 0)"

# Post-restart verification.
HB_RUNNER="$UPG_WORK/hb.sh"
write_upgrade_runner "$HB_RUNNER" '
worker_ready_heartbeat() { echo "$HEARTBEAT"; }
wait_for_upgraded_worker "$BEFORE" "$FP_BEFORE"'
valid_fp="$(openssl x509 -in "$UPG_WORK/valid.crt" -noout -fingerprint -sha256 | cut -d= -f2)"
stale_status=0; HEARTBEAT=100 BEFORE=100 FP_BEFORE="$valid_fp" bash "$HB_RUNNER" "$ok_dir" >/dev/null 2>&1 || stale_status=$?
assert "a Node whose Ready heartbeat is not newer than the restart time is not reported as upgraded (the old Ready condition lingers until the lifecycle controller notices)" \
  "$([ "$stale_status" -ne 0 ] && echo 1 || echo 0)"
older_status=0; HEARTBEAT=50 BEFORE=100 FP_BEFORE="$valid_fp" bash "$HB_RUNNER" "$ok_dir" >/dev/null 2>&1 || older_status=$?
assert "a Ready heartbeat older than the restart time is not reported as upgraded" \
  "$([ "$older_status" -ne 0 ] && echo 1 || echo 0)"
fresh_out="$(HEARTBEAT=200 BEFORE=100 FP_BEFORE="$valid_fp" bash "$HB_RUNNER" "$ok_dir" 2>&1)" && fresh_status=0 || fresh_status=$?
assert "a Node that reports Ready with a newer heartbeat and an unchanged client cert is a successful upgrade, reported as such" \
  "$([ "$fresh_status" -eq 0 ] && printf '%s' "$fresh_out" | drain_grep -q 'client certificate unchanged' && echo 1 || echo 0)"
rotd_out="$(HEARTBEAT=200 BEFORE=100 FP_BEFORE="AA:BB" bash "$HB_RUNNER" "$ok_dir" 2>&1)" && rotd_status=0 || rotd_status=$?
assert "a client cert that changed across the restart is reported as rotated by the kubelet, not as a re-bootstrap" \
  "$([ "$rotd_status" -eq 0 ] && printf '%s' "$rotd_out" | drain_grep -q 'rotated its client certificate' && echo 1 || echo 0)"
exp_after_status=0; HEARTBEAT=200 BEFORE=100 FP_BEFORE=x bash "$HB_RUNNER" "$exp_dir" >/dev/null 2>&1 || exp_after_status=$?
assert "an upgrade whose client cert is no longer valid afterwards fails loud even if the Node looks Ready" \
  "$([ "$exp_after_status" -ne 0 ] && echo 1 || echo 0)"

# The kubelet stamps the heartbeat with the worker's clock, so the wait must
# compare it only with an earlier reading of the same field. The API server's
# Date header (here 02:00:00, as if read before the restart) must not matter:
# a worker clock 3h ahead (stale heartbeat 05:00:00 == baseline) must not pass,
# and one 1h behind (fresh heartbeat 01:00:10 > baseline 01:00:00) must.
TIME_RUNNER="$UPG_WORK/time.sh"
write_upgrade_runner "$TIME_RUNNER" '
worker_api_get() {
  case "$1" in
    /version) printf "HTTP/2 200\r\ndate: Sat, 17 Oct 2026 02:00:00 GMT\r\n\r\n" ;;
    *) printf "{\"status\":{\"conditions\":[{\"type\":\"Ready\",\"status\":\"True\",\"lastHeartbeatTime\":\"%s\"}]}}" "$SERVED_HB" ;;
  esac
}
SERVED_HB="$BASE_HB"; before="$(worker_ready_heartbeat any)"
SERVED_HB="$NOW_HB"
wait_for_upgraded_worker "$before" "$FP_BEFORE"'
ahead_status=0; BASE_HB=2026-10-17T05:00:00Z NOW_HB=2026-10-17T05:00:00Z FP_BEFORE="$valid_fp" bash "$TIME_RUNNER" "$ok_dir" >/dev/null 2>&1 || ahead_status=$?
assert "with the worker clock ahead of the API server, an unchanged (stale) Ready heartbeat is not mistaken for a post-restart one" \
  "$([ "$ahead_status" -ne 0 ] && echo 1 || echo 0)"
behind_status=0; BASE_HB=2026-10-17T01:00:00Z NOW_HB=2026-10-17T01:00:10Z FP_BEFORE="$valid_fp" bash "$TIME_RUNNER" "$ok_dir" >/dev/null 2>&1 || behind_status=$?
assert "with the worker clock behind the API server, a fresh Ready heartbeat is still accepted (a server-clock comparison would fail every upgrade on such a node)" \
  "$([ "$behind_status" -eq 0 ] && echo 1 || echo 0)"

# Control plane: the CA survives the re-run untouched, or the run fails. sa.key is not
# fingerprinted: the apiserver rotates it on its own.
CP_RUNNER="$UPG_WORK/cp.sh"
write_upgrade_runner "$CP_RUNNER" 'before="$(cp_identity_fingerprint)"; if [ -n "${MUTATE:-}" ]; then echo regenerated > "$STATE_DIR/$MUTATE"; fi; verify_cp_identity_preserved "$before"'
cp_state="$UPG_WORK/cp-state"; mkdir -p "$cp_state"
for f in ca.key ca.crt sa.key sa.pub; do echo "original $f" > "$cp_state/$f"; done
cp_ok_out="$(bash "$CP_RUNNER" "$cp_state" 2>&1)" && cp_ok_status=0 || cp_ok_status=$?
assert "a control-plane re-run that leaves ca.* alone succeeds and says no CA was re-minted" \
  "$([ "$cp_ok_status" -eq 0 ] && printf '%s' "$cp_ok_out" | drain_grep -q 'no CA re-minted' && echo 1 || echo 0)"
cp_rot_status=0; MUTATE=sa.key bash "$CP_RUNNER" "$cp_state" >/dev/null 2>&1 || cp_rot_status=$?
assert "a rotated sa.key does not fail a control-plane upgrade (the apiserver rotates it on its own)" \
  "$([ "$cp_rot_status" -eq 0 ] && echo 1 || echo 0)"
for f in ca.key ca.crt; do
  cp_bad_status=0; MUTATE="$f" bash "$CP_RUNNER" "$cp_state" >/dev/null 2>&1 || cp_bad_status=$?
  assert "a control-plane upgrade that re-mints $f fails loud (every node's identity would silently die)" \
    "$([ "$cp_bad_status" -ne 0 ] && echo 1 || echo 0)"
  echo "original $f" > "$cp_state/$f"
done
assert_true "the control-plane path records the CA/SA fingerprint before restarting the apiserver and verifies it after (an upgrade must not re-mint cluster identity)" \
  grep -qF 'verify_cp_identity_preserved "$CP_IDENTITY_BEFORE"' "$INSTALL"

# First-boot race: the apiserver writes its CA/keys/kubeconfigs some time after
# `systemctl restart u7s-apiserver` returns. The wait runs against a stub whose
# sleep() writes the files only after N polls (kubeconfig last, as the real
# apiserver does), so removing the wait or dropping a file from its list fails.
WAITFILES_WORK="$(mktemp -d)"
WAITFILES_RUNNER="$WAITFILES_WORK/run.sh"
{
  echo '#!/usr/bin/env bash'
  echo 'set -euo pipefail'
  echo 'dir="$1"; polls=0'
  echo 'sleep() { polls=$((polls+1)); if [ "$polls" -ge "${APPEAR_AFTER:-999999}" ]; then for f in ca.crt ca.key intermediate-cert.pem intermediate.key sa.key kubeconfig kcm-kubeconfig; do [ "$f" = "${NEVER:-}" ] || echo x > "$dir/$f"; done; fi; }'
  awk '/^wait_for_apiserver_files\(\) \{/,/^\}/' "$INSTALL"
  echo 'wait_for_apiserver_files "$dir"; echo "polls=$polls"'
} > "$WAITFILES_RUNNER"

wf_dir="$WAITFILES_WORK/late"; mkdir -p "$wf_dir"
wf_out="$(APPEAR_AFTER=5 bash "$WAITFILES_RUNNER" "$wf_dir" 2>&1)" && wf_status=0 || wf_status=$?
assert "install waits for files the apiserver writes after its restart returns instead of racing them (a slow first boot otherwise fails the KCM restart)" \
  "$([ "$wf_status" -eq 0 ] && printf '%s' "$wf_out" | drain_grep -q 'polls=5' && echo 1 || echo 0)"

wf_dir="$WAITFILES_WORK/present"; mkdir -p "$wf_dir"
for f in ca.crt ca.key intermediate-cert.pem intermediate.key sa.key kubeconfig kcm-kubeconfig; do echo x > "$wf_dir/$f"; done
wf_out="$(bash "$WAITFILES_RUNNER" "$wf_dir" 2>&1)" && wf_status=0 || wf_status=$?
assert "a re-run with the identity already on disk does not wait (upgrades must not pay the first-boot delay)" \
  "$([ "$wf_status" -eq 0 ] && printf '%s' "$wf_out" | drain_grep -q 'polls=0' && echo 1 || echo 0)"

for missing in ca.crt kcm-kubeconfig intermediate.key; do
  wf_dir="$WAITFILES_WORK/never-$missing"; mkdir -p "$wf_dir"
  wf_out="$(APPEAR_AFTER=1 NEVER="$missing" bash "$WAITFILES_RUNNER" "$wf_dir" 2>&1)" && wf_status=0 || wf_status=$?
  assert "a $missing that never appears fails the install naming that file (an operator must see which artefact is missing, not a later unit failure)" \
    "$([ "$wf_status" -ne 0 ] && printf '%s' "$wf_out" | drain_grep -qF "error: u7s-apiserver did not write $wf_dir/$missing" && echo 1 || echo 0)"
done
rm -rf "$WAITFILES_WORK"

CMWAIT_RUNNER="$(mktemp)"
{
  echo '#!/usr/bin/env bash'
  echo 'set -euo pipefail'
  echo 'polls=0; sleep() { :; }'
  echo 'kubectl() { polls=$((polls+1)); [ "$polls" -gt "${FAIL_FIRST:-0}" ]; }'
  awk '/^wait_for_authentication_configmap\(\) \{/,/^\}/' "$INSTALL"
  echo 'wait_for_authentication_configmap /dev/null; echo "polls=$polls"'
} > "$CMWAIT_RUNNER"
cm_out="$(FAIL_FIRST=3 bash "$CMWAIT_RUNNER" 2>&1)" && cm_status=0 || cm_status=$?
assert "install keeps polling until the authentication ConfigMap appears (KCM must not start before it exists)" \
  "$([ "$cm_status" -eq 0 ] && printf '%s' "$cm_out" | drain_grep -q 'polls=4' && echo 1 || echo 0)"
cm_out="$(FAIL_FIRST=9999 bash "$CMWAIT_RUNNER" 2>&1)" && cm_status=0 || cm_status=$?
assert "a ConfigMap that never appears fails the install with a clear timeout message instead of hanging" \
  "$([ "$cm_status" -ne 0 ] && printf '%s' "$cm_out" | drain_grep -qF 'extension-apiserver-authentication was not published within 120s' && echo 1 || echo 0)"
rm -f "$CMWAIT_RUNNER"

wf_apiserver_line="$(grep -n '^if ! systemctl restart u7s-apiserver.service' "$INSTALL" | cut -d: -f1)"
wf_wait_line="$(grep -n '^wait_for_apiserver_files "\$STATE_DIR"' "$INSTALL" | cut -d: -f1)"
wf_kcm_line="$(grep -n '^systemctl restart u7s-kcm.service' "$INSTALL" | cut -d: -f1)"
assert "the file wait sits between the apiserver restart and the KCM/kubelet restarts (otherwise the wait guards nothing)" \
  "$([ -n "$wf_apiserver_line" ] && [ -n "$wf_wait_line" ] && [ -n "$wf_kcm_line" ] && [ "$wf_apiserver_line" -lt "$wf_wait_line" ] && [ "$wf_wait_line" -lt "$wf_kcm_line" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Supply chain: https-only curl, and a truncated download executes nothing.
# ---------------------------------------------------------------------------

# A curl without --proto '=https...' follows an https->http redirect, handing a
# network attacker the bytes that become root-run binaries or apt keys.
curl_lines="$(grep -nE '(^|[ (])curl ' "$INSTALL" | grep -vE '^[0-9]+:[[:space:]]*#|apt-get install|apt_install' || true)"
bad_curls="$(printf '%s\n' "$curl_lines" | grep -vE "curl --proto '=https(,file)?'( --proto-redir '=https')? --tlsv1\.2 " || true)"
assert "every curl in install.sh is https-only with TLS >= 1.2, so a MITM cannot downgrade a fetch that feeds root-run code (offenders: ${bad_curls:-none})" \
  "$([ -n "$curl_lines" ] && [ -z "$bad_curls" ] && echo 1 || echo 0)"

# `curl | sudo bash` can be cut short anywhere. Bash parses a whole function
# before running it, so cutting inside main() is a syntax error. A bogus flag
# makes any executed prefix visible: main's arg parser would print "unknown
# argument".
main_line="$(grep -n '^main() {$' "$INSTALL" | cut -d: -f1)"
total_lines="$(wc -l < "$INSTALL")"
TRUNC_WORK="$(mktemp -d)"
trunc_ok=1
for cut_at in $(( main_line + 1 )) $(( (main_line + total_lines) / 2 )) $(( total_lines - 3 )); do
  head -n "$cut_at" "$INSTALL" > "$TRUNC_WORK/install.sh"
  trunc_status=0
  trunc_out="$(bash "$TRUNC_WORK/install.sh" --bogus-flag 2>&1)" || trunc_status=$?
  [ "$trunc_status" -ne 0 ] || trunc_ok=0
  printf '%s' "$trunc_out" | drain_grep -q 'unknown argument' && trunc_ok=0
  printf '%s' "$trunc_out" | drain_grep -qiE 'syntax error|unexpected end of file|unexpected EOF' || trunc_ok=0
done
rm -rf "$TRUNC_WORK"
assert "a truncated install.sh fails to parse and executes nothing, instead of running a script prefix as root" \
  "$trunc_ok"
assert "install.sh invokes main on its last line" \
  "$([ "$(tail -n 1 "$INSTALL")" = 'main "$@"' ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Supply chain: apt signing keys are pinned by fingerprint.
# ---------------------------------------------------------------------------

# install_apt_key is extracted verbatim; curl is stubbed to copy a local
# fixture key (the real function's fetch flags are covered by the curl test
# above). Real gpg parses real throwaway keys.
KEY_WORK="$(mktemp -d)"
export GNUPGHOME="$KEY_WORK/gnupg"
mkdir -m 700 "$GNUPGHOME"
gpg --batch --quiet --pinentry-mode loopback --passphrase '' --quick-generate-key "pin-test <pin@test.invalid>" ed25519 sign never 2>/dev/null
gpg --batch --quiet --pinentry-mode loopback --passphrase '' --quick-generate-key "other-test <other@test.invalid>" ed25519 sign never 2>/dev/null
good_fpr="$(gpg --batch --with-colons --list-keys pin@test.invalid | awk -F: '/^fpr:/{print $10; exit}')"
other_fpr="$(gpg --batch --with-colons --list-keys other@test.invalid | awk -F: '/^fpr:/{print $10; exit}')"
gpg --batch --armor --export pin@test.invalid > "$KEY_WORK/good.asc"
gpg --batch --armor --export other@test.invalid > "$KEY_WORK/other.asc"
cat "$KEY_WORK/good.asc" "$KEY_WORK/other.asc" > "$KEY_WORK/both.asc"
unset GNUPGHOME

{
  echo '#!/usr/bin/env bash'
  echo 'set -euo pipefail'
  echo 'curl() { local out=""; while [ $# -gt 0 ]; do [ "$1" = -o ] && out="$2"; shift; done; cp "$FIXTURE_KEY" "$out"; }'
  awk '/^install_apt_key\(\) \{/,/^\}/' "$INSTALL"
  echo 'install_apt_key https://example.invalid/Release.key "$1" "$2"'
} > "$KEY_WORK/runner.sh"

run_key_install() {
  KEY_STATUS=0
  KEY_OUT="$(FIXTURE_KEY="$1" bash "$KEY_WORK/runner.sh" "$2" "$KEY_WORK/out.gpg" 2>&1)" || KEY_STATUS=$?
}

rm -f "$KEY_WORK/out.gpg"
run_key_install "$KEY_WORK/good.asc" "$good_fpr"
assert "a key matching the pinned fingerprint is installed into the apt keyring" \
  "$([ "$KEY_STATUS" -eq 0 ] && [ -s "$KEY_WORK/out.gpg" ] && echo 1 || echo 0)"

rm -f "$KEY_WORK/out.gpg"
run_key_install "$KEY_WORK/other.asc" "$good_fpr"
assert "a key with a different fingerprint than the pin is refused, naming expected and actual, and no keyring is written -- a compromised mirror cannot swap in its own key" \
  "$([ "$KEY_STATUS" -ne 0 ] && [ ! -e "$KEY_WORK/out.gpg" ] && printf '%s' "$KEY_OUT" | drain_grep -qF "expected: $good_fpr" && printf '%s' "$KEY_OUT" | drain_grep -qF "actual:   $other_fpr" && echo 1 || echo 0)"

rm -f "$KEY_WORK/out.gpg"
run_key_install "$KEY_WORK/both.asc" "$good_fpr"
assert "a key file carrying the pinned key plus an attacker key is refused, since signed-by would trust both" \
  "$([ "$KEY_STATUS" -ne 0 ] && [ ! -e "$KEY_WORK/out.gpg" ] && echo 1 || echo 0)"

assert "the apt key is installed through the fingerprint-checking function, never piped straight into gpg --dearmor" \
  "$([ "$(grep -c '^install_apt_key ' "$INSTALL")" -eq 1 ] && ! grep -qE 'curl .*\| *$|^ *\| gpg' "$INSTALL" && echo 1 || echo 0)"
rm -rf "$KEY_WORK"

# ---------------------------------------------------------------------------
# --service-cidr / --cluster-cidr / --cluster-dns: one value per range must
# reach every consumer, because a migrated cluster keeps its source's
# ClusterIPs and pod IPs; a single consumer left on the old default (kubelet
# resolv.conf pointing at a dead DNS VIP, flannel on the wrong pod net) breaks
# the cluster in a way that only shows under traffic. The functions are
# extracted from install.sh's real source and executed.
# ---------------------------------------------------------------------------
NET_WORK="$(mktemp -d)"
trap 'rm -rf "$DETECT_WORK" "$MANIFEST_WORK" "$NET_WORK"' EXIT
{
  for fn in ipv4_to_int int_to_ipv4 ip6_to_hex ip6_hex_to_str ip6_mask_hex ip6_prefix_equal ip6_add_hex parse_cidr parse_cidr_list cidrs_overlap kcm_node_cidr_mask_flags default_cluster_dns validate_network_config iface_global_addrs parse_node_ip_list reconcile_node_ips_with_families cluster_families_from_cidrs fetch_cluster_config \
    reconcile_network_flag check_node_ip_outside_ranges iface_mtu derive_pod_mtu render_flannel resolve_pod_mtu render_vendored_manifests write_kubelet_config_yaml write_private; do
    awk -v f="$fn" '$0 == f "() {" {p=1} p {print} p && /^}$/ {exit}' "$INSTALL"
  done
} > "$NET_WORK/fns.sh"
assert "all network-range functions were extracted from install.sh (if this fails the behavioral tests below test nothing)" \
  "$([ "$(grep -c '^[a-z0-9_]*() {$' "$NET_WORK/fns.sh")" -eq 27 ] && echo 1 || echo 0)"

# net_run <scenario>: runs <scenario> after the extracted functions with the
# production defaults loaded; sets NET_STATUS/NET_OUT.
net_run() {
  {
    echo 'set -uo pipefail'
    echo 'DEFAULT_SERVICE_CIDR="10.96.0.0/12"; DEFAULT_POD_CLUSTER_CIDR="10.244.0.0/16"'
    echo 'POD_MTU=1386'
    echo 'SERVICE_CIDR=""; POD_CLUSTER_CIDR=""; CLUSTER_DNS=""; CLUSTER_FAMILIES=""; EXISTING_INSTALL=0; DUAL_STACK_UPGRADE=0; POD_CIDR_UPGRADE=0'
    echo 'SERVICE_CIDR_IPV4=""; SERVICE_CIDR_IPV6=""; POD_CLUSTER_CIDR_IPV4=""; POD_CLUSTER_CIDR_IPV6=""'
    echo 'CONFIG_FILE=/var/lib/u7s/config; STATE_DIR=/var/lib/u7s; JOIN_SERVER=https://cp.example:6443'
    cat "$NET_WORK/fns.sh"
    echo "$1"
  } > "$NET_WORK/scenario.sh"
  NET_STATUS=0
  NET_OUT="$(bash "$NET_WORK/scenario.sh" 2>&1)" || NET_STATUS=$?
}
# resolve <existing> <persisted svc> <persisted pod> <persisted dns> -- the
# same sequence the install flow runs after parsing flags.
RESOLVE='
resolve() {
  reconcile_network_flag --service-cidr SERVICE_CIDR "$PERSISTED_SVC" "$DEFAULT_SERVICE_CIDR" || return 1
  reconcile_network_flag --cluster-cidr POD_CLUSTER_CIDR "$PERSISTED_POD" "$DEFAULT_POD_CLUSTER_CIDR" || return 1
  local d; d="$(default_cluster_dns "$SERVICE_CIDR")" || return 1
  reconcile_network_flag --cluster-dns CLUSTER_DNS "$PERSISTED_DNS" "$d" || return 1
  validate_network_config 0
}
PERSISTED_SVC=""; PERSISTED_POD=""; PERSISTED_DNS=""
'
K3S='SERVICE_CIDR=10.43.0.0/16; POD_CLUSTER_CIDR=10.42.0.0/16; CLUSTER_DNS=10.43.0.10'

net_run "$RESOLVE"'resolve && echo "$SERVICE_CIDR $POD_CLUSTER_CIDR $CLUSTER_DNS"'
assert "no flags resolves to today's 10.96.0.0/12, 10.244.0.0/16 and 10.96.0.10 -- an upgrade of an existing install must not move any range" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.96.0.0/12 10.244.0.0/16 10.96.0.10" ] && echo 1 || echo 0)"

net_run "$RESOLVE"'SERVICE_CIDR=10.43.0.0/16; POD_CLUSTER_CIDR=10.42.0.0/16; resolve && echo "$CLUSTER_DNS"'
assert "k3s ranges without --cluster-dns derive 10.43.0.10, k3s's own DNS VIP, so a migrated pod's resolv.conf stays valid" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.43.0.10" ] && echo 1 || echo 0)"

net_bad() {
  local why="$1" scenario="$2" expect="$3"
  net_run "$RESOLVE$scenario"
  assert "$why" "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF -- "$expect" && echo 1 || echo 0)"
}
net_bad "a non-CIDR --service-cidr is refused by name instead of reaching the apiserver as a crash loop" \
  'SERVICE_CIDR=10.43.0.0; resolve' "--service-cidr '10.43.0.0' is not a CIDR"
net_bad "an octet above 255 is refused -- bash arithmetic would otherwise silently wrap it into a different range" \
  'SERVICE_CIDR=10.300.0.0/16; resolve' "not a valid IPv4 CIDR"
net_bad "a CIDR with host bits set is refused, since components disagree on which network it names" \
  'SERVICE_CIDR=10.43.1.0/16; resolve' "host bits set"
net_run "$RESOLVE"'SERVICE_CIDR=10.0.0.0/8; POD_CLUSTER_CIDR=172.16.0.0/16; resolve && echo ok'
assert "an IPv4 service range wider than /12 is accepted: upstream 1.37 and the u7s apiserver bound no range size, so refusing it would block valid clusters" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = ok ] && echo 1 || echo 0)"
net_bad "a /0 service range is refused: it spans the whole address space and always overlaps the node and pod networks" \
  'SERVICE_CIDR=0.0.0.0/0; resolve' "must be between /1 and /28"
net_bad "a /29 IPv4 service range is refused: kube-dns is the tenth host" \
  'SERVICE_CIDR=10.96.0.0/29; resolve' "must be between /1 and /28"
net_bad "overlapping service and pod ranges are refused: a Service VIP would equal a pod IP" \
  'SERVICE_CIDR=10.43.0.0/16; POD_CLUSTER_CIDR=10.43.128.0/17; resolve' "overlap"
net_bad "a pod range narrower than the /24 per-node mask is refused instead of leaving KCM unable to allocate a node CIDR" \
  'POD_CLUSTER_CIDR=10.42.0.0/25; resolve' "must be between /8 and /24"
net_bad "a --cluster-dns outside --service-cidr is refused: the Service would sit outside the ServiceCIDR object" \
  "$K3S; CLUSTER_DNS=10.96.0.10; resolve" "not an allocatable host"
net_bad "--cluster-dns equal to the kubernetes Service VIP (.1) is refused: two Services cannot share a ClusterIP" \
  "$K3S; CLUSTER_DNS=10.43.0.1; resolve" "not an allocatable host"
net_bad "--cluster-dns on the broadcast address is refused" \
  "$K3S; CLUSTER_DNS=10.43.255.255; resolve" "not an allocatable host"
net_bad "a malformed --cluster-dns is refused" \
  "$K3S; CLUSTER_DNS=10.43.0; resolve" "--cluster-dns '10.43.0' is not a valid IPv4"

net_run "$RESOLVE$K3S"'; CLUSTER_DNS=10.43.0.53; resolve && echo "$CLUSTER_DNS"'
assert "an explicit --cluster-dns inside the range is honoured, not overwritten by the derived tenth host" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.43.0.53" ] && echo 1 || echo 0)"

net_run 'CLUSTER_DNS=10.43.0.10; CLUSTER_FAMILIES=4; validate_network_config 1 && echo ok'
assert "a worker validates only --cluster-dns syntax (it has no service range to check against)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = ok ] && echo 1 || echo 0)"

net_run 'SERVICE_CIDR=10.43.0.0/16; POD_CLUSTER_CIDR=10.42.0.0/16; check_node_ip_outside_ranges 10.43.4.4'
assert "a node address inside the service range is refused: the host would be unreachable behind its own Service routing" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF 'inside 10.43.0.0/16' && echo 1 || echo 0)"
net_run 'SERVICE_CIDR=10.43.0.0/16; POD_CLUSTER_CIDR=10.42.0.0/16; check_node_ip_outside_ranges 192.168.1.5'
assert "a node address outside both ranges passes" "$([ "$NET_STATUS" -eq 0 ] && echo 1 || echo 0)"

# Re-install: values persisted by the first install are sticky.
net_run "$RESOLVE"'EXISTING_INSTALL=1; PERSISTED_SVC=10.43.0.0/16; PERSISTED_POD=10.42.0.0/16; PERSISTED_DNS=10.43.0.10; resolve && echo "$SERVICE_CIDR $POD_CLUSTER_CIDR $CLUSTER_DNS"'
assert "a bare re-run of a k3s-range install keeps the persisted ranges instead of reverting to the defaults" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.43.0.0/16 10.42.0.0/16 10.43.0.10" ] && echo 1 || echo 0)"
net_bad "re-installing with a different --service-cidr is refused: live Services already hold ClusterIPs from the old range" \
  'EXISTING_INSTALL=1; PERSISTED_SVC=10.43.0.0/16; SERVICE_CIDR=10.96.0.0/12; resolve' "conflicts with the value in effect since install time (10.43.0.0/16"
net_bad "re-installing with a different --cluster-cidr is refused: node podCIDRs were already allocated from the old one" \
  'EXISTING_INSTALL=1; PERSISTED_POD=10.42.0.0/16; POD_CLUSTER_CIDR=10.244.0.0/16; resolve' "--cluster-cidr"
net_bad "re-installing with a different --cluster-dns is refused: every kubelet's clusterDNS and the CoreDNS Service hold the old VIP" \
  'EXISTING_INSTALL=1; PERSISTED_DNS=10.96.0.10; CLUSTER_DNS=10.96.0.53; resolve' "--cluster-dns"
net_bad "an install that predates persistence ran the defaults, so a non-default range on re-run is refused" \
  'EXISTING_INSTALL=1; SERVICE_CIDR=10.43.0.0/16; resolve' "10.96.0.0/12"
net_run "$RESOLVE"'EXISTING_INSTALL=1; SERVICE_CIDR=10.96.0.0/12; resolve && echo ok'
assert "re-passing the defaults to a pre-persistence install is accepted (it is what is already running)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = ok ] && echo 1 || echo 0)"
net_run "$RESOLVE"'EXISTING_INSTALL=0; PERSISTED_SVC=10.43.0.0/16; SERVICE_CIDR=10.96.0.0/12; resolve && echo ok'
assert "a stale config left by a failed first attempt does not block a fresh install with different ranges" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = ok ] && echo 1 || echo 0)"

# Every consumer receives the same values: render the REAL vendored manifests
# and kubelet config with k3s ranges.
NET_DEST="$NET_WORK/rendered"
mkdir -p "$NET_DEST"
cp "$ROOT_DIR"/manifests/*.yaml "$NET_DEST/"
net_run "$K3S"'; IFACE=eth0; IFACE_IP=192.168.1.5; KUBE_VERSION=1.37.3
validate_network_config 0
render_vendored_manifests "'"$NET_DEST"'" && echo rendered
STATE_DIR="'"$NET_WORK"'"; systemctl() { return 1; }
write_kubelet_config_yaml 0 && echo kubelet'
assert "rendering the real vendored manifests and kubelet config with k3s ranges succeeds" \
  "$([ "$NET_STATUS" -eq 0 ] && printf '%s' "$NET_OUT" | drain_grep -qx rendered && printf '%s' "$NET_OUT" | drain_grep -qx kubelet && echo 1 || echo 0)"
assert_true "flannel's net-conf Network is the --cluster-cidr" \
  grep -qF '"Network": "10.42.0.0/16"' "$NET_DEST/flannel.yaml"
assert_true "kube-proxy's clusterCIDR is the --cluster-cidr (it masquerades non-pod traffic to Services)" \
  grep -qx '    clusterCIDR: 10.42.0.0/16' "$NET_DEST/kube-proxy.yaml"
assert_true "beep's --pod-cidr is the --cluster-cidr" \
  grep -qF -- '--pod-cidr=10.42.0.0/16' "$NET_DEST/beep.yaml"
assert_true "the CoreDNS kube-dns Service clusterIP is the --cluster-dns" \
  grep -qx '  clusterIP: 10.43.0.10' "$NET_DEST/coredns.yaml"
assert "no rendered manifest keeps the old default service/pod/DNS addresses outside comments" \
  "$(grep -hv '^[[:space:]]*#' "$NET_DEST/flannel.yaml" "$NET_DEST/kube-proxy.yaml" "$NET_DEST/beep.yaml" "$NET_DEST/coredns.yaml" | drain_grep -qE '10\.96\.0\.|10\.244\.0\.' && echo 0 || echo 1)"
assert_false "no rendered manifest keeps an unresolved __PLACEHOLDER__" \
  grep -qE '__[A-Z_]+__' "$NET_DEST/flannel.yaml" "$NET_DEST/kube-proxy.yaml" "$NET_DEST/beep.yaml"
assert_true "kubelet-config.yaml's clusterDNS is the --cluster-dns, so pods' resolv.conf points at the CoreDNS Service" \
  grep -qx '  - 10.43.0.10' "$NET_WORK/kubelet-config.yaml"

printf 'kind: Service\nspec:\n  clusterIP: 10.1.2.3\n' > "$NET_WORK/bad-coredns.yaml"
mkdir -p "$NET_WORK/bad" && cp "$NET_WORK/bad-coredns.yaml" "$NET_WORK/bad/coredns.yaml"
net_run "$K3S"'; render_vendored_manifests "'"$NET_WORK/bad"'"'
assert "a CoreDNS manifest whose clusterIP line changed shape fails the install instead of shipping the wrong DNS VIP" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF "no 'clusterIP' line" && echo 1 || echo 0)"

# Units and persistence: structural, like the KCM assertions above.
assert_true "u7s-apiserver.service passes --service-cluster-ip-range and --kube-dns-cluster-ip from the resolved values (the apiserver derives the kubernetes Service VIP and ServiceCIDR from the range)" \
  grep -qF -- '--service-cluster-ip-range $SERVICE_CIDR --cluster-cidr $POD_CLUSTER_CIDR --kube-dns-cluster-ip $CLUSTER_DNS' "$INSTALL"
assert_true "u7s-kcm.service passes --service-cluster-ip-range=\$SERVICE_CIDR next to --cluster-cidr" \
  grep -qF -- '--cluster-cidr=$POD_CLUSTER_CIDR --service-cluster-ip-range=$SERVICE_CIDR' "$INSTALL"
assert_true "the config file persists all three values so a re-run can detect a conflict" \
  grep -qF 'printf '"'"'SERVICE_CIDR="%s"\nPOD_CLUSTER_CIDR="%s"\n'"'" "$INSTALL"
assert_false "no hardcoded 10.96.0.10 / 10.244.0.0/16 assignment is left outside the defaults block" \
  grep -nE '^\s*(POD_CLUSTER_CIDR|CLUSTER_DNS)="?10\.' "$INSTALL"

# ---------------------------------------------------------------------------
# Dual-stack --service-cidr/--cluster-cidr: two comma-separated ranges of
# different families, validated per family. A range KCM or the apiserver
# rejects must fail here, not as a crash loop after packages are installed.
# ---------------------------------------------------------------------------
DUAL='SERVICE_CIDR=10.96.0.0/12,fd00:96::/108; POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/56'
net_run "$RESOLVE$DUAL"'; resolve && echo "$CLUSTER_DNS|$SERVICE_CIDR_IPV4|$SERVICE_CIDR_IPV6|$POD_CLUSTER_CIDR_IPV4|$POD_CLUSTER_CIDR_IPV6"'
assert "dual-stack ranges validate and split per family, and kube-dns is the first family's tenth host (10.96.0.10)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.96.0.10|10.96.0.0/12|fd00:96::/108|10.244.0.0/16|fd00:244::/56" ] && echo 1 || echo 0)"
net_run "$RESOLVE"'SERVICE_CIDR=fd00:96::/108,10.96.0.0/12; POD_CLUSTER_CIDR=fd00:244::/56,10.244.0.0/16; resolve && echo "$CLUSTER_DNS"'
assert "an IPv6-primary dual-stack install derives kube-dns as the tenth host of the IPv6 range (fd00:96::a), the apiserver's primary family" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "fd00:96::a" ] && echo 1 || echo 0)"
net_run "$RESOLVE"'SERVICE_CIDR=fd00:96::/108; POD_CLUSTER_CIDR=fd00:244::/56; resolve && echo "$CLUSTER_DNS"'
assert "a single IPv6 range pair is accepted (upstream allows single-stack IPv6)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "fd00:96::a" ] && echo 1 || echo 0)"
net_run "$RESOLVE$DUAL"'; CLUSTER_DNS=fd00:96::53; resolve && echo "$CLUSTER_DNS"'
assert "an explicit IPv6 --cluster-dns inside the IPv6 service range is honoured on a dual-stack install" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "fd00:96::53" ] && echo 1 || echo 0)"

net_bad "two service ranges of the same family are refused with upstream's wording, as the apiserver would crash-loop on them" \
  'SERVICE_CIDR=10.96.0.0/12,10.100.0.0/16; resolve' "--service-cidr[0] and --service-cidr[1] must be of different IP family"
net_bad "two cluster ranges of the same family are refused: KCM allows one per family" \
  'POD_CLUSTER_CIDR=10.244.0.0/16,10.245.0.0/16; resolve' "--cluster-cidr[0] and --cluster-cidr[1] must be of different IP family"
net_bad "more than two ranges are refused: upstream's limit is one per family" \
  'SERVICE_CIDR=10.96.0.0/12,fd00:96::/108,fd00:97::/108; resolve' "must not contain more than two entries"
net_bad "an empty second entry is refused instead of being read as single-stack" \
  'SERVICE_CIDR=10.96.0.0/12,; resolve' "not a CIDR"
net_run "$RESOLVE"'SERVICE_CIDR=10.96.0.0/12,fd00:96::/64; POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/56; resolve && echo ok'
assert "an IPv6 service range wider than /108 is accepted: upstream 1.37 and the u7s apiserver bound no range size" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = ok ] && echo 1 || echo 0)"
net_bad "an IPv6 service range narrower than /124 is refused: kube-dns is the tenth host" \
  'SERVICE_CIDR=10.96.0.0/12,fd00:96::/125; resolve' "must be between /1 and /124"
net_bad "an IPv6 pod range wider than the 16-bit gap to the /64 node mask is refused" \
  'POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/40; resolve' "must be between /48 and /64"
net_bad "an IPv6 pod range narrower than the /64 node mask is refused" \
  'POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/80; resolve' "must be between /48 and /64"
net_bad "an IPv6 CIDR with host bits set is refused and names the network address" \
  'SERVICE_CIDR=10.96.0.0/12,fd00:96::1/108; resolve' "the network address is fd00:96::/108"
net_bad "a malformed IPv6 CIDR is refused by name" \
  'SERVICE_CIDR=10.96.0.0/12,fd00:zz::/108; resolve' "not a valid IPv6 CIDR"
net_bad "an IPv6 zone ID is refused: the apiserver cannot parse it" \
  'SERVICE_CIDR=10.96.0.0/12,fe80::1%eth0/108; resolve' "not a valid IPv6 CIDR"
net_bad "overlapping IPv6 service and pod ranges are refused even when the IPv4 pair is disjoint" \
  'SERVICE_CIDR=10.96.0.0/12,fd00:244::/108; POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/56; resolve' "overlap"
net_bad "an IPv6 --cluster-dns with no IPv6 service range is refused: no ServiceCIDR could hold it" \
  'CLUSTER_DNS=fd00:96::a; resolve' "has no IPv6 range"
net_bad "an IPv6 --cluster-dns outside the IPv6 service range is refused" \
  "$DUAL; CLUSTER_DNS=fd00:97::a; resolve" "not an allocatable host"
net_bad "an IPv6 --cluster-dns equal to the kubernetes Service VIP is refused" \
  "$DUAL; CLUSTER_DNS=fd00:96::1; resolve" "not an allocatable host"
net_bad "an IPv6 --cluster-dns equal to the network address is refused" \
  "$DUAL; CLUSTER_DNS=fd00:96::; resolve" "not an allocatable host"
net_run "$RESOLVE"'SERVICE_CIDR=10.96.0.0/12,fd00:96::/124; POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/56; CLUSTER_DNS=fd00:96::f; validate_network_config 0 && echo ok'
assert "the last address of a /124 IPv6 service range is allocatable (IPv6 has no broadcast), unlike IPv4's" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = ok ] && echo 1 || echo 0)"
net_run 'CLUSTER_DNS=fd00:96::a; CLUSTER_FAMILIES=6,4; validate_network_config 1 && echo ok'
assert "a worker accepts an IPv6 --cluster-dns (the DNS VIP of an IPv6-primary cluster)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = ok ] && echo 1 || echo 0)"

net_run "$DUAL"'; check_node_ip_outside_ranges fd00:244:0:5::1'
assert "an IPv6 node address inside the IPv6 pod range is refused" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF 'inside fd00:244::/56' && echo 1 || echo 0)"
net_run "$DUAL"'; check_node_ip_outside_ranges 10.244.3.3'
assert "an IPv4 node address inside the IPv4 pod range of a dual-stack install is refused" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF 'inside 10.244.0.0/16' && echo 1 || echo 0)"
net_run "$DUAL"'; check_node_ip_outside_ranges 192.168.1.5 && check_node_ip_outside_ranges 2001:db8::5 && echo ok'
assert "node addresses outside every range of both families pass" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = ok ] && echo 1 || echo 0)"

net_run 'for a in 0:0:0:0:0:0:0:0 2001:db8:0:0:1:0:0:1 FD00:0096:0:0:0:0:0:000A 1:0:0:0:0:0:0:0 0:0:0:0:0:0:0:1 1:2:3:4:5:6:7:8; do ip6_hex_to_str "$(ip6_to_hex "$a")"; done | paste -sd" " -'
assert "IPv6 text is canonicalised per RFC 5952 (longest zero run compressed, lowercase, no leading zeros), so the DNS VIP written to kubelet and CoreDNS matches what the apiserver prints" \
  "$([ "$NET_OUT" = ":: 2001:db8::1:0:0:1 fd00:96::a 1:: ::1 1:2:3:4:5:6:7:8" ] && echo 1 || echo 0)"

# Re-install: both lists are persisted and compared as written.
net_run "$RESOLVE"'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12,fd00:96::/108; PERSISTED_POD=10.244.0.0/16,fd00:244::/56; PERSISTED_DNS=10.96.0.10
'"$DUAL"'; resolve && echo "$SERVICE_CIDR $POD_CLUSTER_CIDR"'
assert "re-running with the same dual-stack flags is idempotent" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.96.0.0/12,fd00:96::/108 10.244.0.0/16,fd00:244::/56" ] && echo 1 || echo 0)"
net_run "$RESOLVE"'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12,fd00:96::/108; PERSISTED_POD=10.244.0.0/16,fd00:244::/56; PERSISTED_DNS=10.96.0.10; resolve && echo "$SERVICE_CIDR $POD_CLUSTER_CIDR"'
assert "a bare re-run keeps the persisted dual-stack lists instead of reverting to the single-stack defaults" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.96.0.0/12,fd00:96::/108 10.244.0.0/16,fd00:244::/56" ] && echo 1 || echo 0)"
net_bad "swapping the family order of a persisted dual-stack list is refused: the primary family determines the kubernetes Service VIP" \
  'EXISTING_INSTALL=1; PERSISTED_POD=10.244.0.0/16,fd00:244::/56; POD_CLUSTER_CIDR=fd00:244::/56,10.244.0.0/16; resolve' "--cluster-cidr"
net_run "$RESOLVE"'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12; PERSISTED_POD=10.244.0.0/16; PERSISTED_DNS=10.96.0.10
'"$DUAL"'; resolve && echo "$SERVICE_CIDR $POD_CLUSTER_CIDR $CLUSTER_DNS $DUAL_STACK_UPGRADE"'
assert "a single-stack install re-run with the dual-stack ranges (primary kept, secondary added) is accepted and flagged as an upgrade, with the persisted DNS VIP untouched (moving it would break every running pod's resolv.conf)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.96.0.0/12,fd00:96::/108 10.244.0.0/16,fd00:244::/56 10.96.0.10 1" ] && echo 1 || echo 0)"
net_run "$RESOLVE"'EXISTING_INSTALL=1; PERSISTED_SVC=fd00:96::/108; PERSISTED_POD=fd00:244::/56; PERSISTED_DNS=fd00:96::a
SERVICE_CIDR=fd00:96::/108,10.96.0.0/12; POD_CLUSTER_CIDR=fd00:244::/56,10.244.0.0/16; resolve && echo "$SERVICE_CIDR $DUAL_STACK_UPGRADE"'
assert "an IPv6-primary single-stack install can gain an IPv4 secondary: the upgrade is not tied to IPv4 being primary" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "fd00:96::/108,10.96.0.0/12 1" ] && echo 1 || echo 0)"
net_run "$RESOLVE$DUAL"'; resolve && echo "$DUAL_STACK_UPGRADE"'
assert "a fresh dual-stack install is not reported as an upgrade (the node-podCIDR warning would mislead)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = 0 ] && echo 1 || echo 0)"
net_run "$RESOLVE"'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12,fd00:96::/108; PERSISTED_POD=10.244.0.0/16,fd00:244::/56; PERSISTED_DNS=10.96.0.10; resolve && echo "$DUAL_STACK_UPGRADE"'
assert "a bare re-run of an already dual-stack install is not an upgrade" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = 0 ] && echo 1 || echo 0)"
net_run "$RESOLVE"'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12; PERSISTED_POD=10.244.0.0/16; PERSISTED_DNS=10.96.0.10
SERVICE_CIDR=10.96.0.0/12,fd00:96::/108; resolve && echo "$DUAL_STACK_UPGRADE $POD_CIDR_UPGRADE"'
assert "gaining only a service-cidr secondary is accepted but does not trigger the podCIDR drain/re-register recipe: no Node podCIDRs change, so the recipe would make an operator delete Nodes for nothing" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "1 0" ] && echo 1 || echo 0)"
net_run "$RESOLVE"'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12; PERSISTED_POD=10.244.0.0/16; PERSISTED_DNS=10.96.0.10
POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/56; resolve && echo "$DUAL_STACK_UPGRADE $POD_CIDR_UPGRADE"'
assert "gaining a cluster-cidr secondary triggers the podCIDR recipe: existing Nodes keep single-stack podCIDRs until re-created" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "1 1" ] && echo 1 || echo 0)"
assert_true "the printed podCIDR recipe is gated on the cluster-cidr upgrade flag, not the generic dual-stack one" \
  grep -qF 'if [ "$POD_CIDR_UPGRADE" -eq 1 ]' "$INSTALL"
assert_true "the printed podCIDR recipe restarts flannel: it reads the Node's podCIDRs only at start, so without it new pods keep IPv4-only IPs after the Node is re-created" \
  grep -qF 'kube-flannel delete pod -l app=flannel' "$INSTALL"
assert_true "the printed recipe tells the operator the Node delete drops the control-plane label and how to restore it (install.sh re-run re-applies it via label_control_plane_node)" \
  grep -qF 'drops its node-role.kubernetes.io/control-plane label' "$INSTALL"
net_bad "making the IPv6 range primary on a single-stack IPv4 install is refused with a primary-change message: the primary family fixes the kubernetes Service VIP and every existing ClusterIP" \
  'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12; SERVICE_CIDR=fd00:96::/108,10.96.0.0/12; resolve' "changes the primary range"
net_bad "a different primary range with a secondary added is refused with the primary-change message (existing Services hold addresses from the old primary)" \
  'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12; SERVICE_CIDR=10.100.0.0/16,fd00:96::/108; resolve' "changes the primary range"
net_bad "a same-family secondary is refused: a dual-stack cluster has one range per family" \
  'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12; SERVICE_CIDR=10.96.0.0/12,10.97.0.0/16; resolve' "not a single secondary range of the other IP family"
net_bad "adding two ranges at once is refused: only a pure single-secondary addition is supported" \
  'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12; SERVICE_CIDR=10.96.0.0/12,fd00:96::/108,fd00:97::/108; resolve' "not a single secondary range of the other IP family"
net_bad "changing a single-stack range to another single range is refused and points at the only supported in-place change" \
  'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12; SERVICE_CIDR=10.43.0.0/16; resolve' "Only a single-stack cluster gaining a secondary range"
net_bad "dropping a family from a dual-stack install is refused: existing dual ClusterIPs and podCIDRs would be stranded" \
  'EXISTING_INSTALL=1; PERSISTED_SVC=10.96.0.0/12,fd00:96::/108; SERVICE_CIDR=10.96.0.0/12; resolve' "conflicts with the value in effect"

for bad_mtu in "" "abc" "14x0"; do
  net_run "derive_pod_mtu '$bad_mtu' 0"
  assert "a node whose NIC MTU is '$bad_mtu' (NIC not found) fails with a readable error, not a bash arithmetic trace" \
    "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -q "NIC MTU must be a whole number, got '$bad_mtu'" && ! printf '%s' "$NET_OUT" | drain_grep -qi 'invalid integer' && echo 1 || echo 0)"
done
net_run 'derive_pod_mtu 1500 0'
assert "a numeric NIC MTU still derives the pod MTU (1500 - 74)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = 1426 ] && echo 1 || echo 0)"

# KCM: upstream rejects --node-cidr-mask-size with two cluster CIDRs.
net_run 'POD_CLUSTER_CIDR=10.244.0.0/16; kcm_node_cidr_mask_flags'
assert "single-stack IPv4 keeps the legacy --node-cidr-mask-size=24 and nothing else" \
  "$([ "$NET_OUT" = "--node-cidr-mask-size=24" ] && echo 1 || echo 0)"
net_run 'POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/56; kcm_node_cidr_mask_flags'
assert "dual-stack passes per-family masks (/24 IPv4, /64 IPv6) and never the bare flag, which KCM rejects with two cluster CIDRs" \
  "$([ "$NET_OUT" = "--node-cidr-mask-size-ipv4=24 --node-cidr-mask-size-ipv6=64" ] && echo 1 || echo 0)"
net_run 'POD_CLUSTER_CIDR=fd00:244::/56; kcm_node_cidr_mask_flags'
assert "single-stack IPv6 uses a /64 node mask (a /24 mask would exceed the 128-bit address)" \
  "$([ "$NET_OUT" = "--node-cidr-mask-size=64" ] && echo 1 || echo 0)"
assert_true "u7s-kcm.service takes its mask flags from kcm_node_cidr_mask_flags, next to the full cluster and service lists" \
  grep -qF -- '--cluster-cidr=$POD_CLUSTER_CIDR --service-cluster-ip-range=$SERVICE_CIDR $KCM_NODE_CIDR_MASK_FLAGS --use-service' "$INSTALL"
assert_true "--service-cidr and --cluster-cidr values are whitespace-stripped before persisting, so 'a, b' and 'a,b' are one value" \
  grep -qF 'POD_CLUSTER_CIDR="${POD_CLUSTER_CIDR//[[:space:]]/}"' "$INSTALL"

# Manifest placeholders: the full lists and each family are available; the
# legacy __POD_CLUSTER_CIDR__ stays one valid CIDR (the primary).
mkdir -p "$NET_WORK/ph"
printf 'data:\n  cni-conf.json: |\n    {}\n  net-conf.json: |\n    a: __POD_CLUSTER_CIDR__\n    b: __POD_CLUSTER_CIDRS__\n    c: __POD_CLUSTER_CIDR_IPV4__\n    d: __POD_CLUSTER_CIDR_IPV6__\n    e: __SERVICE_CIDRS__\n    f: __SERVICE_CIDR_IPV4__\n    g: __SERVICE_CIDR_IPV6__\n' > "$NET_WORK/ph/flannel.yaml"
net_run "$DUAL"'; CLUSTER_DNS=10.96.0.10; IFACE=eth0; validate_network_config 0 && render_vendored_manifests "'"$NET_WORK/ph"'" && echo rendered'
assert "rendering a dual-stack install succeeds" "$([ "$NET_STATUS" -eq 0 ] && echo 1 || echo 0)"
assert "dual-stack placeholders expose the primary CIDR, both full lists and each family; a pre-dual-stack manifest keeps a single valid CIDR" \
  "$([ "$(sed -n 's/^    //p' "$NET_WORK/ph/flannel.yaml" | paste -sd'|' -)" = '{}|a: 10.244.0.0/16|b: 10.244.0.0/16,fd00:244::/56|c: 10.244.0.0/16|d: fd00:244::/56|e: 10.96.0.0/12,fd00:96::/108|f: 10.96.0.0/12|g: fd00:96::/108' ] && echo 1 || echo 0)"
printf 'data:\n  cni-conf.json: |\n    {}\n  net-conf.json: |\n    a: __POD_CLUSTER_CIDR__\n    c: __POD_CLUSTER_CIDR_IPV4__\n    d: __POD_CLUSTER_CIDR_IPV6__\n' > "$NET_WORK/ph/flannel.yaml"
net_run 'SERVICE_CIDR=10.96.0.0/12; POD_CLUSTER_CIDR=10.244.0.0/16; CLUSTER_DNS=10.96.0.10; IFACE=eth0; validate_network_config 0 && render_vendored_manifests "'"$NET_WORK/ph"'" && echo rendered'
assert "single-stack leaves the IPv6 placeholders empty rather than inventing a value" \
  "$([ "$(sed -n 's/^    //p' "$NET_WORK/ph/flannel.yaml" | paste -sd'|' -)" = '{}|a: 10.244.0.0/16|c: 10.244.0.0/16|d: ' ] && echo 1 || echo 0)"

# Dual-stack render of the REAL vendored manifests: each consumer must learn
# both families, or one family silently breaks (pods unroutable, Service VIPs
# unproxied, LoadBalancer backends rejected, DNS unreachable over IPv6).
DUAL_DEST="$NET_WORK/rendered-dual"
mkdir -p "$DUAL_DEST"
cp "$ROOT_DIR"/manifests/*.yaml "$DUAL_DEST/"
net_run "$DUAL"'; CLUSTER_DNS=10.96.0.10; IFACE=eth0; IFACE_IP=192.168.1.5; KUBE_VERSION=1.37.3
validate_network_config 0 && render_vendored_manifests "'"$DUAL_DEST"'" && echo rendered'
assert "rendering the real vendored manifests for a dual-stack install succeeds" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = rendered ] && echo 1 || echo 0)"
assert_true "flannel enables IPv6 with the IPv6 pod range (without it v6 pod traffic is never routed over the overlay)" \
  grep -qF '"EnableIPv6": true, "IPv6Network": "fd00:244::/56"' "$DUAL_DEST/flannel.yaml"
assert_true "flannel's IPv4 Network stays the IPv4 entry on a dual-stack install" \
  grep -qF '"Network": "10.244.0.0/16"' "$DUAL_DEST/flannel.yaml"
assert_true "kube-proxy's clusterCIDR lists both families so it masquerades both" \
  grep -qx '    clusterCIDR: 10.244.0.0/16,fd00:244::/56' "$DUAL_DEST/kube-proxy.yaml"
assert_true "beep gets an IPv4 --pod-cidr: it admits a pod IP only against its own family's CIDR" \
  grep -qxF '            - --pod-cidr=10.244.0.0/16' "$DUAL_DEST/beep.yaml"
assert_true "beep gets an IPv6 --pod-cidr, or every IPv6 pod backend is rejected and LoadBalancer breaks for that family" \
  grep -qxF '            - --pod-cidr=fd00:244::/56' "$DUAL_DEST/beep.yaml"
assert "beep has exactly two --pod-cidr flags on a dual-stack install" \
  "$([ "$(grep -c -- '--pod-cidr=' "$DUAL_DEST/beep.yaml")" -eq 2 ] && echo 1 || echo 0)"
assert "CoreDNS Service is PreferDualStack with one kube-dns VIP per family, primary first" \
  "$(grep -A4 '^  clusterIP: ' "$DUAL_DEST/coredns.yaml" | paste -sd'|' - | drain_grep -qxF '  clusterIP: 10.96.0.10|  clusterIPs:|  - 10.96.0.10|  - fd00:96::a|  ipFamilyPolicy: PreferDualStack' && echo 1 || echo 0)"
assert_false "no dual-stack rendered manifest keeps an unresolved __PLACEHOLDER__" \
  grep -qE '__[A-Z_]+__' "$DUAL_DEST/flannel.yaml" "$DUAL_DEST/kube-proxy.yaml" "$DUAL_DEST/beep.yaml"
net_run 'SERVICE_CIDR=fd00:96::/108,10.96.0.0/12; POD_CLUSTER_CIDR=fd00:244::/56,10.244.0.0/16; CLUSTER_DNS=fd00:96::a; IFACE=eth0; IFACE_IP=192.168.1.5; KUBE_VERSION=1.37.3
mkdir -p "'"$NET_WORK/dual6"'" && cp "'"$ROOT_DIR"'"/manifests/coredns.yaml "'"$NET_WORK/dual6/"'"
validate_network_config 0 && render_vendored_manifests "'"$NET_WORK/dual6"'" && echo rendered'
assert "an IPv6-primary dual-stack CoreDNS lists its IPv6 VIP first and the IPv4 VIP second" \
  "$(grep -A2 '^  clusterIPs:' "$NET_WORK/dual6/coredns.yaml" | paste -sd'|' - | drain_grep -qxF '  clusterIPs:|  - fd00:96::a|  - 10.96.0.10' && echo 1 || echo 0)"
mkdir -p "$NET_WORK/v6url"
cp "$ROOT_DIR"/manifests/kube-proxy.yaml "$NET_WORK/v6url/"
net_run 'SERVICE_CIDR=10.96.0.0/12; POD_CLUSTER_CIDR=10.244.0.0/16; IFACE=eth0; IFACE_IP=fd00::5; KUBE_VERSION=1.37.3
render_vendored_manifests "'"$NET_WORK/v6url"'" && echo rendered'
assert_true "an IPv6 node address is bracketed in kube-proxy's apiserver URL (https://fd00::5:6443 does not parse)" \
  grep -qx '        server: https://\[fd00::5\]:6443' "$NET_WORK/v6url/kube-proxy.yaml"

# Golden: single-stack IPv4 output must stay byte-identical to what the
# installer wrote before dual-stack support (apiserver/KCM ExecStart lines and
# the rendered vendored manifests), for both --allow-service-external-ips states.
GOLDEN_DIR="$DIR/testdata/install-golden-ipv4"
GOLDEN_OUT="$NET_WORK/golden"
mkdir -p "$GOLDEN_OUT" "$NET_WORK/golden-man"
cp "$ROOT_DIR"/manifests/*.yaml "$NET_WORK/golden-man/"
golden_scenario='SERVICE_CIDR=10.96.0.0/12; POD_CLUSTER_CIDR=10.244.0.0/16; CLUSTER_DNS=10.96.0.10; POD_MTU=1426
BIN_DIR=/usr/local/bin; STATE_DIR=/var/lib/u7s; IFACE=eth0; IFACE_IP=192.168.1.5; IFACE_IP_HOST=192.168.1.5; APISERVER_LISTEN=192.168.1.5:6443; NODE_IPS=192.168.1.5; APISERVER_EXTRA_SANS_FLAG=""; NODE_NAME=n1; KUBE_VERSION=1.37.3
validate_network_config 0 || exit 1
KCM_NODE_CIDR_MASK_FLAGS="$(kcm_node_cidr_mask_flags)"
KCM_CONTROLLER_EXCLUDES=""
'
for allow in 0 1; do
  golden_scenario+="ALLOW_SERVICE_EXTERNAL_IPS=$allow
"
  for unit in apiserver kcm; do
    golden_scenario+="eval \"cat <<EOF
$(awk -v u="$unit" '$0 == "write_private /etc/systemd/system/u7s-" u ".service <<EOF" {p=1; next} p && /^EOF$/ {exit} p && /^ExecStart=/ {print}' "$INSTALL")
EOF\" > \"$GOLDEN_OUT/u7s-$unit.allow$allow.ExecStart\"
"
  done
done
golden_scenario+="render_vendored_manifests \"$NET_WORK/golden-man\" || exit 1
cp \"$NET_WORK\"/golden-man/{flannel,kube-proxy,beep,coredns}.yaml \"$GOLDEN_OUT\"/
"
net_run "$golden_scenario"
assert "the golden scenario ran (if this fails the byte-identity checks below test nothing)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$(ls "$GOLDEN_OUT" | wc -l)" -eq 8 ] && echo 1 || echo 0)"
for gold in "$GOLDEN_DIR"/*; do
  assert "single-stack IPv4 $(basename "$gold") is byte-identical to the pre-dual-stack installer output, so upgrading an existing cluster rewrites nothing" \
    "$(cmp -s "$gold" "$GOLDEN_OUT/$(basename "$gold")" && echo 1 || echo 0)"
done

# ---------------------------------------------------------------------------
# Pod MTU: beep delivers LoadBalancer traffic to pods in Geneve (74 B over an
# IPv4 underlay, 94 B over IPv6). A pod MTU of NIC-50 (flannel's default) leaves
# full-size packets 24 B over the NIC; an underlay that drops fragments then
# stalls them silently, so the derived value must leave room for the overhead.
# ---------------------------------------------------------------------------
# mtu_case <nic mtu> <primary node ip> <pod cidr v4> <pod cidr v6> <--pod-mtu>
mtu_case() {
  net_run 'IFACE=eth0; IFACE_IP='"$2"'; POD_CLUSTER_CIDR_IPV4='"$3"'; POD_CLUSTER_CIDR_IPV6='"$4"'; POD_MTU='"$5"'
iface_mtu() { echo '"$1"'; }
resolve_pod_mtu && echo "$POD_MTU"'
}
mtu_case 1460 10.0.0.5 10.244.0.0/16 "" ""
assert "GCP (NIC 1460) on an IPv4 underlay derives pod MTU 1386 (NIC - 74) so beep's Geneve packets fit without fragmenting" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = 1386 ] && echo 1 || echo 0)"
mtu_case 1500 10.0.0.5 10.244.0.0/16 "" ""
assert "a 1500 NIC on an IPv4 underlay derives pod MTU 1426 (NIC - 74)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = 1426 ] && echo 1 || echo 0)"
mtu_case 1460 fd00::5 "" fd00:244::/56 ""
assert "an IPv6 underlay derives NIC - 94 (1366 on GCP): the outer IPv6 header is 20 B larger, so NIC - 74 would overflow" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = 1366 ] && echo 1 || echo 0)"
mtu_case 1500 10.0.0.5 10.244.0.0/16 fd00:244::/56 ""
assert "a dual-stack install on an IPv4 primary address still derives NIC - 94 (1406 on 1500): either family may carry the Geneve underlay" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = 1406 ] && echo 1 || echo 0)"
mtu_case 1460 10.0.0.5 10.244.0.0/16 "" 1200
assert "--pod-mtu below 1280 is refused: pods under the IPv6 minimum MTU break IPv6" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF 'below 1280' && echo 1 || echo 0)"
mtu_case 9000 10.0.0.5 10.244.0.0/16 "" 08000
assert "--pod-mtu overrides the derivation and is normalised to decimal (08000 must not reach the CNI JSON, where it is invalid)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = 8000 ] && echo 1 || echo 0)"
mtu_case 9000 10.0.0.5 10.244.0.0/16 "" 14x0
assert "a non-numeric --pod-mtu is refused rather than written into the CNI JSON" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF 'whole number' && echo 1 || echo 0)"
mtu_case "" 10.0.0.5 10.244.0.0/16 "" ""
assert "an unreadable NIC MTU fails loud and names --pod-mtu instead of installing a guessed value" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF -- '--pod-mtu' && echo 1 || echo 0)"
mtu_case 1300 10.0.0.5 10.244.0.0/16 "" ""
assert "a derived MTU below 1280 (NIC 1300 - 74) is refused with a pointer to --pod-mtu" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF 'below 1280' && echo 1 || echo 0)"

mtu_case 1500 10.0.0.5 10.244.0.0/16 "" 9000
assert "an explicit --pod-mtu above the NIC MTU is refused: pods could never send a full-size packet" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF 'exceeds the eth0 MTU 1500' && echo 1 || echo 0)"
mtu_case 1500 10.0.0.5 10.244.0.0/16 "" 1500
assert "an explicit --pod-mtu equal to the NIC MTU is accepted" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = 1500 ] && echo 1 || echo 0)"

MTU_DEST="$NET_WORK/rendered-mtu"
mkdir -p "$MTU_DEST"
cp "$ROOT_DIR"/manifests/flannel.yaml "$MTU_DEST/"
net_run 'SERVICE_CIDR=10.96.0.0/12; POD_CLUSTER_CIDR=10.244.0.0/16; CLUSTER_DNS=10.96.0.10; IFACE=eth0; IFACE_IP=192.168.1.5; POD_MTU=1386
validate_network_config 0 && render_vendored_manifests "'"$MTU_DEST"'" && echo rendered'
assert_true "flannel's CNI delegate carries the resolved pod MTU, so every pod interface gets it instead of flannel's NIC-50" \
  grep -qE '^ +"mtu": 1386,$' "$MTU_DEST/flannel.yaml"
assert_true "the install flow resolves the pod MTU on a control plane only (a worker has no flannel manifest to render)" \
  grep -qF 'resolve_pod_mtu || exit 1' "$INSTALL"
worker_guard="$(awk '/^  if \[ -n "\$SERVICE_CIDR" \] \|\| .*POD_MTU/ {p=1} /^  if \[ "\$JOIN_MODE" -eq 1 \]; then$/ {exit} p {print}' "$INSTALL")"
assert "the worker guard was extracted from install.sh (if this fails the next checks test nothing)" \
  "$([ -n "$worker_guard" ] && echo 1 || echo 0)"
net_run 'SERVICE_CIDR=""; POD_CLUSTER_CIDR=""; CLUSTER_DNS=""; POD_MTU=1300; ENABLE_CONTROLLERS=""
'"$worker_guard"'
echo not-refused'
assert "a worker is refused --pod-mtu (the CNI config is cluster-wide, applied from the control plane)" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF -- '--pod-mtu' && echo 1 || echo 0)"
net_run 'SERVICE_CIDR=""; POD_CLUSTER_CIDR=""; CLUSTER_DNS=""; POD_MTU=""; ENABLE_CONTROLLERS=ttl
'"$worker_guard"'
echo not-refused'
assert "a worker is refused --enable-controller rather than silently ignoring it (a worker runs no kube-controller-manager)" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF -- '--enable-controller' && echo 1 || echo 0)"
net_run 'SERVICE_CIDR=""; POD_CLUSTER_CIDR=""; CLUSTER_DNS=""; POD_MTU=""; ENABLE_CONTROLLERS=""
'"$worker_guard"'
echo not-refused'
assert "a worker with no control-plane flags passes the guard" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = not-refused ] && echo 1 || echo 0)"
assert_true "docs/install.md tells operators a joining node's smaller NIC needs a lower --pod-mtu on the control plane (the cluster MTU is not readable from a worker, so install.sh cannot warn)" \
  grep -qF 'readable from a worker' "$ROOT_DIR/docs/install.md"

# Placeholder-survival guard: every flannel render path must leave no
# __PLACEHOLDER__, since a surviving "mtu": __POD_MTU__ breaks every pod's CNI
# setup. install.sh and the rig/CI helper are executed above and in
# conformance/test-dual-stack-lan-logic.sh; here, no other file may carry its
# own substitution of flannel's placeholders.
rogue="$(grep -rlE 's[/#]__(IFACE|POD_CLUSTER_CIDR_IPV4|POD_MTU)__' "$ROOT_DIR/scripts" "$ROOT_DIR/.github" 2>/dev/null | grep -vE "/scripts/install.sh$|/scripts/test-install-logic.sh$|/scripts/conformance/test-dual-stack-lan-logic.sh$" || true)"
assert "no file other than install.sh substitutes flannel placeholders itself (found: ${rogue:-none}); a private sed is how the CI render missed __POD_MTU__" \
  "$([ -z "$rogue" ] && echo 1 || echo 0)"
for v6 in "" fd00:244::/56; do
  net_run 'render_flannel eth0 10.244.0.0/16 "'"$v6"'" 1426 < "'"$ROOT_DIR"'/manifests/flannel.yaml"'
  assert "render_flannel (v6='${v6:-none}') exits 0 and leaves no __PLACEHOLDER__ in the output" \
    "$([ "$NET_STATUS" -eq 0 ] && ! printf '%s' "$NET_OUT" | drain_grep -qE '__[A-Z_]+__' && echo 1 || echo 0)"
done
net_run 'printf "data:\n  cni-conf.json: |\n    {}\n  net-conf.json: |\n    a: __NEW_THING__\n" | render_flannel eth0 10.244.0.0/16 "" 1426'
assert "render_flannel fails loud on an unknown placeholder instead of shipping it into the CNI config" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF '__NEW_THING__' && echo 1 || echo 0)"
net_run 'printf "data:\n  cni-conf.json: |\n    {}\n" | render_flannel eth0 10.244.0.0/16 "" 1426'
assert "render_flannel refuses a manifest with no net-conf.json: hashing nothing would stop CIDR changes from rolling the DaemonSet" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF 'net-conf.json' && echo 1 || echo 0)"

# The install-cni init container copies cni-conf.json once per pod start, so a
# changed --pod-mtu only reaches the node if the DaemonSet pod template changes.
# flannel_conf_hash <mtu> [v6 cidr] [manifest]
flannel_conf_hash() {
  net_run 'render_flannel eth0 10.244.0.0/16 "'"${2:-}"'" '"$1"' < "'"${3:-$ROOT_DIR/manifests/flannel.yaml}"'"'
  printf '%s\n' "$NET_OUT" | sed -n 's/^ *u7s.io\/flannel-conf-hash: //p'
}
hash_1426="$(flannel_conf_hash 1426)"
assert "flannel pod template carries a conf-hash annotation (got '$hash_1426')" \
  "$([ -n "$hash_1426" ] && echo 1 || echo 0)"
assert "a different --pod-mtu changes the pod-template hash, so the DaemonSet rolls and the new MTU reaches /etc/cni/net.d" \
  "$([ "$hash_1426" != "$(flannel_conf_hash 1400)" ] && echo 1 || echo 0)"
assert "the same --pod-mtu renders the same hash, so a no-op re-run does not restart flannel" \
  "$([ "$hash_1426" = "$(flannel_conf_hash 1426)" ] && echo 1 || echo 0)"
hash_dual="$(flannel_conf_hash 1426 fd00:244::/56)"
assert "enabling dual-stack changes the pod-template hash (got '$hash_dual'), so an existing single-stack node rolls flannel to pick up IPv6Network" \
  "$([ -n "$hash_dual" ] && [ "$hash_dual" != "$hash_1426" ] && echo 1 || echo 0)"
assert "a different IPv6 pod CIDR changes the dual-stack hash, so the new range reaches net-conf.json on every node" \
  "$([ "$hash_dual" != "$(flannel_conf_hash 1426 fd00:245::/56)" ] && echo 1 || echo 0)"
# Swap the two data keys: the hash must still cover both values.
awk '
  /^  cni-conf.json: \|$/ { c = 1 } /^  net-conf.json: \|$/ { c = 0; n = 1 } /^kind: ConfigMap$/ { n = 0 }
  c { cni = cni $0 "\n"; next } n { net = net $0 "\n"; next }
  { if (net != "" && !done) { printf "%s%s", net, cni; done = 1 } print }' "$ROOT_DIR/manifests/flannel.yaml" > "$NET_WORK/flannel-swapped.yaml"
assert "the key-swapped manifest really has net-conf.json before cni-conf.json (else the reorder test below proves nothing)" \
  "$([ "$(grep -n '^  net-conf.json:' "$NET_WORK/flannel-swapped.yaml" | cut -d: -f1)" -lt "$(grep -n '^  cni-conf.json:' "$NET_WORK/flannel-swapped.yaml" | cut -d: -f1)" ] && echo 1 || echo 0)"
assert "the conf-hash is independent of the order of the ConfigMap data keys, so reordering flannel.yaml cannot silently stop an MTU change from rolling the DaemonSet" \
  "$([ "$hash_1426" = "$(flannel_conf_hash 1426 '' "$NET_WORK/flannel-swapped.yaml")" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Node address list: --iface yields every global-scope family, --node-ip
# overrides, the list reaches kubelet/apiserver/SANs, mismatches with the
# cluster ranges fail loud.
# ---------------------------------------------------------------------------
IP_STUB='
ip() {
  cat <<IPOUT
2: eth0    inet 10.0.0.5/24 brd 10.0.0.255 scope global dynamic eth0\       valid_lft 100sec preferred_lft 100sec
2: eth0    inet 10.0.0.9/24 scope global secondary eth0\       valid_lft forever preferred_lft forever
2: eth0    inet 169.254.1.2/16 scope link eth0\       valid_lft forever preferred_lft forever
2: eth0    inet6 2001:db8::tmp/64 scope global temporary dynamic \       valid_lft 100sec preferred_lft 50sec
2: eth0    inet6 2001:db8::dep/64 scope global deprecated \       valid_lft 100sec preferred_lft 0sec
2: eth0    inet6 2001:db8::ten/64 scope global tentative \       valid_lft forever preferred_lft forever
2: eth0    inet6 2001:db8::5/64 scope global dynamic mngtmpaddr \       valid_lft 100sec preferred_lft 50sec
2: eth0    inet6 fe80::1/64 scope link \       valid_lft forever preferred_lft forever
IPOUT
}
'
net_run "$IP_STUB"'iface_global_addrs eth0 | paste -sd, -'
assert "--iface yields the first global IPv4 then the stable global IPv6, skipping link-local/temporary/deprecated/tentative and secondary addresses (a rotating or unusable address as node identity breaks the node on rotation)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.0.0.5,2001:db8::5" ] && echo 1 || echo 0)"
net_run 'ip() { echo "2: eth0    inet 10.0.0.5/24 scope global eth0\\       valid_lft forever preferred_lft forever"; }
iface_global_addrs eth0 | paste -sd, -'
assert "a single-stack IPv4 interface yields exactly its one IPv4 address, as before" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.0.0.5" ] && echo 1 || echo 0)"

net_run 'parse_node_ip_list "10.0.0.5,fd00::5" && echo "$NODE_IPS"'
assert "--node-ip <v4>,<v6> is accepted verbatim, primary first" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "10.0.0.5,fd00::5" ] && echo 1 || echo 0)"
net_run 'parse_node_ip_list "fd00::5,10.0.0.5" && echo "$NODE_IPS"'
assert "--node-ip keeps the operator's order, so an IPv6-primary cluster is expressible" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$NET_OUT" = "fd00::5,10.0.0.5" ] && echo 1 || echo 0)"
net_run 'parse_node_ip_list "10.0.0.5,10.0.0.6"'
assert "--node-ip with two addresses of one family is rejected (kubelet takes at most one per family)" \
  "$([ "$NET_STATUS" -ne 0 ] && echo "$NET_OUT" | drain_grep -q 'two IPv4' && echo 1 || echo 0)"
net_run 'parse_node_ip_list "eth0"'
assert "--node-ip rejects a non-IP such as an interface name instead of baking it into unit files" \
  "$([ "$NET_STATUS" -ne 0 ] && echo "$NET_OUT" | drain_grep -q 'not a literal' && echo 1 || echo 0)"
net_run 'parse_node_ip_list "10.0.0.5,"'
assert "--node-ip rejects an empty list entry" \
  "$([ "$NET_STATUS" -ne 0 ] && echo 1 || echo 0)"

# The real derivation block and the real unit ExecStart lines, run with a
# dual-stack and an IPv6-primary node.
NODE_DERIVE="$(awk '/^if \[ -n "\$NODE_IP" \]; then$/,/^\[ "\$NODE_IPS" = "\$IFACE_IP" \]/' "$INSTALL")"
NODE_UNITS="$(grep -E '^ExecStart=.*(--node-ip=|u7s-apiserver)' "$INSTALL")"
node_scenario() {
  printf '%s\nWORKER_MODE=0; IFACE=eth0; NODE_NAME=n1; BIN_DIR=/b; STATE_DIR=/s; KUBELET_ROUND2_FLAGS=""; ALLOW_SERVICE_EXTERNAL_IPS=0; CLUSTER_DNS=%s\n%s\nvalidate_network_config 0 || exit 1\nCLUSTER_FAMILIES="$(cluster_families_from_cidrs "$SERVICE_CIDR" "$POD_CLUSTER_CIDR")"\n%s\neval "cat <<EOF\n%s\nEOF"\n' \
    "$IP_STUB" "$3" "$1" "$NODE_DERIVE" "$NODE_UNITS"
  : "$2"
}
DUAL_RANGES='NODE_IP=""; NODE_IPS_EXPLICIT=0; SERVICE_CIDR=10.96.0.0/12,fd00:96::/108; POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/56'
net_run "$(node_scenario "$DUAL_RANGES" "" 10.96.0.10)"
assert "a dual-stack interface puts both families in kubelet --node-ip (control plane and worker units)" \
  "$([ "$NET_STATUS" -eq 0 ] && [ "$(echo "$NET_OUT" | grep -c -- '--node-ip=10.0.0.5,2001:db8::5 ')" -eq 2 ] && echo 1 || echo 0)"
assert "the apiserver advertises the primary IPv4 address and carries the IPv6 address in the serving-cert SANs (a client dialling the node's IPv6 address would otherwise fail TLS verification)" \
  "$(echo "$NET_OUT" | drain_grep -q -- '--advertise-address https://10.0.0.5:6443 --apiserver-cert-extra-sans 2001:db8::5 ' && echo 1 || echo 0)"
V6_PRIMARY='NODE_IP="fd00::5,10.0.0.5"; NODE_IPS_EXPLICIT=1; SERVICE_CIDR=fd00:96::/108,10.96.0.0/12; POD_CLUSTER_CIDR=fd00:244::/56,10.244.0.0/16'
net_run "$(node_scenario "$V6_PRIMARY" "" fd00:96::a)"
assert "an IPv6 primary address is bracketed in --listen and --advertise-address (an unbracketed v6 host:port does not parse)" \
  "$([ "$NET_STATUS" -eq 0 ] && echo "$NET_OUT" | drain_grep -q -- '--listen \[fd00::5\]:6443,10.0.0.5:6443 --advertise-address https://\[fd00::5\]:6443 --apiserver-cert-extra-sans 10.0.0.5 ' && echo 1 || echo 0)"
SINGLE='NODE_IP="10.0.0.5"; NODE_IPS_EXPLICIT=1; SERVICE_CIDR=10.96.0.0/12; POD_CLUSTER_CIDR=10.244.0.0/16'
net_run "$(node_scenario "$SINGLE" "" 10.96.0.10)"
assert "a single-stack --node-ip yields a single --node-ip address, one --listen address and no extra-SANs flag (single-stack unit output is unchanged)" \
  "$([ "$NET_STATUS" -eq 0 ] && echo "$NET_OUT" | drain_grep -q -- '--node-ip=10.0.0.5 ' && echo "$NET_OUT" | drain_grep -q -- '--listen 10.0.0.5:6443 --advertise-address' && ! echo "$NET_OUT" | drain_grep -q 'extra-sans' && echo 1 || echo 0)"
net_run "$(node_scenario "$DUAL_RANGES" "" 10.96.0.10)"
assert "a dual-stack node's apiserver listens on every node address, not only the primary (the cert and kubelet advertise both, so an unbound family is unreachable), and never on a wildcard" \
  "$(echo "$NET_OUT" | drain_grep -q -- '--listen 10.0.0.5:6443,\[2001:db8::5\]:6443 --advertise-address' && ! echo "$NET_OUT" | drain_grep -q -- '--listen 0.0.0.0\|--listen \[::\]' && echo 1 || echo 0)"
net_run "$(node_scenario "$DUAL_RANGES"$'\nip() { echo "2: eth0    inet 10.0.0.5/24 scope global eth0\\\\       valid_lft forever preferred_lft forever"; }' "" 10.96.0.10)"
assert "dual-stack ranges on a single-family interface abort the install flow itself (not just the helper)" \
  "$([ "$NET_STATUS" -ne 0 ] && echo "$NET_OUT" | drain_grep -q 'no IPv6 address' && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Node-address x cluster-family matrix, through the real derivation block for
# both roles. A control plane learns the families from its ranges; a worker
# from the published u7s-cluster-config. Both must end in a --node-ip whose first address
# has the cluster's primary family, or a clear error.
# ---------------------------------------------------------------------------
V4A=10.0.0.5; V6A=2001:db8::5
# The u7s-cluster-config ConfigMap a control plane with these families
# publishes (same values the apiserver's cluster_config_data tests pin).
cluster_config_json() {
  local svc pod dns
  case "$1" in
    4) svc=10.96.0.0/12; pod=10.244.0.0/16; dns=10.96.0.10 ;;
    4,6) svc=10.96.0.0/12,fd00:96::/108; pod=10.244.0.0/16,fd00:244::/56; dns=10.96.0.10,fd00:96::a ;;
    6,4) svc=fd00:96::/108,10.96.0.0/12; pod=fd00:244::/56,10.244.0.0/16; dns=fd00:96::a,10.96.0.10 ;;
    6) svc=fd00:96::/108; pod=fd00:244::/56; dns=fd00:96::a ;;
  esac
  jq -n -c --arg s "$svc" --arg p "$pod" --arg d "$dns" '{data: {serviceCIDRs: $s, podCIDRs: $p, clusterDNS: $d}}'
}
cell_scenario() {
  local role="$1" iface="$2" mode="$3" fams="$4" node_ip="" ranges
  case "$mode:$iface" in
    a:*) ;;
    e:v4) node_ip="$V4A" ;;
    e:v6) node_ip="$V6A" ;;
    e:d46) node_ip="$V4A,$V6A" ;;
    e:d64) node_ip="$V6A,$V4A" ;;
  esac
  printf 'ip() {\n'
  case "$iface" in v4|d46|d64) printf '  echo "2: eth0    inet 10.0.0.5/24 scope global eth0\\\\       valid_lft forever preferred_lft forever"\n' ;; esac
  case "$iface" in v6|d46|d64) printf '  echo "2: eth0    inet6 2001:db8::5/64 scope global eth0\\\\       valid_lft forever preferred_lft forever"\n' ;; esac
  printf '}\nIFACE=eth0; NODE_IP="%s"; NODE_IPS_EXPLICIT=0; BIN_DIR=/b\n' "$node_ip"
  if [ "$role" = cp ]; then
    case "$fams" in
      4) ranges='SERVICE_CIDR=10.96.0.0/12; POD_CLUSTER_CIDR=10.244.0.0/16; CLUSTER_DNS=10.96.0.10' ;;
      4,6) ranges='SERVICE_CIDR=10.96.0.0/12,fd00:96::/108; POD_CLUSTER_CIDR=10.244.0.0/16,fd00:244::/56; CLUSTER_DNS=10.96.0.10' ;;
      6,4) ranges='SERVICE_CIDR=fd00:96::/108,10.96.0.0/12; POD_CLUSTER_CIDR=fd00:244::/56,10.244.0.0/16; CLUSTER_DNS=fd00:96::a' ;;
      6) ranges='SERVICE_CIDR=fd00:96::/108; POD_CLUSTER_CIDR=fd00:244::/56; CLUSTER_DNS=fd00:96::a' ;;
    esac
    printf 'WORKER_MODE=0; %s\nvalidate_network_config 0 || exit 1\nCLUSTER_FAMILIES="$(cluster_families_from_cidrs "$SERVICE_CIDR" "$POD_CLUSTER_CIDR")"\n' "$ranges"
  else
    printf 'WORKER_MODE=1\ncurl() { printf "%%s" %q; }\nfetch_cluster_config abcdef.0123456789abcdef || exit 1\nvalidate_network_config 1 || exit 1\n' "$(cluster_config_json "$fams")"
  fi
  printf '%s\necho "RESULT:$NODE_IPS"\n' "$NODE_DERIVE"
}
# iface mode families expected (an ERR:<text> row must fail with <text>)
MATRIX_ROWS="
v4 a 4 $V4A
v4 a 4,6 ERR:no IPv6 address
v4 a 6,4 ERR:no IPv6 address
v4 a 6 ERR:no IPv6 address
v6 a 4 ERR:no IPv4 address
v6 a 4,6 ERR:no IPv4 address
v6 a 6,4 ERR:no IPv4 address
v6 a 6 $V6A
d46 a 4 $V4A
d46 a 4,6 $V4A,$V6A
d46 a 6,4 $V6A,$V4A
d46 a 6 $V6A
v4 e 4 $V4A
v4 e 4,6 ERR:no IPv6 address
v4 e 6,4 ERR:no IPv6 address
v6 e 4 ERR:no IPv4 address
v6 e 4,6 ERR:no IPv4 address
v6 e 6,4 ERR:no IPv4 address
v6 e 6 $V6A
d46 e 4 ERR:no IPv6 range
d46 e 4,6 $V4A,$V6A
d46 e 6,4 ERR:lists an IPv4 address first
d46 e 6 ERR:no IPv4 range
d64 e 4 ERR:no IPv6 range
d64 e 4,6 ERR:lists an IPv6 address first
d64 e 6,4 $V6A,$V4A
d64 e 6 ERR:no IPv4 range
"
MATRIX_TOTAL=0; MATRIX_OK=0
for role in cp worker; do
  while read -r m_iface m_mode m_fams m_expect_rest; do
    [ -n "$m_iface" ] || continue
    MATRIX_TOTAL=$(( MATRIX_TOTAL + 1 ))
    net_run "$(cell_scenario "$role" "$m_iface" "$m_mode" "$m_fams")"
    m_ok=0
    case "$m_expect_rest" in
      ERR:*) [ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF -- "${m_expect_rest#ERR:}" && m_ok=1 ;;
      *) [ "$NET_STATUS" -eq 0 ] && [ "$(printf '%s' "$NET_OUT" | grep '^RESULT:')" = "RESULT:$m_expect_rest" ] && m_ok=1 ;;
    esac
    [ "$m_ok" -eq 1 ] && MATRIX_OK=$(( MATRIX_OK + 1 ))
    assert "$role, iface=$m_iface, node-ip mode=$m_mode, cluster families=$m_fams -> $m_expect_rest (a node whose first address is not the cluster's primary family, or which lacks/has a surplus family, must be rebuilt or refused, never registered as-is)" "$m_ok"
  done <<< "$MATRIX_ROWS"
done
echo "cells: $MATRIX_OK/$MATRIX_TOTAL"

for fail_code in 403 404; do
  net_run 'curl() { echo "curl: (22) The requested URL returned error: '"$fail_code"'" >&2; return 22; }
CLUSTER_FAMILIES=untouched; fetch_cluster_config abcdef.0123456789abcdef; echo "STATUS:$? FAMILIES:$CLUSTER_FAMILIES"'
  assert "a $fail_code reading u7s-cluster-config fails the join naming the ConfigMap (never a silent default to IPv4, which would leave a dual-stack node single-stack)" \
    "$(printf '%s' "$NET_OUT" | drain_grep -qF 'kube-system/u7s-cluster-config' && printf '%s' "$NET_OUT" | drain_grep -qF "returned error: $fail_code" && printf '%s' "$NET_OUT" | drain_grep -qF 'STATUS:1 FAMILIES:untouched' && echo 1 || echo 0)"
done
net_run 'curl() { printf "%s" "{\"data\":{\"podCIDRs\":\"10.244.0.0/16\"}}"; }
fetch_cluster_config abcdef.0123456789abcdef'
assert "a ConfigMap without serviceCIDRs/clusterDNS fails the join instead of guessing families" \
  "$([ "$NET_STATUS" -ne 0 ] && printf '%s' "$NET_OUT" | drain_grep -qF 'refusing to guess' && echo 1 || echo 0)"
net_run 'curl() { printf "%s\n" "$@" > "$STATE_DIR_ARGV"; printf "%s" "{\"data\":{\"serviceCIDRs\":\"10.96.0.0/12\",\"clusterDNS\":\"10.96.0.10\"}}"; }
STATE_DIR_ARGV='"$NET_WORK"'/argv; fetch_cluster_config abcdef.0123456789abcdef; cat "$STATE_DIR_ARGV"; echo "FAM:$CLUSTER_FAMILIES DNS:$CLUSTER_DNS"'
assert "the ConfigMap is read over TLS pinned to the discovered CA and with the token off argv (an unverified or argv-visible read would leak the join token to a MITM or ps)" \
  "$(printf '%s' "$NET_OUT" | drain_grep -qxF -- '--cacert' && printf '%s' "$NET_OUT" | drain_grep -qF "/var/lib/u7s/ca.pem" && ! printf '%s' "$NET_OUT" | drain_grep -qE -- '^-[a-zA-Z]*k$|^--insecure$|abcdef\.0123456789abcdef' && printf '%s' "$NET_OUT" | drain_grep -qF 'https://cp.example:6443/api/v1/namespaces/kube-system/configmaps/u7s-cluster-config' && echo 1 || echo 0)"
UNKNOWN_FLAG_OK=1
for removed in --cluster-ip-families; do
  removed_out="$(bash "$INSTALL" "$removed" 4 2>&1)" || true
  printf '%s' "$removed_out" | drain_grep -qF "unknown argument: $removed" || UNKNOWN_FLAG_OK=0
done
assert "--cluster-ip-families is gone: a worker's families come from the cluster, and a flag that could contradict it would silently re-create the single-stack-on-dual-stack bug" \
  "$UNKNOWN_FLAG_OK"
assert "a worker refuses --cluster-dns, --service-cidr and --cluster-cidr instead of letting them contradict the cluster's published values" \
  "$(grep -qF '[ -n "$SERVICE_CIDR" ] || [ -n "$POD_CLUSTER_CIDR" ] || [ -n "$CLUSTER_DNS" ]' "$INSTALL" && grep -qF 'a joining or already-joined worker reads them from the cluster' "$INSTALL" && echo 1 || echo 0)"
assert "a worker validates the families it derived from the cluster, and rejects a malformed set instead of guessing" \
  "$(net_run 'CLUSTER_DNS=10.96.0.10; CLUSTER_FAMILIES=7; validate_network_config 1'; [ "$NET_STATUS" -ne 0 ] && echo "$NET_OUT" | drain_grep -q 'must be one of' && echo 1 || echo 0)"
net_run 'cluster_families_from_cidrs "fd00:96::/108,10.96.0.0/12" "10.244.0.0/16"'
assert "families are the Service ranges' families in order (the primary Service range decides the node's primary family)" \
  "$([ "$NET_OUT" = "6,4" ] && echo 1 || echo 0)"
net_run 'cluster_families_from_cidrs "10.96.0.0/12" "10.244.0.0/16,fd00:244::/56"'
assert "a family only the pod ranges use still counts, after the Service families (pods need a node address of it)" \
  "$([ "$NET_OUT" = "4,6" ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# wait_for_cluster_ready: install must not exit 0 while the node or a
# kube-system workload it shipped is still pulling images, or the user's first
# apply competes with those pulls on a small disk. Extracted from install.sh
# and run against a fake kubectl; sleep is stubbed.
# ---------------------------------------------------------------------------
RDY_WORK="$(mktemp -d)"
trap 'rm -rf "$DETECT_WORK" "$MANIFEST_WORK" "$NET_WORK" "$RDY_WORK"' EXIT
mkdir -p "$RDY_WORK/bin"
cat > "$RDY_WORK/bin/kubectl" <<'FAKE'
#!/usr/bin/env bash
# Models the fields the readiness check reads. Knobs:
#   FAKE_NODE_READY      node Ready status (default True)
#   FAKE_READY_AFTER     kube-proxy DaemonSet reports 0 ready for this many
#                        gets (or "never")
#   FAKE_COREDNS_OBS     coredns status.observedGeneration (generation is 2);
#                        counters stay "ready" to model a stale status
#   FAKE_COREDNS_POD2    Ready status of the second coredns pod
#   FAKE_COREDNS_POD2_TERMINATING  set => second coredns pod has deletionTimestamp
#   FAKE_DS_DESIRED      desiredNumberScheduled of the DaemonSets (default 1)
#   FAKE_ERR             every call fails like an unreachable/NotFound API
#   FAKE_CALL_SLEEP      every call takes this many real seconds
# Pods are only returned for the exact selector the object's spec carries, so
# a check that hard-codes labels sees no pods.
args="$*"
[ -n "${FAKE_CALL_SLEEP:-}" ] && sleep "$FAKE_CALL_SLEEP"
if [ -n "${FAKE_ERR:-}" ]; then echo 'Error from server (NotFound): not found' >&2; exit 1; fi
sel=""; prev=""
for a in "$@"; do [ "$prev" = "-l" ] && sel="$a"; prev="$a"; done
case "$args" in
  *"get node"*) echo "${FAKE_NODE_READY:-True}" ;;
  *"get deployment/coredns"*)
    printf '2|%s|2|2|2|2|True|{"k8s-app":"kube-dns"}' "${FAKE_COREDNS_OBS:-2}" ;;
  *"get daemonset/"*)
    name="${args##*get daemonset/}"; name="${name%% *}"
    d="${FAKE_DS_DESIRED:-1}"; r="$d"
    if [ "$name" = kube-proxy ]; then
      n=$(( $(cat "$FAKE_STATE" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$FAKE_STATE"
      if [ "${FAKE_READY_AFTER:-0}" = never ] || [ "$n" -le "${FAKE_READY_AFTER:-0}" ]; then r=0; fi
    fi
    printf '1|1|%s|%s|%s|%s|{"k8s-app":"%s","tier":"node"}' "$d" "$d" "$r" "$r" "$name" ;;
  *"get pods"*)
    case "$sel" in
      "k8s-app=kube-dns")
        echo "|True"
        if [ -n "${FAKE_COREDNS_POD2_TERMINATING:-}" ]; then echo "2026-01-01T00:00:00Z|True"; else echo "|${FAKE_COREDNS_POD2:-True}"; fi ;;
      "k8s-app="*",tier=node") if [ "${FAKE_DS_DESIRED:-1}" -gt 0 ]; then echo "|True"; fi ;;
    esac ;;
  *) exit 1 ;;
esac
FAKE
chmod +x "$RDY_WORK/bin/kubectl"
{
  echo 'set -uo pipefail'
  echo 'STATE_DIR=/nonexistent; NODE_NAME=n1'
  echo 'sleep() { SECONDS=$(( SECONDS + $1 )); echo "$1" >> "$FAKE_STATE.sleeps"; }'
  grep -E '^(READY_POLL_SECONDS|READY_PROGRESS_EVERY|READY_DEADLINE)=' "$INSTALL"
  for fn in ready_kubectl workload_is_ready wait_for_cluster_ready; do
    awk -v f="$fn() {" '$0 == f {p=1} p {print} p && /^}$/ {exit}' "$INSTALL"
  done
  echo 'CLUSTER_WORKLOADS="kube-system/deployment/coredns kube-system/daemonset/kube-proxy kube-system/daemonset/servicelb-controller"'
  echo 'wait_for_cluster_ready'
} > "$RDY_WORK/scenario.sh"
rdy_run() {
  rm -f "$RDY_WORK/state" "$RDY_WORK/state.sleeps"
  RDY_STATUS=0
  RDY_OUT="$(PATH="$RDY_WORK/bin:$PATH" FAKE_STATE="$RDY_WORK/state" "$@" bash "$RDY_WORK/scenario.sh" 2>&1)" || RDY_STATUS=$?
}
rdy_not_ready() { # $1 = exactly the items that must be named unready
  [ "$RDY_STATUS" -ne 0 ] && printf '%s' "$RDY_OUT" | drain_grep -qF "not Ready after 10s: $1" && echo 1 || echo 0
}
assert "the wait scenario was extracted with the real functions (if this fails the wait tests below test nothing)" \
  "$(grep -q 'workload_is_ready()' "$RDY_WORK/scenario.sh" && grep -q 'ready_kubectl()' "$RDY_WORK/scenario.sh" && grep -q '^READY_POLL_SECONDS=' "$RDY_WORK/scenario.sh" && echo 1 || echo 0)"

rdy_run env FAKE_READY_AFTER=0 U7S_READY_TIMEOUT_SECONDS=600
assert "everything Ready (counters, generation, selected pods) exits 0 so install may report done" \
  "$([ "$RDY_STATUS" -eq 0 ] && printf '%s' "$RDY_OUT" | drain_grep -qF 'all vendored workloads are Ready' && echo 1 || echo 0)"

rdy_run env FAKE_READY_AFTER=3 U7S_READY_TIMEOUT_SECONDS=600
assert "install keeps polling while a workload is not ready and returns 0 only once it is, so a user's first apply never races our image pulls" \
  "$([ "$RDY_STATUS" -eq 0 ] && [ "$(cat "$RDY_WORK/state")" -eq 4 ] && printf '%s' "$RDY_OUT" | drain_grep -qF 'still waiting' && printf '%s' "$RDY_OUT" | drain_grep -qF 'kube-system/daemonset/kube-proxy' && echo 1 || echo 0)"

rdy_run env FAKE_READY_AFTER=never U7S_READY_TIMEOUT_SECONDS=20
assert "a workload that never becomes ready fails the install non-zero, naming only it with a describe hint -- no silent success" \
  "$([ "$RDY_STATUS" -ne 0 ] && printf '%s' "$RDY_OUT" | drain_grep -qF 'not Ready after 20s: kube-system/daemonset/kube-proxy' && printf '%s' "$RDY_OUT" | drain_grep -qF 'describe daemonset/kube-proxy' && ! printf '%s' "$RDY_OUT" | drain_grep -qF 'describe deployment/coredns' && echo 1 || echo 0)"
assert "the timeout is bounded by the configured seconds (20s at 5s polls = 4 sleeps), not unbounded" \
  "$([ "$(wc -l < "$RDY_WORK/state.sleeps")" -eq 4 ] && echo 1 || echo 0)"

rdy_run env FAKE_NODE_READY=False U7S_READY_TIMEOUT_SECONDS=10
assert "a node that is not Ready fails the install even when every workload is ready" \
  "$([ "$(rdy_not_ready node/n1)" = 1 ] && printf '%s' "$RDY_OUT" | drain_grep -qF 'describe node n1' && echo 1 || echo 0)"

rdy_run env FAKE_COREDNS_OBS=1 U7S_READY_TIMEOUT_SECONDS=10
assert "stale Deployment status (observedGeneration < generation, counters still 'ready') is not ready: that is the false done after a restart" \
  "$(rdy_not_ready kube-system/deployment/coredns)"

rdy_run env FAKE_COREDNS_POD2=False U7S_READY_TIMEOUT_SECONDS=10
assert "counters say ready but a selected pod is Ready=False: not ready, because controller counters lag real pod state" \
  "$(rdy_not_ready kube-system/deployment/coredns)"

rdy_run env FAKE_COREDNS_POD2_TERMINATING=1 U7S_READY_TIMEOUT_SECONDS=10
assert "a Terminating pod that still reports Ready is not ready" \
  "$(rdy_not_ready kube-system/deployment/coredns)"

rdy_run env FAKE_DS_DESIRED=0 U7S_READY_TIMEOUT_SECONDS=10
assert "a DaemonSet with desiredNumberScheduled=0 is not ready: zero pods trivially match every counter, but nothing runs" \
  "$(rdy_not_ready 'kube-system/daemonset/kube-proxy kube-system/daemonset/servicelb-controller')"

rdy_run env FAKE_ERR=1 U7S_READY_TIMEOUT_SECONDS=10
assert "kubectl errors / NotFound on every call are never treated as ready: polling continues, then exit 1 naming every item" \
  "$(rdy_not_ready 'node/n1 kube-system/deployment/coredns kube-system/daemonset/kube-proxy kube-system/daemonset/servicelb-controller')"

rdy_start=$SECONDS
rdy_run env FAKE_CALL_SLEEP=2 FAKE_READY_AFTER=never U7S_READY_TIMEOUT_SECONDS=5
rdy_elapsed=$(( SECONDS - rdy_start ))
assert "the deadline is wall time checked before every kubectl call: with 2s calls and a 5s bound the wait ends within one call of it (took ${rdy_elapsed}s), not after a full poll's worth of calls" \
  "$([ "$RDY_STATUS" -ne 0 ] && [ "$rdy_elapsed" -le 8 ] && echo 1 || echo 0)"

rdy_run env U7S_READY_TIMEOUT_SECONDS=abc
assert "a malformed U7S_READY_TIMEOUT_SECONDS is rejected rather than silently treated as 0" \
  "$([ "$RDY_STATUS" -ne 0 ] && printf '%s' "$RDY_OUT" | drain_grep -qF 'must be a whole number' && echo 1 || echo 0)"

# Structural: the workload list is what the vendored manifests actually ship,
# and only the control-plane path waits (a worker's node identity cannot read
# workloads; its own Ready+serving-cert wait is wait_for_joined_node).
wl_line="$(grep -F 'CLUSTER_WORKLOADS="kube-system' "$INSTALL")"
wl_ok=1
for spec in "coredns.yaml Deployment coredns" "kube-proxy.yaml DaemonSet kube-proxy" "beep.yaml DaemonSet servicelb-controller" "flannel.yaml DaemonSet kube-flannel-ds"; do
  read -r f k n <<< "$spec"
  awk -v k="$k" '$0=="kind: " k {s=1} s && /^  name: / {print $2; exit}' "$ROOT_DIR/manifests/$f" | drain_grep -qx "$n" || wl_ok=0
  printf '%s' "$wl_line" | drain_grep -qF "/$(printf '%s' "$k" | tr '[:upper:]' '[:lower:]')/$n" || wl_ok=0
done
assert "CLUSTER_WORKLOADS lists exactly the Deployment/DaemonSets the vendored manifests define (a new or renamed workload must be waited on)" "$wl_ok"
assert "no vendored manifest defines a Deployment/DaemonSet/StatefulSet beyond the four waited on" \
  "$([ "$(grep -hE '^kind: (Deployment|DaemonSet|StatefulSet)$' "$ROOT_DIR"/manifests/*.yaml | wc -l)" -eq 4 ] && echo 1 || echo 0)"
assert "the control-plane install waits after labelling the node, as its last step before reporting success" \
  "$(awk '/^label_control_plane_node \|\| exit 1$/ {l=NR} /^wait_for_cluster_ready \|\| exit 1$/ {w=NR} /^echo "u7s bootstrap complete/ {b=NR} END {print (l && w>l && b>w) ? 1 : 0}' "$INSTALL")"
assert "the worker path (which exits before the control-plane steps) never calls wait_for_cluster_ready" \
  "$(awk '/^if \[ "\$WORKER_MODE" -eq 1 \]; then$/ {w=1} w && /^  exit 0$/ {exit} w && /wait_for_cluster_ready/ {bad=1} END {print bad ? 0 : 1}' "$INSTALL")"

# u7s-default AppArmor profile: without the stacked-peer rules MariaDB and
# other self-signalling workloads hang on AppArmor 5 kernels.
AA_BODY="$(awk '/^  cat > \/etc\/apparmor.d\/u7s-default/ {p=1; next} /^U7S_AA_EOF$/ {p=0} p' "$INSTALL")"
for rule in \
  'signal (send,receive) peer=u7s-default//&*,' \
  'ptrace (trace,read) peer=u7s-default//&*,'; do
  assert "u7s-default profile carries '$rule' -- without it MariaDB and other self-signalling workloads hang (DENIED signal) on AppArmor 5 kernels such as GCP 7.0.0-1017" \
    "$(printf '%s\n' "$AA_BODY" | drain_grep -qxF "  $rule" && echo 1 || echo 0)"
done
LS_CODE="$(grep -vE '^[[:space:]]*#' "$DIR/conformance/lima-start.sh")"
ls_line() { printf '%s\n' "$LS_CODE" | grep -nF -- "$1" | head -1 | cut -d: -f1 || true; }
L_EXTRACT="$(ls_line "U7S_AA_EOF")"
L_LOAD="$(ls_line "apparmor_parser -r -W /etc/apparmor.d/u7s-default")"
L_DROPIN="$(ls_line 'apparmor_profile = \"u7s-default\"\n')"
L_RESTART="$(printf '%s\n' "$LS_CODE" | grep -nF "systemctl restart crio" | tail -1 | cut -d: -f1)"
assert "lima-start.sh extracts the u7s-default profile from install.sh -- a second copy would drift and the rig would stop matching real installs" \
  "$([ -n "$L_EXTRACT" ] && echo 1 || echo 0)"
assert "lima-start.sh loads the profile before writing the CRI-O drop-in and before restarting crio -- otherwise CRI-O points at an unloaded profile and sandbox creation fails" \
  "$([ -n "$L_LOAD" ] && [ -n "$L_DROPIN" ] && [ -n "$L_RESTART" ] && [ "$L_LOAD" -lt "$L_DROPIN" ] && [ "$L_DROPIN" -lt "$L_RESTART" ] && echo 1 || echo 0)"
assert "lima-start.sh reloads when the installed profile differs from install.sh -- otherwise profile edits never reach already-provisioned VMs" \
  "$(printf '%s\n' "$LS_CODE" | drain_grep -qF '"$AA_INSTALLED" != "$AA_PROFILE"' && echo 1 || echo 0)"
L_AAADD="$(ls_line 'rig_aa_with_rule')"
assert "lima-start.sh adds the rig-only dig/nslookup signal rule to the profile text before loading it, and fails loud if the anchor is gone -- the stacked label 'dig//&u7s-default' does not match peer=u7s-default//&*, so without the rule BIND's self-signal is DENIED (rc 139) and the DNS conformance specs fail" \
  "$([ -n "$L_AAADD" ] && [ -n "$L_LOAD" ] && [ "$L_AAADD" -lt "$L_LOAD" ] && printf '%s\n' "$LS_CODE" | drain_grep -qF 'FATAL: u7s-default anchor line' && echo 1 || echo 0)"
assert "install-bringup.sh applies the rig-only AppArmor setup after install.sh runs -- otherwise --install mode fails the 7 DNS specs while the host rig passes" \
  "$(grep -vE '^[[:space:]]*#' "$DIR/conformance/install-bringup.sh" | drain_grep -qxF 'rig_apply_apparmor_rig_setup "$VM_NAME"' && echo 1 || echo 0)"
assert "the rig step never names host override paths itself; they live only in the script it hands to 'limactl shell' -- editing the operator's own host profiles would be a silent side effect" \
  "$(grep -vE '^[[:space:]]*#' "$DIR/conformance/_lib.sh" | awk '/^rig_apply_apparmor_rig_setup\(\)/ {p=1} p {print} p && /^}$/ {exit}' | drain_grep -qE 'apparmor.d/(local/)?(dig|nslookup)' && echo 0 || echo 1)"
assert "the only bash -c running the host-override script goes through limactl shell" \
  "$(grep -vE '^[[:space:]]*#' "$DIR/conformance/_lib.sh" | awk 'index($0, "RIG_AA_HOST_SCRIPT\"") {n++; if (index($0, "limactl shell \"$vm\" sudo bash -c")) ok++} END {print (n >= 1 && n == ok) ? 1 : 0}')"
AR_DIR="$(mktemp -d)"
mkdir -p "$AR_DIR/bin" "$AR_DIR/etc/local"
AR_PROFILE="$(awk '/^  cat > \/etc\/apparmor.d\/u7s-default/ {p=1; next} /^U7S_AA_EOF$/ {p=0} p' "$INSTALL")"
printf '%s\n' "$AR_PROFILE" > "$AR_DIR/profile"
cat > "$AR_DIR/bin/limactl" <<'STUB'
#!/bin/bash
shift 2
case "$1" in
  sh) exit 0 ;;
  sudo) shift
    case "$1" in
      cat) cat "$AR_DIR/profile" ;;
      tee) tee "$AR_DIR/profile" ;;
      apparmor_parser) echo reload >> "$AR_DIR/reloads"; [ "${AR_U7S_FAIL:-0}" = 1 ] && exit 1; exit 0 ;;
      bash) echo via-limactl >> "$AR_DIR/hostscript"
        script="$(printf '%s' "$3" | sed -e "s#/etc/apparmor.d#$AR_DIR/etc#g" -e "s#/sys/kernel/security/apparmor/profiles#$AR_DIR/kprofiles#g")"
        bash -c "$script" ;;
    esac ;;
esac
STUB
cat > "$AR_DIR/bin/apparmor_parser" <<'STUB'
#!/bin/bash
echo "$2" >> "$AR_DIR/hostreloads"
[ "${AR_HOST_FAIL:-0}" = 1 ] && exit 1
echo "$(basename "$2") (enforce)" >> "$AR_DIR/kprofiles"
STUB
chmod +x "$AR_DIR/bin/limactl" "$AR_DIR/bin/apparmor_parser"
: > "$AR_DIR/kprofiles"
printf 'profile dig {\n}\n' > "$AR_DIR/etc/dig"
printf 'profile nslookup {\n}\n' > "$AR_DIR/etc/nslookup"
ar_run() { env AR_DIR="$AR_DIR" AR_HOST_FAIL="${AR_HOST_FAIL:-0}" AR_U7S_FAIL="${AR_U7S_FAIL:-0}" PATH="$AR_DIR/bin:$PATH" bash -c 'source "$1"; rig_apply_apparmor_rig_setup vm' _ "$DIR/conformance/_lib.sh" >/dev/null 2>&1; }
ar_want_override='signal (send,receive) peer=@{profile_name}//&u7s-default,'
ar_run && ar_rc=0 || ar_rc=$?
AR_WANT="$(printf '%s\n' "$AR_PROFILE" | awk '{print} /^  signal \(send,receive\) peer=u7s-default\/\/&\*,$/ {print "  signal (send,receive) peer={dig,nslookup}//&u7s-default,"}')"
assert "the --install step inserts exactly the rig-only rule after the anchor in the installed profile and reloads it once -- the reload is what makes running containers pick the rule up" \
  "$([ "$ar_rc" -eq 0 ] && [ "$(cat "$AR_DIR/profile")" = "$AR_WANT" ] && [ "$(wc -l < "$AR_DIR/reloads")" -eq 1 ] && echo 1 || echo 0)"
assert "the host layer writes the dig and nslookup local overrides inside the VM and reloads each profile -- either layer alone still denies BIND's self-signal" \
  "$([ "$(cat "$AR_DIR/etc/local/dig")" = "$ar_want_override"$'\n'"owner /results/** w," ] && [ "$(cat "$AR_DIR/etc/local/nslookup")" = "$ar_want_override" ] && [ "$(wc -l < "$AR_DIR/hostreloads")" -eq 2 ] && [ "$(cat "$AR_DIR/hostscript")" = via-limactl ] && echo 1 || echo 0)"
ar_run && ar_rc=0 || ar_rc=$?
assert "re-running the --install step is a no-op for both layers (no duplicate rule, no extra reload) -- run-all.sh --install is re-run on the same VM" \
  "$([ "$ar_rc" -eq 0 ] && [ "$(cat "$AR_DIR/profile")" = "$AR_WANT" ] && [ "$(wc -l < "$AR_DIR/reloads")" -eq 1 ] && [ "$(wc -l < "$AR_DIR/hostreloads")" -eq 2 ] && echo 1 || echo 0)"
printf 'profile u7s-default {\n}\n' > "$AR_DIR/profile"
rm -f "$AR_DIR/reloads" "$AR_DIR/hostreloads"
ar_run && ar_rc=0 || ar_rc=$?
assert "the --install step fails loud and leaves the profile untouched when the anchor line is missing -- a silently skipped rule would resurface as 7 DNS spec failures" \
  "$([ "$ar_rc" -ne 0 ] && [ "$(cat "$AR_DIR/profile")" = $'profile u7s-default {\n}' ] && [ ! -e "$AR_DIR/reloads" ] && [ ! -e "$AR_DIR/hostreloads" ] && echo 1 || echo 0)"
printf '%s\n' "$AR_PROFILE" > "$AR_DIR/profile"
rm -f "$AR_DIR/reloads" "$AR_DIR/hostreloads" "$AR_DIR/etc/local/dig" "$AR_DIR/etc/local/nslookup" "$AR_DIR/hostscript"
: > "$AR_DIR/kprofiles"
AR_HOST_FAIL=1 ar_run && ar_rc=0 || ar_rc=$?
assert "a failed host-profile reload removes the override it just wrote -- a half-applied override would be loaded by the next unrelated apparmor reload" \
  "$([ "$ar_rc" -ne 0 ] && [ ! -e "$AR_DIR/etc/local/dig" ] && echo 1 || echo 0)"
assert "a failed host layer rolls back the u7s-default rule too, so the step is all-or-nothing and a retry starts from the pristine profile" \
  "$([ "$(cat "$AR_DIR/profile")" = "$AR_PROFILE" ] && [ "$(wc -l < "$AR_DIR/reloads")" -eq 2 ] && echo 1 || echo 0)"
printf '%s\n' "# operator line" > "$AR_DIR/etc/local/dig"
: > "$AR_DIR/kprofiles"
AR_HOST_FAIL=1 ar_run && ar_rc=0 || ar_rc=$?
assert "a failed host reload restores a pre-existing operator override verbatim rather than deleting it" \
  "$([ "$ar_rc" -ne 0 ] && [ "$(cat "$AR_DIR/etc/local/dig")" = "# operator line" ] && echo 1 || echo 0)"
rm -f "$AR_DIR/hostscript"
AR_U7S_FAIL=1 ar_run && ar_rc=0 || ar_rc=$?
assert "a failed u7s-default reload restores the previous profile and never reaches the host layer" \
  "$([ "$ar_rc" -ne 0 ] && [ "$(cat "$AR_DIR/profile")" = "$AR_PROFILE" ] && [ ! -e "$AR_DIR/hostscript" ] && echo 1 || echo 0)"
rm -rf "$AR_DIR"
assert "install.sh points CRI-O at u7s-default via a crio.conf.d drop-in -- without it MariaDB and other self-signalling workloads hang on AppArmor 5 kernels because crio-default lacks the stacked-peer rules" \
  "$(awk '/^cat > \/etc\/crio\/crio.conf.d\/10-apparmor.conf|^  cat > \/etc\/crio\/crio.conf.d\/10-apparmor.conf/ {p=1} p && /^apparmor_profile = "u7s-default"$/ {ok=1} END {print ok ? 1 : 0}' "$INSTALL")"
assert "u7s-default loading is guarded on the apparmor kernel module and apparmor_parser so AppArmor-less hosts still install" \
  "$(grep -qF 'command -v apparmor_parser' "$INSTALL" && grep -qF '/sys/module/apparmor/parameters/enabled' "$INSTALL" && echo 1 || echo 0)"

assert "install.sh removes a stale 10-apparmor.conf when AppArmor is unavailable -- otherwise CRI-O stays pointed at an unloaded profile and sandbox creation fails" \
  "$(awk '/^else$/ {e=1; next} /^fi$/ {e=0} e && /^  rm -f \/etc\/crio\/crio.conf.d\/10-apparmor.conf$/ {ok=1} END {print ok ? 1 : 0}' "$INSTALL")"

# apt resilience: apt-get calls outside the apt_get wrapper bypass the shared
# timeout/retry/lock-wait options.
find_bare_apt() { # stdin: numbered lines; prints those running apt-get outside the wrapper
  local line code
  while IFS= read -r line; do
    case "$line" in *'apt-get "${APT_OPTS[@]}"'*) continue ;; esac
    code="$(printf '%s\n' "$line" | sed -E "s/\"[^\"]*\"//g; s/'[^']*'//g")"
    printf '%s\n' "$code" | drain_grep -qE '^[^#]*\bapt-get ' && printf '%s\n' "$line"
  done
  return 0
}
bare_apt="$(grep -nE '^[^#]*\bapt-get ' "$INSTALL" | find_bare_apt)"
assert "the bare-apt-get scan flags 'echo x; apt-get ...' -- an echo earlier on the line must not exempt a real unwrapped call" \
  "$([ -n "$(printf '1:echo x; apt-get update\n' | find_bare_apt)" ] && echo 1 || echo 0)"
assert "the bare-apt-get scan ignores apt-get named inside an echoed message -- error text must not be flagged" \
  "$([ -z "$(printf '1:echo "run apt-get update"\n' | find_bare_apt)" ] && echo 1 || echo 0)"
assert "every apt-get in install.sh goes through the shared APT_OPTS wrapper -- a bare call hangs or fails on the dpkg lock held by unattended-upgrades on a fresh cloud VM" \
  "$([ -z "$bare_apt" ] && echo 1 || { echo "$bare_apt" >&2; echo 0; })"
assert "APT_OPTS carries the HTTP timeout, Acquire::Retries and dpkg lock wait -- without them install hangs on a silent mirror or aborts on the lock" \
  "$(grep -E '^APT_OPTS=' "$INSTALL" | drain_grep -qF 'Acquire::http::Timeout=30' && grep -E '^APT_OPTS=' "$INSTALL" | drain_grep -qF 'Acquire::Retries=3' && grep -E '^APT_OPTS=' "$INSTALL" | drain_grep -qF 'DPkg::Lock::Timeout=300' && echo 1 || echo 0)"
assert "the pinned cri-o install passes --allow-downgrades -- otherwise re-running install.sh on a host with a newer cri-o aborts instead of converging to the pin" \
  "$(grep -E '^apt_install .*cri-o=' "$INSTALL" | drain_grep -qF -- '--allow-downgrades' && echo 1 || echo 0)"

# apt_install behaviour against a stubbed apt-get on PATH (the stub counts
# install attempts in $STUB_DIR/installs and fails the first $FAIL_FIRST).
STUB_DIR="$(mktemp -d)"
trap 'rm -rf "$DETECT_WORK" "$MANIFEST_WORK" "$NET_WORK" "$RDY_WORK" "$STUB_DIR"' EXIT
cat > "$STUB_DIR/apt-get" <<'STUB'
#!/usr/bin/env bash
case " $* " in
  *" update "*) echo update >> "$STUB_DIR/updates"; exit 0 ;;
esac
echo install >> "$STUB_DIR/installs"
n="$(wc -l < "$STUB_DIR/installs")"
if [ "$n" -le "$FAIL_FIRST" ]; then
  case "$STUB_MODE" in
    other) echo "E: Unable to locate package crun" >&2; exit 100 ;;
    lookalike)
      echo "Fetched 404 kB in 1s (404 kB/s)" >&2
      echo "E: Failed to fetch http://10.404.0.1/crun.deb  Connection failed [IP: 10.404.0.1 80]" >&2
      exit 100 ;;
  esac
  echo "E: Failed to fetch http://mirror.example/ubuntu/pool/crun.deb  404  Not Found [IP: 192.0.2.1 80]" >&2
  exit 100
fi
exit 0
STUB
chmod +x "$STUB_DIR/apt-get"
APT_FUNCS="$(awk '/^APT_OPTS=/ {p=1} p {print} p && /^apt_install\(\) \{$/ {f=1} f && /^}$/ {exit}' "$INSTALL")"
run_apt_install() { # $1 = FAIL_FIRST; prints combined output, returns apt_install's status
  rm -f "$STUB_DIR/installs" "$STUB_DIR/updates"
  PATH="$STUB_DIR:$PATH" STUB_DIR="$STUB_DIR" FAIL_FIRST="$1" STUB_MODE="${2:-404}" bash -c "$APT_FUNCS"'
    APT_INSTALL_RETRY_DELAY=0
    apt_install crun' 2>&1
}
rc=0; out="$(run_apt_install 2)" || rc=$?
assert "a 404 that clears on the third attempt still installs -- a lagging mirror must not abort a first install" \
  "$([ "$rc" -eq 0 ] && [ "$(wc -l < "$STUB_DIR/installs")" -eq 3 ] && echo 1 || echo 0)"
assert "apt-get update re-runs before each retry -- retrying against stale indexes repeats the same 404" \
  "$([ "$(wc -l < "$STUB_DIR/updates")" -eq 2 ] && echo 1 || echo 0)"
rc=0; out="$(run_apt_install 99)" || rc=$?
assert "a persistent 404 fails non-zero after exactly 3 attempts -- the installer must not loop forever or report success" \
  "$([ "$rc" -ne 0 ] && [ "$(wc -l < "$STUB_DIR/installs")" -eq 3 ] && echo 1 || echo 0)"
assert "the final error names the failing URL and the attempt count -- the user needs both to tell a mirror problem from a typo" \
  "$(printf '%s\n' "$out" | drain_grep -q 'failed after 3 attempt.*http://mirror.example/ubuntu/pool/crun.deb' && echo 1 || echo 0)"
rc=0; out="$(run_apt_install 99 other)" || rc=$?
assert "a non-404 apt failure is not retried and fails non-zero -- retrying a broken package name or dpkg error only delays the real error" \
  "$([ "$rc" -ne 0 ] && [ "$(wc -l < "$STUB_DIR/installs")" -eq 1 ] && echo 1 || echo 0)"
rc=0; out="$(run_apt_install 99 lookalike)" || rc=$?
assert "'Fetched 404 kB' and an IP containing 404 do not count as a 404 fetch error -- only apt's fetch-error line may trigger a retry" \
  "$([ "$rc" -ne 0 ] && [ "$(wc -l < "$STUB_DIR/installs")" -eq 1 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Resilient mirror downloads: the relay drops large streams under concurrent
# load (curl 92 / 56). A stubbed curl on PATH replays those failures against
# the real fetch_tarball/download_mirror extracted from install.sh.
# ---------------------------------------------------------------------------
DL_DIR="$(mktemp -d)"
mkdir -p "$DL_DIR/bin"
for i in $(seq 1 40); do printf 'release payload line %s\n' "$i"; done > "$DL_DIR/bin/good.tar.gz"
for i in $(seq 1 40); do printf 'corrupt payload line %s\n' "$i"; done > "$DL_DIR/bin/bad.tar.gz"
DL_GOOD_SUM="$(sha256sum "$DL_DIR/bin/good.tar.gz" | cut -d' ' -f1)"
printf '%s  u7s-test.tar.gz\n' "$DL_GOOD_SUM" > "$DL_DIR/bin/good.sha256"
cat > "$DL_DIR/bin/curl" <<'STUB'
#!/usr/bin/env bash
# STUB_MODE: fail92x2 | partial56 | always56 | badresume | allbad
all="$*"; dest=""; resume=0; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) dest="$2"; shift ;;
    -C) resume=1; shift ;;
    -*) ;;
    *) url="$1" ;;
  esac
  shift
done
echo "$url" >> "$STUB_DIR/urls"
printf '%s\n' "$all" >> "$STUB_DIR/args"
[ -e "$dest" ] && echo 1 >> "$STUB_DIR/present" || echo 0 >> "$STUB_DIR/present"
[ -z "${STUB_SLEEP:-}" ] || sleep "$STUB_SLEEP"
if [ -n "${STUB_GROW:-}" ]; then
  # Slow link: the first STUB_GROW calls append a chunk then time out (28).
  if [ "$(wc -l < "$STUB_DIR/urls")" -le "$STUB_GROW" ]; then
    echo chunk >> "$dest"; echo "curl: (28) Operation too slow" >&2; exit 28
  fi
  echo done >> "$dest"; printf 200; exit 0
fi
if [ -n "${STUB_CODES:-}" ]; then
  # Per-call outcome: "<http_code>[:<curl_exit>]"; the last entry repeats.
  k="$(wc -l < "$STUB_DIR/urls")"
  set -- $STUB_CODES
  [ "$k" -le "$#" ] || k=$#
  spec="${!k}"; code="${spec%%:*}"; crc=22; [ "$spec" = "$code" ] || crc="${spec#*:}"
  if [ "$code" = 200 ]; then echo ok > "$dest"; printf 200; exit 0; fi
  echo "curl: ($crc) The requested URL returned error: $code" >&2
  printf '%s' "$code"; exit "$crc"
fi
case "$url" in
  *.tar.gz)
    n="$(grep -c 'tar.gz$' "$STUB_DIR/urls")"
    half=$(( $(wc -c < "$STUB_DIR/good.tar.gz") / 2 ))
    case "$STUB_MODE" in
      always56) echo "curl: (56) Recv failure: Connection reset by peer" >&2; exit 56 ;;
      fail92x2)
        if [ "$n" -le 2 ]; then echo "curl: (92) HTTP/2 stream 1 was not closed cleanly: INTERNAL_ERROR" >&2; exit 92; fi
        cp "$STUB_DIR/good.tar.gz" "$dest" ;;
      partial56)
        if [ "$n" -eq 1 ]; then head -c "$half" "$STUB_DIR/good.tar.gz" > "$dest"; echo "curl: (56) OpenSSL SSL_read: unexpected eof" >&2; exit 56; fi
        if [ "$resume" -eq 1 ]; then tail -c +"$((half + 1))" "$STUB_DIR/good.tar.gz" >> "$dest"; else cp "$STUB_DIR/good.tar.gz" "$dest"; fi ;;
      badresume)
        if [ "$n" -eq 1 ]; then head -c "$half" "$STUB_DIR/good.tar.gz" > "$dest"; exit 56; fi
        if [ "$resume" -eq 1 ]; then tail -c +"$((half + 1))" "$STUB_DIR/bad.tar.gz" >> "$dest"; else cp "$STUB_DIR/good.tar.gz" "$dest"; fi ;;
      allbad) cp "$STUB_DIR/bad.tar.gz" "$dest" ;;
    esac ;;
  *.sha256) cp "$STUB_DIR/good.sha256" "$dest" ;;
  *.sig) echo sig > "$dest" ;;
esac
printf 200
STUB
chmod +x "$DL_DIR/bin/curl"
DL_FUNCS="$(awk '/^DOWNLOAD_ATTEMPTS=/,/^DOWNLOAD_MAX_SECONDS=/' "$INSTALL"; awk '/^download_mirror\(\) \{/,/^\}/' "$INSTALL"; awk '/^fetch_tarball\(\) \{/,/^\}/' "$INSTALL")"
run_fetch() { # $1 = STUB_MODE, $2 = url; prints combined output + TARBALL_SHA; returns fetch_tarball's status
  rm -f "$DL_DIR/bin/urls" "$DL_DIR/bin/args"
  PATH="$DL_DIR/bin:$PATH" STUB_DIR="$DL_DIR/bin" STUB_MODE="$1" bash -c "$DL_FUNCS"'
    mktemp_disk_dir() { mktemp -d; }
    verify_release_signature() { :; }
    DOWNLOAD_RETRY_DELAY=0
    fetch_tarball "$1" || exit $?
    echo "TARBALL_SHA=$(sha256sum "$TARBALL" | cut -d" " -f1)"
    ls "$TARBALL.part" >/dev/null 2>&1 && echo "PART_LEFT"
    rm -rf "$DOWNLOAD_DIR"' _ "$2" 2>&1
}
DL_URL=https://mirror.example/u7s-test.tar.gz
tar_calls() { grep -c 'tar.gz$' "$DL_DIR/bin/urls" || true; }
tar_args() { grep 'tar.gz$' "$DL_DIR/bin/args" || true; }

rc=0; out="$(run_fetch fail92x2 "$DL_URL")" || rc=$?
assert "two HTTP/2 INTERNAL_ERROR (92) drops then success still installs with exactly 3 attempts -- otherwise the first install dies on a mirror hiccup" \
  "$([ "$rc" -eq 0 ] && [ "$(tar_calls)" -eq 3 ] && printf '%s\n' "$out" | drain_grep -q "TARBALL_SHA=$DL_GOOD_SUM" && echo 1 || echo 0)"
assert "only the third attempt falls back to --http1.1 -- HTTP/2 stream resets must not repeat forever, but HTTP/2 stays the first choice" \
  "$(a=$(tar_args); f=$(printf '%s\n' "$a" | grep -c -- '--http1.1'); e=$(printf '%s\n' "$a" | sed -n '1,2p' | grep -c -- '--http1.1'); [ "$f" -eq 1 ] && [ "$e" -eq 0 ] && echo 1 || echo 0)"

rc=0; out="$(run_fetch partial56 "$DL_URL")" || rc=$?
assert "a connection reset (56) mid-download is resumed with -C - and the final file hashes to the sidecar -- without resume a 124 MB retry restarts from zero under the same load" \
  "$([ "$rc" -eq 0 ] && tar_args | drain_grep -q -- '-C -' && printf '%s\n' "$out" | drain_grep -q "TARBALL_SHA=$DL_GOOD_SUM" && echo 1 || echo 0)"
assert "the verified tarball is renamed out of the .part path -- a leftover .part would mean the verified bytes never reached \$TARBALL" \
  "$(printf '%s\n' "$out" | drain_grep -q PART_LEFT && echo 0 || echo 1)"

rc=0; out="$(run_fetch badresume "$DL_URL")" || rc=$?
assert "a resumed download that fails sha256 is deleted and re-fetched clean (last request without -C -), and the installed bytes are the good ones -- a bad splice must never be accepted" \
  "$([ "$rc" -eq 0 ] && [ "$(tar_calls)" -eq 3 ] && [ "$(tar_args | tail -n1 | grep -c -- '-C -')" -eq 0 ] && printf '%s\n' "$out" | drain_grep -q "TARBALL_SHA=$DL_GOOD_SUM" && echo 1 || echo 0)"
rc=0; out="$(run_fetch allbad "$DL_URL")" || rc=$?
assert "a tarball that never matches its sha256 aborts non-zero after exactly one clean re-download -- a tampered or truncated tarball must not be accepted or looped on" \
  "$([ "$rc" -ne 0 ] && [ "$(tar_calls)" -eq 2 ] && ! printf '%s\n' "$out" | drain_grep -q TARBALL_SHA && echo 1 || echo 0)"

rc=0; out="$(run_fetch always56 "$DL_URL")" || rc=$?
assert "a dead mirror fails non-zero after exactly 6 attempts -- the installer must neither hang nor report success" \
  "$([ "$rc" -ne 0 ] && [ "$(tar_calls)" -eq 6 ] && echo 1 || echo 0)"
assert "the final error names the URL, the attempt count and the last curl error -- the user needs them to tell a mirror outage from a local network fault" \
  "$(printf '%s\n' "$out" | drain_grep -q "$DL_URL failed after 6 attempt.*curl exit 56: curl: (56) Recv failure" && echo 1 || echo 0)"
assert "every attempt keeps --proto =https,file, --proto-redir =https, --tlsv1.2 and -fsSL -- retries must not downgrade transport security" \
  "$([ "$(tar_args | wc -l)" -eq 6 ] && [ "$(tar_args | grep -c -- "--proto =https,file --proto-redir =https --tlsv1.2 -fsSL")" -eq 6 ] && echo 1 || echo 0)"
assert "every attempt carries a stall guard (--speed-limit/--speed-time) -- a hung stream must be abandoned and retried, not waited out" \
  "$([ "$(tar_args | grep -c -- '--speed-limit .* --speed-time ')" -eq 6 ] && echo 1 || echo 0)"

FL0="$(mktemp -d)"; : > "$FL0/u7s-test.tar.gz.sig"; : > "$FL0/u7s-test.tar.gz.sha256.sig"
rc=0; out="$(run_fetch always56 "file://$FL0/u7s-test.tar.gz")" || rc=$?
rm -rf "$FL0"
assert "a file:// URL gets exactly one curl call and no retries -- a local path has no network hiccup to wait out" \
  "$([ "$rc" -ne 0 ] && [ "$(tar_calls)" -eq 1 ] && echo 1 || echo 0)"

# HTTP-status branches of download_mirror, driven by STUB_CODES
# ("<http_code>[:<curl_exit>]" per call, last repeats). $dest is pre-seeded with
# stale bytes; the stub logs whether $dest existed at the start of each call.
run_dm() { # $1 = STUB_CODES; prints output, returns download_mirror's status
  rm -f "$DL_DIR/bin/urls" "$DL_DIR/bin/args" "$DL_DIR/bin/present"
  local d; d="$(mktemp -d)"; [ -n "${DM_NODEST:-}" ] || echo stale > "$d/dest"
  PATH="$DL_DIR/bin:$PATH" STUB_DIR="$DL_DIR/bin" STUB_CODES="$1" bash -c "$DL_FUNCS"'
    DOWNLOAD_RETRY_DELAY="${DM_DELAY:-0}"; DOWNLOAD_DIR="$1"; DOWNLOAD_DEADLINE=$((SECONDS + ${DM_WINDOW:-100}))
    download_mirror https://mirror.example/x.tar.gz "$1/dest" resume; rc=$?
    ls "$1" | grep -c "^err" | sed "s/^/ERR_LEFT=/"
    exit $rc' _ "$d" 2>&1
  local r=$?; rm -rf "$d"; return $r
}
for c in 404 403 400; do
  rc=0; out="$(run_dm "$c")" || rc=$?
  assert "HTTP $c is permanent: exactly 1 attempt and non-zero -- retrying a missing/forbidden release 6x only delays the real error" \
    "$([ "$rc" -ne 0 ] && [ "$(tar_calls)" -eq 1 ] && echo 1 || echo 0)"
done
for c in 500 503 408 429; do
  rc=0; out="$(run_dm "$c 200")" || rc=$?
  assert "HTTP $c is transient: retried and then succeeds on attempt 2 -- giving up would fail installs on a mirror blip or rate limit" \
    "$([ "$rc" -eq 0 ] && [ "$(tar_calls)" -eq 2 ] && echo 1 || echo 0)"
done
rc=0; out="$(run_dm "416 200")" || rc=$?
assert "HTTP 416 deletes the partial file before retrying -- resuming past EOF of a stale partial would 416 forever" \
  "$([ "$rc" -eq 0 ] && [ "$(tar_calls)" -eq 2 ] && [ "$(tr -d '\n' < "$DL_DIR/bin/present")" = 10 ] && echo 1 || echo 0)"
rc=0; out="$(run_dm "000:33 200")" || rc=$?
assert "curl exit 33 (server cannot resume) deletes the partial file before retrying -- otherwise every retry asks for the same unsupported range" \
  "$([ "$rc" -eq 0 ] && [ "$(tar_calls)" -eq 2 ] && [ "$(tr -d '\n' < "$DL_DIR/bin/present")" = 10 ] && echo 1 || echo 0)"
rc=0; out="$(run_dm "500")" || rc=$?
assert "the stderr scratch file is gone after a failed download -- no leak on the error path" \
  "$(printf '%s\n' "$out" | drain_grep -q 'ERR_LEFT=0' && echo 1 || echo 0)"

rc=0; out="$(DM_NODEST=1 run_dm "500 200")" || rc=$?
assert "a first-attempt failure with no partial file prints no 'No such file or directory' -- the size probes must not leak shell redirect errors into every install's output" \
  "$([ "$rc" -eq 0 ] && ! printf '%s\n' "$out" | drain_grep -q 'No such file' && echo 1 || echo 0)"

# file:// tarballs stay signature-verified: missing signatures are refused with a
# clear error, present ones are verified.
FL_DIR="$(mktemp -d)"
cp "$DL_DIR/bin/good.tar.gz" "$FL_DIR/u7s-test.tar.gz"
cp "$DL_DIR/bin/good.sha256" "$FL_DIR/u7s-test.tar.gz.sha256"
run_file_fetch() { # prints output; VERIFY_CALLS=<n> counts verify_release_signature calls
  bash -c "$DL_FUNCS"'
    mktemp_disk_dir() { mktemp -d; }
    verify_release_signature() { echo VERIFY_CALL; }
    DOWNLOAD_RETRY_DELAY=0
    fetch_tarball "file://$1/u7s-test.tar.gz" || exit $?
    echo "TARBALL_SHA=$(sha256sum "$TARBALL" | cut -d" " -f1)"
    rm -rf "$DOWNLOAD_DIR"' _ "$FL_DIR" 2>&1
}
rc=0; out="$(run_file_fetch)" || rc=$?
assert "a file:// tarball with no .sig is refused up front with a message naming the .sig path and telling the operator to pass an unsigned local tarball via --tarball <path> -- not a bare curl 'file not found' on a signature the operator never knew was required" \
  "$([ "$rc" -ne 0 ] && printf '%s\n' "$out" | drain_grep -q 'u7s-test.tar.gz.sig and .*must exist' && printf '%s\n' "$out" | drain_grep -q -- 'unsigned local tarball, pass it as --tarball <path>' && ! printf '%s\n' "$out" | drain_grep -q 'Downloading release tarball' && echo 1 || echo 0)"
echo sig > "$FL_DIR/u7s-test.tar.gz.sig"; echo sig > "$FL_DIR/u7s-test.tar.gz.sha256.sig"
rc=0; out="$(run_file_fetch)" || rc=$?
assert "a file:// tarball that has signatures still gets them verified -- present signatures must never be silently ignored" \
  "$([ "$rc" -eq 0 ] && [ "$(printf '%s\n' "$out" | grep -c VERIFY_CALL)" -eq 2 ] && echo 1 || echo 0)"
rm -rf "$FL_DIR"

# Progress vs stuck: a slow link that times out every attempt but keeps growing
# the partial file must keep resuming past DOWNLOAD_ATTEMPTS.
rc=0; out="$(STUB_GROW=10 run_dm "")" || rc=$?
assert "10 timeouts that each advanced the partial file still end in success -- a slow but advancing link must not die after 6 attempts, only no-progress counts (calls: $(tar_calls))" \
  "$([ "$rc" -eq 0 ] && [ "$(tar_calls)" -eq 11 ] && echo 1 || echo 0)"
assert "every attempt keeps the 1 KB/s stall floor -- 10 KB/s would abort a live slow link" \
  "$([ "$(grep -c -- '--speed-limit 1024 --speed-time 10' "$DL_DIR/bin/args")" -eq 11 ] && echo 1 || echo 0)"

# Deadline already exhausted: curl never runs and the error says so.
rc=0; out="$(DM_WINDOW=0 run_dm "200")" || rc=$?
assert "an exhausted deadline makes zero curl calls, fails non-zero and says the deadline was exhausted -- not 'after 1 attempt(s)', which would blame a mirror that was never contacted" \
  "$([ "$rc" -ne 0 ] && [ ! -e "$DL_DIR/bin/urls" ] && printf '%s\n' "$out" | drain_grep -q 'overall 1800s deadline' && ! printf '%s\n' "$out" | drain_grep -q 'attempt(s)' && echo 1 || echo 0)"

# Backoff sleep must not run past the deadline.
t0=$SECONDS; rc=0; out="$(DM_DELAY=100 DM_WINDOW=3 run_dm "500")" || rc=$?
assert "retry sleep is clamped to the time left -- with a 100s backoff and 3s deadline the run must end in about 3s, not 100s (took $((SECONDS - t0))s)" \
  "$([ "$rc" -ne 0 ] && [ "$((SECONDS - t0))" -lt 20 ] && echo 1 || echo 0)"

# One deadline for the whole fetch: each download starts with less time than the
# previous one (the first tarball call sleeps 2s), sidecars/signatures included,
# so a failed verification cannot buy a second full budget.
rc=0; out="$(STUB_SLEEP=2 run_fetch allbad "$DL_URL")" || rc=$?
maxes="$(sed -n 's/.*--max-time \([0-9]*\).*/\1/p' "$DL_DIR/bin/args")"
assert "every fetch_tarball download (tarball, sidecar, both .sig, re-download) carries the stall guard, https-only flags and --max-time -- a flag missing on one fetch is an unguarded hang or downgrade" \
  "$([ "$(wc -l < "$DL_DIR/bin/args")" -eq 5 ] && [ "$(grep -c -- "--proto =https,file --proto-redir =https --tlsv1.2 -fsSL .*--speed-limit .* --speed-time .*--max-time " "$DL_DIR/bin/args")" -eq 5 ] && echo 1 || echo 0)"
assert "--max-time shrinks across downloads (budget is one overall deadline, not 1800s per call) -- otherwise a failed verification doubles the tarball budget (got: $(echo $maxes))" \
  "$(echo "$maxes" | awk 'NR==1 && $1>1800 {bad=1} NR>1 && $1>1798 {bad=1} NR==5 && $1>1798 {bad=1} END {print (NR==5 && !bad) ? 1 : 0}')"

# An interrupt mid-download must not leave the stderr scratch file behind.
DL_TMP="$DL_DIR/created"
{ MKTEMP_LOG="$DL_TMP" bash -c "$DL_FUNCS"'
  mktemp() { local p; p="$(command mktemp "$@")" || return; echo "$p" >> "$MKTEMP_LOG"; echo "$p"; }
  mktemp_disk_dir() { mktemp -d; }
  trap '"'"'rm -rf ${DOWNLOAD_DIR:+"$DOWNLOAD_DIR"}'"'"' EXIT
  curl() { kill -TERM $$; sleep 1; }
  fetch_tarball https://mirror.example/u7s-test.tar.gz' >/dev/null 2>&1 || true; } 2>/dev/null
DL_LEAKED=""
while read -r p; do [ ! -e "$p" ] || DL_LEAKED="$DL_LEAKED $p"; done < "$DL_TMP"
assert "SIGTERM/SIGINT mid-download leaves no temp file behind -- the stderr scratch file must be under the EXIT-trapped download dir (leaked:${DL_LEAKED:- none}; created $(wc -l < "$DL_TMP") paths)" \
  "$([ -z "$DL_LEAKED" ] && [ "$(wc -l < "$DL_TMP")" -ge 2 ] && echo 1 || echo 0)"
rm -rf "$DL_DIR"

# ---------------------------------------------------------------------------
# Lima rig vs install.sh: the rig's u7s-default profile must be install.sh's
# plus exactly one rig-only rule.
# ---------------------------------------------------------------------------
LIMA_START="$DIR/conformance/lima-start.sh"
RIG_RULE='  signal (send,receive) peer={dig,nslookup}//&u7s-default,'
INSTALL_AA="$(awk '/^  cat > \/etc\/apparmor.d\/u7s-default/ {p=1; next} /^U7S_AA_EOF$/ {p=0} p' "$INSTALL")"
# Run the rig's own extract+insert statements (not a copy), with $0 inside
# scripts/conformance/ so its "$(dirname "$0")/../install.sh" resolves.
RIG_SNIPPET="$(awk '/^AA_PROFILE="\$\(awk/ {p=1} /^AA_CRIO_CONF=/ {p=0} p' "$LIMA_START")"
RIG_AA="$(bash -c "source \"$DIR/conformance/_lib.sh\"; $RIG_SNIPPET"$'\nprintf "%s\\n" "$AA_PROFILE"' "$DIR/conformance/x" 2>/dev/null || true)"
assert "rig's effective u7s-default profile is install.sh's profile plus exactly the one rig-only signal rule -- otherwise the conformance rig silently drifts from the profile users actually run" \
  "$([ -n "$INSTALL_AA" ] && ! printf '%s\n' "$INSTALL_AA" | drain_grep -qxF "$RIG_RULE" && [ "$RIG_AA" = "$(printf '%s\n' "$INSTALL_AA" | awk -v r="$RIG_RULE" '{print} /^  signal \(send,receive\) peer=u7s-default\/\/&\*,$/ {print r}')" ] && echo 1 || echo 0)"
assert_true "install.sh carries the rig-mirror comment -- without it a profile edit would not prompt updating lima-start.sh, and the rig would drift from what users run" \
  grep -q 'Lima conformance rig mirror: scripts/conformance/lima-start.sh' "$INSTALL"
assert_true "lima-start.sh carries the rig-only-rule comment -- without it the rule's absence from install.sh looks like an omission and gets 'fixed' on one side only, drifting the rig from what users run" \
  grep -q 'This rig-only u7s-default rule is intentionally NOT in install.sh' "$LIMA_START"

# ---------------------------------------------------------------------------
# Node name validation: the kubelet stamps the name into the
# kubernetes.io/hostname label (value <= 63 chars), which the apiserver
# enforces. A longer name (explicit, or a long cloud hostname) must be refused
# before install.sh changes the host, not fail at kubelet registration.
# ---------------------------------------------------------------------------
NN_WORK="$(mktemp -d)"
trap 'rm -rf "$DETECT_WORK" "$MANIFEST_WORK" "$NET_WORK" "$NN_WORK"' EXIT
{
  echo 'set -uo pipefail'
  grep -F 'normalize_node_name() {' "$INSTALL"
  awk '$0 == "validate_node_name() {" {p=1} p {print} p && /^}$/ {exit}' "$INSTALL"
  echo 'hostname() { printf "%s" "$FAKE_HOSTNAME"; }'
  awk '/^# --- Defaults: node name/ {p=1; next} /^if \[ -z "\$IFACE" \]; then$/ {p=0} p' "$INSTALL"
  echo 'echo "resolved=$NODE_NAME"'
} > "$NN_WORK/run.sh"
assert "node-name validation was extracted from install.sh (if this fails the cases below test nothing)" \
  "$(grep -qF 'validate_node_name "$NODE_NAME" || exit 1' "$NN_WORK/run.sh" && grep -qx 'validate_node_name() {' "$NN_WORK/run.sh" && echo 1 || echo 0)"

# nn_run <explicit --node-name or ""> <hostname>: sets NN_STATUS/NN_OUT.
nn_run() {
  NN_STATUS=0
  NN_OUT="$(NODE_NAME="$1" FAKE_HOSTNAME="$2" bash "$NN_WORK/run.sh" 2>&1)" || NN_STATUS=$?
}
n63="$(printf 'a%.0s' $(seq 63))"
n64="${n63}a"
nn_run "$n63" host
assert "a 63-char --node-name is accepted: it is exactly the label-value limit, refusing it would reject valid hosts" \
  "$([ "$NN_STATUS" -eq 0 ] && echo 1 || echo 0)"
nn_run "$n64" host
assert "a 64-char --node-name is refused, or kubelet registration fails late once the apiserver validates the hostname label" \
  "$([ "$NN_STATUS" -ne 0 ] && echo 1 || echo 0)"
assert "the refusal names the 63-char limit and --node-name so the operator knows the fix" \
  "$([[ "$NN_OUT" == *"limit is 63"* && "$NN_OUT" == *"--node-name"* ]] && echo 1 || echo 0)"
nn_run "" "$n64"
assert "a derived hostname over 63 chars (long cloud instance name) is refused, not just an explicit flag" \
  "$([ "$NN_STATUS" -ne 0 ] && echo 1 || echo 0)"
nn_run "" "Host-A"
assert "an uppercase hostname is lowercased then accepted: validating before normalizing would refuse valid hosts" \
  "$([ "$NN_STATUS" -eq 0 ] && [[ "$NN_OUT" == *"resolved=host-a"* ]] && echo 1 || echo 0)"
nn_run "bad_name" host
assert "a name with an invalid character ('_') is refused: it is not a DNS-1123 name and the Node would be rejected" \
  "$([ "$NN_STATUS" -ne 0 ] && echo 1 || echo 0)"
nn_run "-lead" host
assert "a name starting with '-' is refused as not DNS-1123" \
  "$([ "$NN_STATUS" -ne 0 ] && echo 1 || echo 0)"
nn_run "a..b" host
assert "a name with an empty DNS label ('..') is refused" \
  "$([ "$NN_STATUS" -ne 0 ] && echo 1 || echo 0)"
nn_run "node-1.example.com" host
assert "a dotted DNS-1123 subdomain is accepted (FQDN hostnames are common)" \
  "$([ "$NN_STATUS" -eq 0 ] && echo 1 || echo 0)"

# ---------------------------------------------------------------------------
# Pre-keyring sa.key preflight: a re-run over an install whose sa.key is the
# old PEM RSA key must stop with the remedy instead of restarting an apiserver
# that crash-loops on it. The function is extracted from install.sh's source.
# ---------------------------------------------------------------------------
SA_FN="$MANIFEST_WORK/sa-fn.sh"
awk '/^check_sa_key_format\(\) \{$/,/^\}$/' "$INSTALL" > "$SA_FN"
assert_true "check_sa_key_format is present in install.sh" test -s "$SA_FN"
SA_DIR="$MANIFEST_WORK/sa-state"
mkdir -p "$SA_DIR"
sa_check() { bash -c '. "$1"; check_sa_key_format "$2"' _ "$SA_FN" "$1" 2>"$SA_DIR/stderr"; }

printf -- '-----BEGIN RSA PRIVATE KEY-----\nlegacy\n-----END RSA PRIVATE KEY-----\n' > "$SA_DIR/rsa.key"
assert_false "a pre-keyring PEM sa.key is refused (the apiserver would crash-loop on it after the restart)" \
  sa_check "$SA_DIR/rsa.key"
assert_true "the refusal prints the backup-and-delete remedy" \
  grep -qF "mv $SA_DIR/rsa.key $SA_DIR/rsa.key.pre-keyring.bak" "$SA_DIR/stderr"
assert_true "the refusal warns that issued ServiceAccount tokens are invalidated" \
  grep -qF 'invalidates every issued ServiceAccount token' "$SA_DIR/stderr"
assert_true "the refused key is left untouched (replacing it is the operator's call)" \
  grep -qF 'legacy' "$SA_DIR/rsa.key"

# Same shape as serde_json::to_vec_pretty(KeyringFile) in crates/apiserver/src/sa_keys.rs.
printf '{\n  "keys": [\n    {\n      "kid": "k",\n      "private_key": "AA==",\n      "sign_from": 1\n    }\n  ]\n}' > "$SA_DIR/ring.key"
assert_true "a keyring-format sa.key is left alone (an upgrade must not be blocked)" \
  sa_check "$SA_DIR/ring.key"
assert_true "an absent sa.key (fresh install, worker) passes" \
  sa_check "$SA_DIR/absent.key"
if [ "$(id -u)" -ne 0 ]; then
  cp "$SA_DIR/ring.key" "$SA_DIR/unreadable.key"
  chmod 000 "$SA_DIR/unreadable.key"
  assert_false "an unreadable sa.key is refused" sa_check "$SA_DIR/unreadable.key"
  assert_true "an unreadable sa.key reports 'cannot read', not a false pre-keyring diagnosis that sends the operator to discard a valid key" \
    grep -qF "cannot read $SA_DIR/unreadable.key" "$SA_DIR/stderr"
  assert_false "an unreadable sa.key does not get the pre-keyring remedy" \
    grep -qF 'pre-keyring' "$SA_DIR/stderr"
  chmod 600 "$SA_DIR/unreadable.key"
fi
assert_true "the keyring shape the preflight matches is still the apiserver's KeyringFile" \
  grep -qE '^struct KeyringFile \{$' "$ROOT_DIR/crates/apiserver/src/sa_keys.rs"
assert_true "the preflight runs before the apiserver is restarted" \
  test "$(grep -n '^check_sa_key_format "\$STATE_DIR/sa.key" || exit 1$' "$INSTALL" | cut -d: -f1)" -lt \
    "$(grep -n '^if ! systemctl restart u7s-apiserver.service; then$' "$INSTALL" | cut -d: -f1)"

# --- 0600 config and unit files ---------------------------------------------
PRIV_WORK="$(mktemp -d)"
mode_of() { stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1"; }
{
  awk '/^write_private\(\) \{$/,/^}$/' "$INSTALL"
  echo 'umask 022'
  echo 'echo fresh | write_private "$1/new"'
  echo 'echo old > "$1/old"; chmod 644 "$1/old"; echo replaced | write_private "$1/old"'
} > "$PRIV_WORK/runner.sh"
bash "$PRIV_WORK/runner.sh" "$PRIV_WORK"
assert "write_private creates 0600 even under umask 022 -- kubelet-config and unit files must not be world-readable (CIS 4.1.1/4.1.9)" \
  "$([ "$(mode_of "$PRIV_WORK/new")" = 600 ] && [ "$(cat "$PRIV_WORK/new")" = fresh ] && echo 1 || echo 0)"
assert "write_private tightens a 0644 file left by an older install on upgrade -- otherwise existing hosts stay exposed" \
  "$([ "$(mode_of "$PRIV_WORK/old")" = 600 ] && [ "$(cat "$PRIV_WORK/old")" = replaced ] && [ "$(ls -A "$PRIV_WORK" | wc -l)" -eq 3 ] && echo 1 || echo 0)"
FAIL_RUNNER="$PRIV_WORK/fail.sh"
{
  awk '/^write_private\(\) \{$/,/^}$/' "$INSTALL"
  cat <<'RUN'
d="$1"
echo keep > "$d/dest"
mv() { echo "tmpname=$(basename "$2")"; return 1; }
rc=0; echo new | write_private "$d/dest" || rc=$?
echo "mv_rc=$rc"
unset -f mv
mktemp() { return 1; }
rc=0; echo new | write_private "$d/dest" || rc=$?
echo "mktemp_rc=$rc"
RUN
} > "$FAIL_RUNNER"
FAIL_OUT="$(bash "$FAIL_RUNNER" "$PRIV_WORK" 2>&1)"
assert "write_private fails nonzero when mv or mktemp fails, removes its temp file and leaves the old destination intact -- a half-written unit or kubelet-config must never replace a working one" \
  "$(printf '%s\n' "$FAIL_OUT" | drain_grep -qx 'mv_rc=1' && printf '%s\n' "$FAIL_OUT" | drain_grep -qx 'mktemp_rc=1' && [ "$(cat "$PRIV_WORK/dest")" = keep ] && [ "$(ls -A "$PRIV_WORK" | wc -l)" -eq 5 ] && echo 1 || echo 0)"
assert "write_private stages through a dotfile beside the destination, so no half-written <unit>.XXXXXX appears in /etc/systemd/system" \
  "$(printf '%s\n' "$FAIL_OUT" | drain_grep -qE '^tmpname=\.dest\.[A-Za-z0-9]+$' && echo 1 || echo 0)"
assert_false "no systemd unit or kubelet-config.yaml is written with a bare 'cat >' (default umask 0644)" \
  grep -qE '^ *cat > ("\$STATE_DIR/kubelet-config\.yaml"|/etc/systemd/system/)' "$INSTALL"
rm -rf "$PRIV_WORK"

# --- --enable-controller / KCM_DISABLED_CONTROLLERS ---------------------------
eval "$(sed -n '/^# BEGIN kcm_controller_excludes$/,/^# END kcm_controller_excludes$/p' "$INSTALL")"
KCM_DISABLED_CONTROLLERS="$(sed -n 's/^KCM_DISABLED_CONTROLLERS="\(.*\)"$/\1/p' "$INSTALL")"
assert_true "install.sh exposes KCM_DISABLED_CONTROLLERS and kcm_controller_excludes to the test" \
  test -n "$KCM_DISABLED_CONTROLLERS"
all_excl="$(kcm_controller_excludes "")"
assert "with nothing re-enabled every disabled controller is excluded as -<name>-controller -- a wrong suffix is an unknown name and crash-loops KCM" \
  "$([ "$all_excl" = "$(for d in $KCM_DISABLED_CONTROLLERS; do printf ',-%s-controller' "$d"; done)" ] && echo 1 || echo 0)"
one_excl="$(kcm_controller_excludes "storage-version-migrator, resourceclaim")"
assert "--enable-controller drops exactly the named controllers from the exclusions, so the feature's controller really runs" \
  "$([[ "$one_excl" != *storage-version-migrator* && "$one_excl" != *resourceclaim* && "$one_excl" == *-ttl-controller* ]] && echo 1 || echo 0)"
assert_false "an unknown --enable-controller name fails at install time, not as a KCM crash-loop" \
  kcm_controller_excludes "not-a-controller" 2>/dev/null
assert_false "a controller u7s does not disable (ttl-after-finished) is rejected rather than silently ignored" \
  kcm_controller_excludes "ttl-after-finished" 2>/dev/null
assert_true "the kcm unit splices KCM_CONTROLLER_EXCLUDES into --controllers" \
  grep -qF -- '-service-cidr-controller$KCM_CONTROLLER_EXCLUDES ' "$INSTALL"
# Golden: the full --controllers value with every default exclusion. The expected
# string is written out by hand from upstream release-1.37 controller names, so a
# typo in KCM_DISABLED_CONTROLLERS (an unknown name crash-loops KCM) fails here.
kcm_line="$(awk '$0 == "write_private /etc/systemd/system/u7s-kcm.service <<EOF" {p=1; next} p && /^EOF$/ {exit} p && /^ExecStart=/ {print}' "$INSTALL")"
KCM_CONTROLLER_EXCLUDES="$all_excl" STATE_DIR=/s BIN_DIR=/b POD_CLUSTER_CIDR=10.244.0.0/16 SERVICE_CIDR=10.96.0.0/12 KCM_NODE_CIDR_MASK_FLAGS=
rendered_kcm="$(eval "cat <<EOF
$kcm_line
EOF")"
rendered_controllers="$(grep -o -e '--controllers=[^ ]*' <<<"$rendered_kcm")"
want_controllers='--controllers=*,bootstrap-signer-controller,token-cleaner-controller,-clusterrole-aggregation-controller,-service-cidr-controller,-certificatesigningrequest-cleaner-controller,-persistentvolume-expander-controller,-resourceclaim-controller,-device-taint-eviction-controller,-ttl-controller,-legacy-serviceaccount-token-cleaner-controller,-validatingadmissionpolicy-status-controller,-storage-version-migrator-controller,-storageversion-garbage-collector-controller,-kube-apiserver-serving-clustertrustbundle-publisher-controller,-podcertificaterequest-cleaner-controller,-podgroup-protection-controller'
assert "the rendered KCM --controllers carries exactly the 12 upstream controller names, so a typo in the disabled list cannot ship" \
  "$([ "$rendered_controllers" = "$want_controllers" ] && echo 1 || echo 0)"
upstream_names="$ROOT_DIR/scripts/testdata/kcm-controller-names.txt"
assert "the upstream names fixture is non-empty (if this fails the next checks test nothing)" \
  "$([ "$(grep -vc '^#' "$upstream_names")" -gt 40 ] && echo 1 || echo 0)"
for d in $KCM_DISABLED_CONTROLLERS; do
  assert "KCM_DISABLED_CONTROLLERS entry '$d' is an upstream release-1.37 controller (an unknown name crash-loops KCM), independent of the golden string above" \
    "$(grep -qxF -- "$d-controller" "$upstream_names" && echo 1 || echo 0)"
done
rig_excl="$(sed -n 's/^KCM_TRIM_EXCLUDE="${KCM_TRIM_EXCLUDE:-\(.*\)}"$/\1/p' "$ROOT_DIR/scripts/conformance/kcm-mode.sh")"
assert "the conformance rig's trim set equals what install.sh disables, so the gate validates what ships" \
  "$([ "$(tr ',' '\n' <<<"$rig_excl" | sort)" = "$(tr ',' '\n' <<<"$all_excl" | sed '/^$/d' | sort)" ] && echo 1 || echo 0)"

echo ""
echo "Results:${PASS} passed, ${FAIL} failed"
if [ "$FAIL" -gt 0 ]; then
  exit 1
fi
