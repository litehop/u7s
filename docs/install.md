# Installing u7s

Detailed install, join, reinstall and upgrade instructions. For the short
path, see Quick start in the [README](../README.md); its `install.sh`
download is assumed throughout. Pinning a release is covered in
[Pinning a release tag](#pinning-a-release-tag).

## Verifying the release

`install.sh` verifies the release tarball and its `.sha256` against Ed25519
signatures (`.sig` assets) using the public key below, which is also
embedded in the script; it refuses to install if verification fails or
OpenSSL >= 3.0 is missing. To verify an artifact by hand:
`openssl pkeyutl -verify -pubin -inkey release.pub -rawin -in <file> -sigfile <file>.sig`.

Release signing public key (releases are signed with the matching private
key):

```
-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEAQyJWAOZX5w4sMHM+w/dKPlR3rIHYzOPalQ2UXVJIK+8=
-----END PUBLIC KEY-----
```

**Downloading `install.sh` trusts the download channel.** The key embedded in
`install.sh` arrives with the script, so it only protects against a
compromised release publisher, not against whoever controls the proxy or
your network path to it.

**Verify before running.** `install.sh` is itself signed with the same
key. Save the public key above (copied from GitHub, a different channel
from the proxy) as `release.pub`, then:

```bash
curl --proto '=https' --tlsv1.2 -fsSLO "https://u7s.dekiru.tech/install.sh"
curl --proto '=https' --tlsv1.2 -fsSLO "https://u7s.dekiru.tech/install.sh.sig"
openssl pkeyutl -verify -pubin -inkey release.pub -rawin -in install.sh -sigfile install.sh.sig
sudo bash install.sh
```

Run it only if openssl prints `Signature Verified Successfully`
(OpenSSL >= 3.0; macOS's LibreSSL cannot verify Ed25519).

## Pinning a release tag

The unpinned `https://u7s.dekiru.tech/install.sh` is the default and serves
the newest non-prerelease. To install a specific release, put its tag in
the URL: `https://u7s.dekiru.tech/${TAG}/install.sh`. Read the tag of an
installed control plane with
`/opt/u7s/bin/u7s-apiserver --version | grep -oE '\+u7s-[^ ]+' | sed 's/^+u7s-/v/'`.
To look up the latest tag instead (this uses `api.github.com`, which has no
IPv6 address, and unauthenticated calls are rate-limited; if it fails, set
`TAG` by hand from <https://github.com/litehop/u7s/releases>):

```bash
TAG=$(curl --proto '=https' --tlsv1.2 -sf "https://api.github.com/repos/litehop/u7s/releases?per_page=1" | grep -m1 '"tag_name"' | cut -d'"' -f4)
```

## Flags and defaults

With no flags, the node name defaults to the host's hostname and the
cluster network binds to the first physical interface (name starting
with `en`, `wl`, `ww` or `eth`). Override either with `--node-name` or
`--iface` (see `bash install.sh --help` on the downloaded script
for the full flag list, including `--manifest-output-dir` for GitOps
setups).

To run cluster traffic over a WireGuard (VPN) mesh, pass the tunnel
interface with `--iface`, e.g. `--iface wg0`. See
[networking-vpn.md](networking-vpn.md).

The kubeconfig is written to `/var/lib/u7s/kubeconfig` by default. It refers
to `ca-bundle.pem` and `admin.pem` beside it by path, so a rotated
certificate is picked up without rewriting it. To use it on another machine,
embed them first:

```bash
sudo kubectl --kubeconfig=/var/lib/u7s/kubeconfig config view --raw --flatten
```

## Controllers that are off by default

`install.sh` starts kube-controller-manager with these 12 controllers off. A
two-node Conformance run passes without them, and each saves memory on a small
host. The apiserver still serves the APIs they belong to; only the
reconciliation loop is missing.

| Controller (`--enable-controller` name) | What stops working while it is off |
| --- | --- |
| `validatingadmissionpolicy-status` | `ValidatingAdmissionPolicy` `status.observedGeneration` and `status.typeChecking` are never set: the apiserver does not write them, only this controller does (the Rust KCM derives `typeChecking` from string-pattern heuristics, the upstream KCM from cel-go) |
| `storage-version-migrator` | `StorageVersionMigration` objects are accepted but never migrate anything |
| `storageversion-garbage-collector` | stale `StorageVersion` objects are not garbage-collected |
| `kube-apiserver-serving-clustertrustbundle-publisher` | no `kubernetes.io/kube-apiserver-serving` `ClusterTrustBundle` is published |
| `podcertificaterequest-cleaner` | finished `PodCertificateRequest` objects are not deleted |
| `certificatesigningrequest-cleaner` | old CSRs are never deleted |
| `persistentvolume-expander` | in-tree PVC expansion; CSI expansion is done by the CSI resizer sidecar and is unaffected |
| `resourceclaim` | `ResourceClaim`s are not created from pod `resourceClaimTemplates` (dynamic resource allocation) |
| `device-taint-eviction` | `DeviceTaintRule`s do not evict pods |
| `ttl` | the `node.alpha.kubernetes.io/ttl` node annotation is not set |
| `legacy-serviceaccount-token-cleaner` | unused legacy ServiceAccount token Secrets are not removed (u7s creates none) |
| `podgroup-protection` | `PodGroup` objects get no deletion protection (needs the `GenericWorkload` gate) |

To run one, pass `--enable-controller <name>` (repeatable, or comma-separated)
or set `U7S_ENABLE_CONTROLLERS`:

```bash
sudo bash install.sh --tarball <path> --enable-controller storage-version-migrator,resourceclaim
```

The flag applies to the control plane only. The set is saved in
`/var/lib/u7s/config` (like `--pod-mtu`), so a bare re-run or upgrade keeps the
controllers you enabled. A flag or `U7S_ENABLE_CONTROLLERS` value on a re-run
replaces the saved set (it does not add to it), so list every controller you
want. To go back to the default of all 12 off, pass an empty value:
`--enable-controller ""` (or `U7S_ENABLE_CONTROLLERS=`). A name outside the
table fails the install with the list of valid names, before anything is
changed.

## Pod MTU

`install.sh` sets the pod MTU to the `--iface` MTU minus 74 bytes, or minus 94
on an IPv6 underlay or a dual-stack install: 1386 or 1366 on GCP (NIC 1460),
1426 or 1406 on a 1500 NIC. The bundled LoadBalancer provider (beep) delivers
traffic to pods in Geneve, which adds 14 (inner Ethernet) + 20 or 40 (outer
IP) + 8 (UDP) + 8 (Geneve) + 24 (pod-id option) bytes. beep sets no
don't-fragment bit and no "packet too big" reaches the pod, so a full-size pod
packet that does not fit is fragmented by the underlay, or stalls silently on
one that drops fragments. flannel's own default (NIC minus 50) is 24 bytes too
large.

Override the value with `--pod-mtu <mtu>` or `U7S_POD_MTU` (at least 1280, the
IPv6 minimum, and not above the interface's MTU). The MTU is written into the
cluster-wide flannel manifest from the control plane's interface, so every node
gets it. An explicit value is saved in the node's config and reused by a re-run
without the flag; a derived value is recomputed from the NIC each run. It
applies to pods created after the change. The cluster's pod MTU is not
readable from a worker, so `--join` cannot warn: a worker whose NIC MTU minus
the overhead is below the control plane's pod MTU needs the control plane's
`--pod-mtu` set low enough for it. `--join` refuses the flag.

## Dual-stack install

A dual-stack cluster gives Services and pods an IPv4 and an IPv6 address.
IPv6-only clusters and clusters with mixed single/dual ranges are not
supported.

Prerequisites:

- The node has a global-scope address of each family on the cluster
  interface, or you pass one of each with `--node-ip`. The install fails with
  an error naming the missing family otherwise.
- The Service range and the pod range each have two entries, one per
  family. The first entry is the primary family.

1. Download `install.sh` (the unpinned URL, or a pinned `${TAG}` as above):

   ```bash
   curl --proto '=https' --tlsv1.2 -fsSLO "https://u7s.dekiru.tech/install.sh"
   ```

2. Run it with a range of each family. Add `--node-ip <ipv4>,<ipv6>` if the
   interface does not carry both addresses or you want other ones:

   ```bash
   sudo bash install.sh \
     --service-cidr 10.96.0.0/12,fd00:96::/108 \
     --cluster-cidr 10.244.0.0/16,fd00:244::/56
   ```

3. Check the Service ranges:

   ```bash
   sudo kubectl --kubeconfig=/var/lib/u7s/kubeconfig get servicecidr kubernetes -o jsonpath='{.spec.cidrs}'
   ```

   The output lists both ranges.

The ranges are fixed at first install: `install.sh` refuses a re-run with a
different value. The only supported change is the
[single-stack to dual-stack upgrade](upgrading.md#upgrading-to-dual-stack).
A dual-stack install enables IPv6 forwarding in
`/etc/sysctl.d/u7s-ipv6-forwarding.conf`. A joining worker reads the ranges
from the cluster and needs only an address of each family.

## Add a worker

A worker runs only kubelet and joins an existing control plane with a
single-use token. Use the saved `install.sh`, not `curl | sudo bash`: the
script reads the token from stdin, which is the script itself in the one-liner.

1. On the control plane, mint a token with the `install.sh` you installed
   with:

   ```bash
   sudo bash install.sh --mint-join-token
   ```

   The output holds a token that expires after 24 hours and works once, the
   API server URL, and the CA certificate hash (`sha256:...`).

2. On the worker, install the control plane's release (the default), because a
   worker must never be newer than the control plane. An older worker is fine
   during a rolling upgrade, within upstream's kubelet skew policy (up to 3
   minor versions older); see [Upgrading](upgrading.md). Set `TAG` to the
   control plane's release tag (read it as in
   [Pinning a release tag](#pinning-a-release-tag)), then download `install.sh`:

   ```bash
   TAG=vX.Y.Z  # replace with the control plane's release tag
   [ "$TAG" != vX.Y.Z ] &&
   curl --proto '=https' --tlsv1.2 -fsSLO "https://u7s.dekiru.tech/${TAG}/install.sh"
   ```

3. On the worker, join. Choose a `--node-name` other than the control
   plane's, and pipe the token in with `--token -` (it lands in your shell
   history, but it expires and works once):

   ```bash
   echo '<token>' | sudo bash install.sh --join https://<control-plane-ip>:6443 \
     --ca-cert-hash sha256:<hash> --node-name <worker-name> --token -
   ```

4. On the control plane, check that the worker is Ready:

   ```bash
   sudo kubectl --kubeconfig=/var/lib/u7s/kubeconfig get nodes
   ```

The worker learns the Service and pod ranges from the cluster, so it takes no
CIDR flags. A token whose join failed after the certificate was issued is
consumed; mint a new one.

A join also installs `u7s-ca-refresh.timer`, which hourly runs
`/opt/u7s/bin/u7s-ca-refresh`. That script ships in the signed release tarball
beside the binaries, so it is versioned with them and works when `install.sh`
is piped. It fetches the cluster CA bundle from `kube-public/cluster-info`
anonymously over TLS verified against the worker's current `ca.pem`, and
replaces `ca.pem` and restarts kubelet only if the new bundle contains a
currently trusted certificate or a CA certificate signed by one (a leaf never
counts) and the apiserver's certificate verifies under it. This is weaker than
kubeadm discovery, which also checks the token JWS and a CA hash pin: the token
is gone and there is no pin, so trust rests on the current CA alone. Anything
else fails the unit (`systemctl --failed`, `journalctl -u u7s-ca-refresh`) and
changes nothing; a worker offline for a whole CA overlap must re-join with a
fresh token. A bundle that keeps the current CA is accepted whole, extra roots
included; only a cluster-admin can write `kube-public/cluster-info`, so that
role decides what workers trust. An existing worker gets the script and the timer by re-running
`install.sh` (the no-flag upgrade).

## Files, logs and reinstalling

| What | Where |
|---|---|
| State: CA, keys, state store, kubeconfig | `/var/lib/u7s/` |
| Install settings read by re-runs | `/var/lib/u7s/config` |
| Binaries | `/opt/u7s/bin/` |
| Vendored manifests applied at every apiserver boot | `/etc/u7s/manifests/` (`--manifest-output-dir`) |
| Static pods | `/etc/u7s/static-pods/` |
| CRI-O memory settings | `/etc/crio/crio.conf.d/10-memory.conf` |
| Kernel settings | `/etc/sysctl.d/u7s-*.conf`, `/etc/modules-load.d/u7s-br-netfilter.conf` |
| Systemd units | `u7s-apiserver`, `u7s-kcm`, `u7s-kcm-restart.path` and `.service`, `kubelet` (a worker has `kubelet` only) |

Read a service's log with `journalctl`:

```bash
sudo journalctl -u u7s-apiserver
sudo journalctl -u kubelet
```

There is no uninstaller. To start a node over, stop its services, delete the
state directory, and re-run `install.sh`:

1. Stop the services (on a worker, `kubelet` only):

   ```bash
   sudo systemctl stop kubelet u7s-kcm u7s-apiserver
   ```

2. Delete the state directory. This deletes the cluster's CA and state
   store on a control plane:

   ```bash
   sudo rm -rf /var/lib/u7s
   ```

3. Run `install.sh` again. A worker must be joined again with a new token;
   see "Add a worker". The worker may re-join under its old name; the Node
   object need not be deleted first. A control plane re-installed this way
   comes back with the default ranges unless you pass the dual-stack flags
   again.

This leaves CRI-O, its apt sources, the systemd unit files, the binaries in
`/opt/u7s/bin`, and the sysctl and module files in place. Remove them by hand
if you need a clean host.

## Upgrading

Upgrades are covered in [Upgrading](upgrading.md).

## Running on a 1 GiB host

On a 1 vCPU / 1 GiB Ubuntu host the stack boots to Ready in about a minute
and leaves roughly 450 MiB of `MemAvailable` idle, and about 320 MiB with a
small app (WordPress + MariaDB) running. Large pod bursts on top of that
push the host into page-cache thrash. u7s needs SSD-class storage:
HDD-class disks (observed on GCP pd-standard) can wedge a 1 GiB node under
pod bursts. `install.sh` deliberately does not touch the host OS, so these
node-level mitigations are yours to apply:

- Recommended for bursty or dense workloads: provide swap yourself (zram or
  a swapfile). u7s's installer never creates, enables or tunes swap, and leaves any
  existing swap as found. The release gate runs without it: the gated
  burst size is measured at release time (see `docs/dev-setup.md`).
  Indicative only (2026-10-16 A/B on a 1 GiB VM, before PRs #2115 and
  #2116): an 80-pod burst timed out without swap, even with systemd memory
  protection alone; with 512 MiB zram all 80 pods were Ready in 15-17 s.
  With `systemd-zram-generator` installed:

  ```bash
  printf '[zram0]\nzram-size = 512\ncompression-algorithm = zstd\n' |
    sudo tee /etc/systemd/zram-generator.conf
  sudo systemctl daemon-reload && sudo systemctl start /dev/zram0
  ```

  Kubelet runs with `failSwapOn: false` and its default `NoSwap` behaviour,
  so pods do not swap; system processes and the kernel do.

- Or add a swapfile instead:

  ```bash
  sudo fallocate -l 1G /swapfile && sudo chmod 600 /swapfile
  sudo mkswap /swapfile && sudo swapon /swapfile
  echo '/swapfile none swap sw 0 0' | sudo tee -a /etc/fstab
  ```

- Disable cloud-image services that u7s does not need. On Ubuntu cloud
  images, `udisksd`, `multipathd`, `ModemManager`, `unattended-upgrades`,
  `networkd-dispatcher`, `polkitd` and `rsyslog` together hold roughly
  100 MB:

  ```bash
  sudo systemctl disable --now udisks2 multipathd ModemManager \
    unattended-upgrades networkd-dispatcher polkit rsyslog
  ```

  Only disable what you do not rely on (for example, keep
  `unattended-upgrades` if you want automatic security updates).
