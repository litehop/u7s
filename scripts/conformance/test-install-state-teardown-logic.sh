#!/usr/bin/env bash
# Logic tests for run-all.sh's automatic install-teardown of VMs left in install state.
#
# Why it matters: a VM that ran install.sh keeps u7s units running; a host-rig bring-up on
# top of them fails with "node has no IPv4 podCIDR". Without the automatic teardown every
# operator and agent must remember a manual step first, and a clean VM must never be torn
# down (that would wipe a working rig VM's state for nothing). The converse holds for
# run-all.sh --install: a VM left in host-rig state is unrigged first, a clean one is not.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
REAL_BASH="$(command -v bash)"
# shellcheck source=scripts/conformance/_lib.sh
source "$DIR/_lib.sh"

PASS=0
FAIL=0
check() {
  local label="$1" expected="$2" actual="$3"
  if [ "$expected" = "$actual" ]; then
    echo "PASS: $label"; PASS=$((PASS + 1))
  else
    echo "FAIL: $label -- expected '$expected', got '$actual'"; FAIL=$((FAIL + 1))
  fi
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir "$TMP/bin" "$TMP/guest-bin"
PORT=59999

# limactl stub. Status comes from $TMP/status-<vm> (default Running); `start` flips it to
# Running. The marker probe (`shell <vm> sh -c <script>`) answers present only when the script
# names the real marker path and <vm> is listed in $TMP/install-state; $TMP/probe-fails makes it
# exit 255 (ssh failure) and $TMP/probe-garbage makes it print noise. `shell <vm> sudo bash -c`
# runs the script locally against guest-bin stubs. Every call is logged.
cat > "$TMP/bin/limactl" <<EOF
#!$REAL_BASH
echo "limactl \$*" >> "$TMP/calls.log"
case "\$1" in
  list)
    case "\$*" in
      *'{{.Name}} {{.Status}}'*) echo "vm-a Running" ;;
      *'{{.Name}}'*) echo vm-a ;;
      *) cat "$TMP/status-\${@: -1}" 2>/dev/null || echo Running ;;
    esac ;;
  start) echo Running > "$TMP/status-\$2" ;;
  template) echo '$(lima_pin_stamp "$DIR/../../lima/kubelet.yaml")' ;;
  shell)
    if [ "\$3" = sh ]; then
      [ ! -e "$TMP/probe-fails" ] || exit 255
      [ ! -e "$TMP/probe-garbage" ] || { echo "Permission denied"; exit 0; }
      if { case "\$5" in *"$INSTALL_STATE_MARKER"*) grep -qx "\$2" "$TMP/install-state" ;; *) false ;; esac; } || { case "\$5" in *"$INSTALL_STATE_LEGACY_UNIT"*) grep -qx "\$2" "$TMP/legacy-state" ;; *) false ;; esac; } || { case "\$5" in *"$RIG_STATE_MARKER"*) grep -qx "\$2" "$TMP/rig-state" ;; *) false ;; esac; } || { case "\$5" in *"$RIG_STATE_LEGACY_UNIT"*) grep -qx "\$2" "$TMP/rig-legacy-state" ;; *) false ;; esac; }; then echo present; else echo absent; fi
    elif [ "\$3" = sudo ]; then
      case "\$4" in
        sha256sum) [ -e "$TMP/ca-\$2" ] && echo "\$(cat "$TMP/ca-\$2")  \$5" ;;
        sh)
          case "\$6" in
            *sha256sum*)
              [ ! -e "$TMP/ssh-fails-ca-\$2" ] || exit 255
              if [ -e "$TMP/ca-\$2" ]; then echo "\$(cat "$TMP/ca-\$2")  $INSTALL_STATE_DIR/ca.pem"; else echo absent; fi ;;
            *)
              [ ! -e "$TMP/ssh-fails-kubeconfig-\$2" ] || exit 255
              if [ -e "$TMP/joined-\$2" ]; then echo present; else echo absent; fi ;;
          esac ;;
        *) PATH="$TMP/guest-bin:\$PATH" $REAL_BASH -c "\$6" ;;
      esac
    fi ;;
esac
EOF
# bash stub: logs argv; install-teardown.sh fails for VMs listed in $TMP/teardown-fails.
cat > "$TMP/bin/bash" <<EOF
#!$REAL_BASH
printf '%s\n' "\$*" >> "$TMP/calls.log"
case "\$*" in
  *install-teardown.sh*) for v in \$(cat "$TMP/teardown-fails"); do case "\$*" in *"--vm \$v "*) exit 1 ;; esac; done ;;
  *lima-unrig.sh*) for v in \$(cat "$TMP/unrig-fails"); do case "\$*" in *"--vm \$v") exit 1 ;; esac; done ;;
esac
EOF
# Guest-side stubs for reset.sh's wipe script: find logs instead of deleting anything.
for c in systemctl pkill findmnt; do printf '#!%s\nexit 0\n' "$REAL_BASH" > "$TMP/guest-bin/$c"; done
printf '#!%s\necho "find $*" >> "%s/find.log"\n' "$REAL_BASH" "$TMP" > "$TMP/guest-bin/find"
chmod +x "$TMP/bin/limactl" "$TMP/bin/bash" "$TMP/guest-bin/"*
export PATH="$TMP/bin:$PATH"

reset_fixture() {
  : > "$TMP/calls.log"; : > "$TMP/install-state"; : > "$TMP/legacy-state"; : > "$TMP/teardown-fails"
  : > "$TMP/rig-state"; : > "$TMP/rig-legacy-state"; : > "$TMP/unrig-fails"
  rm -f "$TMP"/status-* "$TMP"/joined-* "$TMP"/ca-* "$TMP"/ssh-fails-* "$TMP/probe-fails" "$TMP/probe-garbage" "$TMP/find.log"
}
teardowns() { grep -c 'install-teardown.sh' "$TMP/calls.log" || true; }

reset_fixture
echo vm-a > "$TMP/install-state"
echo vm-b >> "$TMP/install-state"
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT vm-b=$PORT 2>"$TMP/err.log" && rc=0 || rc=$?
check "install-state primary and extra node are both torn down before the rig touches them (rc)" "0" "$rc"
check "teardown ran once per install-state VM, with its own --vm" \
  "2" "$(grep -c "install-teardown.sh --vm vm-[ab] --workdir $TMP/wd" "$TMP/calls.log")"
check "teardown is announced loudly so an operator sees why their VM was wiped" \
  "2" "$(grep -c '^\[run-all\] vm-[ab] is in install state; running install-teardown.sh' "$TMP/err.log")"

reset_fixture
echo vm-b > "$TMP/install-state"
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT vm-b=$PORT 2>/dev/null
check "a clean VM is never torn down (only the install-state one is)" \
  "1|vm-b" "$(teardowns)|$(grep -o -e '--vm vm-.' "$TMP/calls.log" | sed 's/--vm //')"

reset_fixture
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT vm-b=$PORT 2>/dev/null
check "no VM in install state means install-teardown.sh is not invoked at all" "0" "$(teardowns)"

# The probe keys on the marker alone for worker-mode and early-failed installs (no
# u7s-apiserver.service exists there). That install.sh writes the marker before its first
# mutation in every mode is carried by the install.sh grep checks below, not by this stub.
reset_fixture
echo vm-a > "$TMP/install-state"
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT 2>/dev/null
check "a marker-only VM (no apiserver unit) is torn down instead of fighting the rig" "1" "$(teardowns)"

# Installs from before the marker existed have only the apiserver unit.
reset_fixture
echo vm-a > "$TMP/legacy-state"
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT 2>/dev/null
check "a pre-marker install (apiserver unit only, no marker) is torn down, not mistaken for a clean VM" "1" "$(teardowns)"
INSTALL_SH="$DIR/../install.sh"
write_line="$(grep -n "^: > $INSTALL_STATE_MARKER\$" "$INSTALL_SH" | head -1 | cut -d: -f1)"
check "install.sh writes the exact marker the probe looks for (a mismatch makes every install look clean)" \
  "1" "$([ -n "$write_line" ] && echo 1 || echo 0)"
check "install.sh writes the marker before its first mutation (systemd preflight precedes it, install -d / systemctl follow)" \
  "0" "$(awk -v n="${write_line:-0}" 'NR < n && /^(install -d|mkdir|systemctl|cat >)/ {c++} END {print c + 0}' "$INSTALL_SH")"
check "install-teardown.sh removes the marker, so a torn-down VM is not torn down again" \
  "1" "$(grep -c "rm -f '\"\$INSTALL_STATE_MARKER\"'" "$DIR/install-teardown.sh")"

check "install-teardown.sh removes the legacy rig kube-proxy unit (else a torn-down VM probes as rig state and is unrigged once)" \
  "1" "$(grep -c "rm -f '\"\$RIG_STATE_LEGACY_UNIT\"'" "$DIR/install-teardown.sh")"

reset_fixture
echo vm-a > "$TMP/install-state"
echo vm-a > "$TMP/teardown-fails"
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT 2>"$TMP/err.log" && rc=0 || rc=$?
check "a failed teardown returns non-zero (a half-torn-down VM must not proceed to bring-up)" "1" "$rc"

# Probe failures: an ssh error must not read as "clean VM", or run-all proceeds on top of install state.
reset_fixture
echo vm-a > "$TMP/install-state"
: > "$TMP/probe-fails"
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT 2>"$TMP/err.log" && rc=0 || rc=$?
check "a probe ssh failure is an error, not 'clean VM' (rc)" "1" "$rc"
check "a probe ssh failure never reaches install-teardown.sh" "0" "$(teardowns)"
check "a probe ssh failure says so on stderr" "1" "$(grep -c 'cannot determine whether vm-a is in install state' "$TMP/err.log")"

reset_fixture
: > "$TMP/probe-garbage"
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT 2>"$TMP/err.log" && rc=0 || rc=$?
check "unexpected probe output (e.g. a shell error) is an error, not 'clean VM' (rc)" "1" "$rc"

# Stopped VM: a bare `limactl start` skips lima-start.sh's port check and pin-stamp check.
reset_fixture
echo vm-a > "$TMP/install-state"
echo Stopped > "$TMP/status-vm-a"
vm_install_state_probe vm-a && rc=0 || rc=$?
check "probing a stopped VM reports 'stopped' (rc 3) instead of guessing" "3" "$rc"
check "the probe itself never starts a stopped VM" "0" "$(grep -c '^limactl start' "$TMP/calls.log" || true)"

reset_fixture
echo vm-a > "$TMP/install-state"
echo Stopped > "$TMP/status-vm-a"
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT 2>/dev/null && rc=0 || rc=$?
check "a stopped install-state VM is started, then torn down (rc)" "0" "$rc"
check "a stopped VM's pin stamp is checked before it is started (a stale VM must not boot)" \
  "template|start" "$(grep -o -e '^limactl template' -e '^limactl start' "$TMP/calls.log" | awk '{print $2}' | uniq | paste -sd'|' -)"
check "teardown runs after the stopped VM is up" "1" "$(teardowns)"

reset_fixture
echo Stopped > "$TMP/status-vm-a"
teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT 2>/dev/null && rc=0 || rc=$?
check "a stopped clean VM is started for the probe but never torn down" "0|0" "$rc|$(teardowns)"

# End to end through run-all.sh: teardown precedes the store reset and a failure aborts the run.
reset_fixture
echo vm-a > "$TMP/install-state"
echo vm-b >> "$TMP/install-state"
"$REAL_BASH" "$DIR/run-all.sh" --vm vm-a --port 6444 --extra-node vm-b --extra-kubelet-port 10002 \
  --stack-only --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 || true
first="$(grep -n -e install-teardown.sh -e 'reset.sh' "$TMP/calls.log" | head -1)"
check "run-all.sh tears down before reset.sh touches the VM" \
  "install-teardown.sh" "$(grep -o -e install-teardown.sh -e reset.sh <<<"$first")"
check "run-all.sh tears down the primary and the extra node" "2" "$(teardowns)"

reset_fixture
echo vm-a > "$TMP/install-state"
echo vm-a > "$TMP/teardown-fails"
"$REAL_BASH" "$DIR/run-all.sh" --vm vm-a --port 6444 --stack-only --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 && rc=0 || rc=$?
check "run-all.sh exits non-zero when teardown fails (rc)" "1" "$rc"
check "run-all.sh does not reach reset.sh/build after a failed teardown" \
  "0" "$(grep -c -e 'reset.sh' -e '01-build.sh' "$TMP/calls.log" || true)"

reset_fixture
echo vm-a > "$TMP/install-state"
: > "$TMP/probe-fails"
"$REAL_BASH" "$DIR/run-all.sh" --vm vm-a --port 6444 --stack-only --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 && rc=0 || rc=$?
check "run-all.sh exits non-zero when the install-state probe fails (rc)" "1" "$rc"
check "run-all.sh does not reach reset.sh/build after a failed probe" \
  "0" "$(grep -c -e 'reset.sh' -e '01-build.sh' "$TMP/calls.log" || true)"

reset_fixture
echo vm-a > "$TMP/install-state"
"$REAL_BASH" "$DIR/run-all.sh" --install --reset --stack-only --vm vm-a --port 6444 --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 || true
check "--install --reset never tears down (it is the install path itself)" "0" "$(teardowns)"

reset_fixture
echo vm-a > "$TMP/install-state"
"$REAL_BASH" "$DIR/run-all.sh" --install --stack-only --vm vm-a --port 6444 --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 || true
check "--install without --reset never tears down (re-running an install must keep its VM's install state)" "0" "$(teardowns)"
check "--install without --reset still hands off to install-run.sh" "1" "$(grep -c 'install-run.sh' "$TMP/calls.log" || true)"

unrigs() { grep -c 'lima-unrig.sh --vm [^ ]*$' "$TMP/calls.log" || true; }

# Converse direction: run-all.sh --install on a VM left in host-rig state.
reset_fixture
echo vm-a > "$TMP/rig-state"
echo vm-b >> "$TMP/rig-state"
clear_rig_state_if_present "$DIR" vm-a=$PORT vm-b=$PORT 2>"$TMP/err.log" && rc=0 || rc=$?
check "rig-state primary and extra node are both cleared before install.sh runs (rc)" "0" "$rc"
check "unrig ran once per rig-state VM, each followed by its --check (a surviving drop-in would override install.sh's kubelet)" \
  "2|2" "$(unrigs)|$(grep -c 'lima-unrig.sh --vm vm-[ab] --check' "$TMP/calls.log")"
check "clearing is announced loudly so an operator sees why their rig VM was unrigged" \
  "2" "$(grep -c '^\[run-all\] vm-[ab] carries host-rig state; running lima-unrig.sh' "$TMP/err.log")"

reset_fixture
echo vm-b > "$TMP/rig-state"
clear_rig_state_if_present "$DIR" vm-a=$PORT vm-b=$PORT 2>/dev/null
check "a VM without rig state is left untouched (only the rig-state one is unrigged)" \
  "1|vm-b" "$(unrigs)|$(grep -o -e 'lima-unrig.sh --vm vm-.' "$TMP/calls.log" | sed -n 's/.*--vm //;1p')"

reset_fixture
clear_rig_state_if_present "$DIR" vm-a=$PORT 2>/dev/null
check "clean VM: unrig is not invoked" "0" "$(unrigs)"

reset_fixture
echo vm-a > "$TMP/install-state"
clear_rig_state_if_present "$DIR" vm-a=$PORT 2>/dev/null
check "an install-state VM is not mistaken for rig state (re-running an install must keep its install)" "0" "$(unrigs)"

reset_fixture
echo vm-a > "$TMP/rig-legacy-state"
clear_rig_state_if_present "$DIR" vm-a=$PORT 2>/dev/null
check "a pre-drop-in rig (kube-proxy unit only) is unrigged, not mistaken for a clean VM" "1" "$(unrigs)"

reset_fixture
echo vm-a > "$TMP/rig-state"
echo vm-a > "$TMP/unrig-fails"
clear_rig_state_if_present "$DIR" vm-a=$PORT 2>"$TMP/err.log" && rc=0 || rc=$?
check "a failed unrig returns non-zero (install.sh must not run on half-cleared rig state)" "1" "$rc"

reset_fixture
echo vm-a > "$TMP/rig-state"
: > "$TMP/probe-fails"
clear_rig_state_if_present "$DIR" vm-a=$PORT 2>"$TMP/err.log" && rc=0 || rc=$?
check "a rig-state probe ssh failure is an error, not 'clean VM' (rc)" "1" "$rc"
check "a rig-state probe ssh failure never reaches lima-unrig.sh" "0" "$(unrigs)"

reset_fixture
echo vm-a > "$TMP/rig-state"
echo Stopped > "$TMP/status-vm-a"
clear_rig_state_if_present "$DIR" vm-a=$PORT 2>/dev/null && rc=0 || rc=$?
check "a stopped rig-state VM is stamp-checked, started, then unrigged" \
  "0|template|start|1" "$rc|$(grep -o -e '^limactl template' -e '^limactl start' "$TMP/calls.log" | awk '{print $2}' | uniq | paste -sd'|' -)|$(unrigs)"

# End to end through run-all.sh --install.
reset_fixture
echo vm-a > "$TMP/rig-state"
echo vm-b >> "$TMP/rig-state"
"$REAL_BASH" "$DIR/run-all.sh" --install --stack-only --vm vm-a --port 6444 --extra-node vm-b --extra-kubelet-port 10002 \
  --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 || true
check "run-all.sh --install unrigs the primary and the extra node" "2" "$(unrigs)"
check "run-all.sh --install reaps the host rig's processes after unrigging" \
  "1" "$(grep -c "reset.sh --host-only --workdir $TMP/wd --port 6444" "$TMP/calls.log" || true)"
first="$(grep -n -e lima-unrig.sh -e install-run.sh "$TMP/calls.log" | head -1)"
check "run-all.sh --install unrigs before handing off to install-run.sh" \
  "lima-unrig.sh" "$(grep -o -e lima-unrig.sh -e install-run.sh <<<"$first")"
check "run-all.sh --install still hands off to install-run.sh after clearing" "1" "$(grep -c 'install-run.sh' "$TMP/calls.log" || true)"

reset_fixture
"$REAL_BASH" "$DIR/run-all.sh" --install --stack-only --vm vm-a --port 6444 --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 || true
check "run-all.sh --install on a clean VM does not unrig but still reaps host processes (a retry after an aborted unrig leaves the rig apiserver on the port)" \
  "0|1" "$(unrigs)|$(grep -c "reset.sh --host-only --workdir $TMP/wd --port 6444" "$TMP/calls.log" || true)"

reset_fixture
"$REAL_BASH" "$DIR/run-all.sh" --install --reset --stack-only --vm vm-a --port 6444 --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 || true
check "--install --reset does not take the host-only reap (the reset deletes the VM and wipes the workdir itself)" \
  "0" "$(grep -c 'reset.sh --host-only' "$TMP/calls.log" || true)"

reset_fixture
echo vm-a > "$TMP/rig-state"
echo vm-a > "$TMP/unrig-fails"
"$REAL_BASH" "$DIR/run-all.sh" --install --stack-only --vm vm-a --port 6444 --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 && rc=0 || rc=$?
check "run-all.sh --install exits non-zero when the unrig fails (rc)" "1" "$rc"
check "run-all.sh --install does not reach install-run.sh after a failed unrig" "0" "$(grep -c 'install-run.sh' "$TMP/calls.log" || true)"

reset_fixture
echo vm-a > "$TMP/rig-state"
: > "$TMP/probe-fails"
"$REAL_BASH" "$DIR/run-all.sh" --install --stack-only --vm vm-a --port 6444 --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 && rc=0 || rc=$?
check "run-all.sh --install exits non-zero when the rig-state probe fails (rc)" "1" "$rc"
check "run-all.sh --install does not reach install-run.sh after a failed probe" "0" "$(grep -c 'install-run.sh' "$TMP/calls.log" || true)"

reset_fixture
echo vm-a > "$TMP/rig-state"
"$REAL_BASH" "$DIR/run-all.sh" --install --reset --stack-only --vm vm-a --port 6444 --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 || true
check "--install --reset skips the rig probe (the VM is deleted anyway)" "0" "$(unrigs)"

# Both markers: either clear would crictl rmp -fa the other state's pods, so neither is chosen.
for variant in marker legacy; do
  reset_fixture
  echo vm-a > "$TMP/install-state"
  if [ "$variant" = marker ]; then echo vm-a > "$TMP/rig-state"; else echo vm-a > "$TMP/rig-legacy-state"; fi
  clear_rig_state_if_present "$DIR" vm-a=$PORT 2>"$TMP/err.log" && rc=0 || rc=$?
  check "[$variant] --install direction: a VM with both markers aborts (rc) instead of unrigging away the install's pods" "1" "$rc"
  check "[$variant] --install direction: lima-unrig.sh is never invoked" "0" "$(unrigs)"
  check "[$variant] --install direction: the message names both markers and the --reset resolution" \
    "1|1|1" "$(grep -c -e "$RIG_STATE_MARKER" -e "$RIG_STATE_LEGACY_UNIT" "$TMP/err.log" | sed 's/^[1-9].*/1/')|$(grep -c "$INSTALL_STATE_MARKER" "$TMP/err.log")|$(grep -c 'run-all.sh --reset --vm vm-a' "$TMP/err.log")"

  reset_fixture
  echo vm-a > "$TMP/install-state"
  if [ "$variant" = marker ]; then echo vm-a > "$TMP/rig-state"; else echo vm-a > "$TMP/rig-legacy-state"; fi
  teardown_if_install_state "$DIR" "$TMP/wd" vm-a=$PORT 2>"$TMP/err.log" && rc=0 || rc=$?
  check "[$variant] host-rig direction: a VM with both markers aborts (rc) instead of tearing down the rig's pods" "1" "$rc"
  check "[$variant] host-rig direction: install-teardown.sh is never invoked" "0" "$(teardowns)"
done

reset_fixture
echo vm-a > "$TMP/install-state"
echo vm-a > "$TMP/rig-state"
"$REAL_BASH" "$DIR/run-all.sh" --install --stack-only --vm vm-a --port 6444 --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 && rc=0 || rc=$?
check "run-all.sh --install aborts on a both-markers VM before reaping or handing off" \
  "1|0|0" "$rc|$(grep -c -e 'install-run.sh' -e 'reset.sh' "$TMP/calls.log" || true)|$(unrigs)"
reset_fixture
echo vm-a > "$TMP/install-state"
echo vm-a > "$TMP/rig-state"
"$REAL_BASH" "$DIR/run-all.sh" --stack-only --vm vm-a --port 6444 --workdir "$TMP/wd" >"$TMP/out.log" 2>&1 && rc=0 || rc=$?
check "run-all.sh (host rig) aborts on a both-markers VM before reset.sh or build" \
  "1|0" "$rc|$(grep -c -e 'reset.sh' -e '01-build.sh' -e 'install-teardown.sh' "$TMP/calls.log" || true)"

# Extra node left with join state from a previous primary: install.sh would take the
# upgrade-in-place path and abort ("Existing worker node detected") against the new CA.
reset_fixture
echo cafe > "$TMP/ca-vm-a"; echo beef > "$TMP/ca-vm-b"; : > "$TMP/joined-vm-b"
clear_stale_extra_node_state "$DIR" vm-a vm-b 2>"$TMP/err.log" && rc=0 || rc=$?
check "an extra node whose CA the new primary did not issue is torn down before joining (rc, teardown of that VM only)" \
  "0|1|vm-b" "$rc|$(teardowns)|$(grep -o -e '--vm vm-.' "$TMP/calls.log" | sed 's/--vm //')"
check "the teardown does not use a caller workdir (it would delete the primary's kubeconfig and tunnel)" \
  "0" "$(grep -c -e "--workdir $TMP/wd" "$TMP/calls.log" || true)"

reset_fixture
echo cafe > "$TMP/ca-vm-a"; echo cafe > "$TMP/ca-vm-b"; : > "$TMP/joined-vm-b"
clear_stale_extra_node_state "$DIR" vm-a vm-b 2>/dev/null
check "an extra node joined to this very primary is left alone (that is the upgrade-in-place path under test)" "0" "$(teardowns)"

reset_fixture
echo cafe > "$TMP/ca-vm-a"
clear_stale_extra_node_state "$DIR" vm-a vm-b 2>/dev/null
check "an extra node with no join state is not torn down (nothing stale)" "0" "$(teardowns)"

reset_fixture
echo cafe > "$TMP/ca-vm-a"; : > "$TMP/joined-vm-b"
clear_stale_extra_node_state "$DIR" vm-a vm-b 2>/dev/null
check "an extra node with a kubeconfig but no ca.pem is stale and torn down" "1" "$(teardowns)"

reset_fixture
echo cafe > "$TMP/ca-vm-a"; echo beef > "$TMP/ca-vm-b"; : > "$TMP/joined-vm-b"; : > "$TMP/ssh-fails-ca-vm-b"
clear_stale_extra_node_state "$DIR" vm-a vm-b 2>/dev/null && rc=0 || rc=$?
check "an ssh error reading the extra node's ca.pem is an error, never a CA mismatch (rc, no teardown)" "1|0" "$rc|$(teardowns)"

reset_fixture
echo cafe > "$TMP/ca-vm-a"; : > "$TMP/joined-vm-b"; : > "$TMP/ssh-fails-kubeconfig-vm-b"
clear_stale_extra_node_state "$DIR" vm-a vm-b 2>/dev/null && rc=0 || rc=$?
check "an ssh error on the kubeconfig check fails loud instead of silently skipping the stale check (rc, no teardown)" "1|0" "$rc|$(teardowns)"

reset_fixture
: > "$TMP/joined-vm-b"
clear_stale_extra_node_state "$DIR" vm-a vm-b 2>/dev/null && rc=0 || rc=$?
check "an unreadable primary CA is an error, not 'matches' (rc, no teardown)" "1|0" "$rc|$(teardowns)"

reset_fixture
echo cafe > "$TMP/ca-vm-a"; echo beef > "$TMP/ca-vm-b"; : > "$TMP/joined-vm-b"; echo vm-b > "$TMP/teardown-fails"
clear_stale_extra_node_state "$DIR" vm-a vm-b 2>/dev/null && rc=0 || rc=$?
check "a failed teardown of the stale extra node is fatal (joining on top of it would abort mid-install)" "1" "$rc"

check "install-bringup.sh clears stale extra-node state before choosing upgrade-in-place vs join" \
  "1" "$(awk '/clear_stale_extra_node_state/ {c=NR} /sudo test -s "\$VM_STATE_DIR\/kubeconfig"/ {t=NR} END {print (c > 0 && c < t) ? 1 : 0}' "$DIR/install-bringup.sh")"

# reset.sh --store-only after install-teardown: /var/lib/kubelet is gone, and find on a missing
# directory aborts the guest script, failing the whole bring-up. The dev host has no such dir;
# refuse to run where it does, since the guest script names the real path.
reset_fixture
if [ -e /var/lib/kubelet ]; then
  check "host must not have /var/lib/kubelet for the reset.sh fixture" "absent" "present"
else
  : > "$TMP/find.log"
  ( source "$DIR/reset.sh"; wipe_guest_state vm-a ) >"$TMP/wipe.log" 2>&1 && rc=0 || rc=$?
  check "wipe_guest_state succeeds on a VM whose /var/lib/kubelet is gone (rc)" "0" "$rc"
  check "wipe_guest_state does not run find on the missing kubelet dir" "0" "$(grep -c . "$TMP/find.log" 2>/dev/null || true)"
fi

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
