//! `Args` on its own so both `lib.rs` (which needs it for `run`/`tls.rs`)
//! and the thin `main.rs` binary shell (which needs it to call
//! `Args::parse()`) can share the same definition via `lib.rs`'s
//! `pub use args::Args;` re-export.
use clap::Parser;

#[derive(Parser)]
#[command(version = u7s_version::version_string())]
pub struct Args {
    #[arg(long, default_value = "./state.db")]
    pub(crate) db: String,

    /// Socket address(es) to serve on, comma-separated (e.g. `10.0.0.5:6443,[fd00::5]:6443`).
    /// One listener per entry; the first is the primary and is what the advertised-address
    /// fallbacks derive from.
    #[arg(long, default_value = "0.0.0.0:6443", value_delimiter = ',')]
    pub(crate) listen: Vec<String>,

    /// Output path for the generated kubeconfig. Write-only on first run —
    /// not a read fixture. Generated fresh from TLS material each startup.
    #[arg(long, default_value = "./kubeconfig")]
    pub(crate) kubeconfig: String,

    /// Path to a bearer-token auth file (token,user,uid,group,...).
    /// Optional. When absent, only anonymous access is permitted unless
    /// RBAC grants it.
    #[arg(long)]
    pub(crate) token_auth_file: Option<String>,

    /// Path to the RSA private key used to sign service-account JWTs.
    /// Generated on first run; loaded on subsequent starts to keep tokens valid.
    #[arg(long, default_value = "./sa.key")]
    pub(crate) sa_key: String,

    /// Path to write the RSA public key (companion to --sa-key).
    #[arg(long, default_value = "./sa.pub")]
    pub(crate) sa_pub: String,

    /// Path to the CA private key (PEM). Generated on first run; loaded on
    /// subsequent starts so the CA stays stable across restarts.
    #[arg(long, default_value = "./ca.key")]
    pub(crate) ca_key: String,

    /// Path to the CA certificate (DER). Generated on first run; loaded on
    /// subsequent starts so kubelets trust the same CA after a restart.
    #[arg(long, default_value = "./ca.crt")]
    pub(crate) ca_cert: String,

    /// Path to the dedicated front-proxy CA private key (PEM). Generated on first run;
    /// loaded on subsequent starts so the CA stays stable across restarts. Distinct from
    /// `--ca-key`/`--ca-cert` (the main cluster CA): this CA signs only the proxy-client
    /// leaf cert u7s presents to AGGREGATED BACKENDS (see `TlsMaterial::proxy_client_cert_pem`'s
    /// doc), so a cert issued for any other purpose (e.g. a leaked admin kubeconfig) can
    /// never be replayed against an aggregated backend to spoof `X-Remote-User`/`-Group`.
    #[arg(long, default_value = "./proxy-client-ca.key")]
    pub(crate) proxy_client_ca_key: String,

    /// Path to the dedicated front-proxy CA certificate (DER). Generated on first run;
    /// loaded on subsequent starts. Published into the `kube-system/extension-apiserver-
    /// authentication` ConfigMap's `requestheader-client-ca-file` key so aggregated
    /// backends trust leaf certs signed by it (see `reconcile_extension_apiserver_authentication`).
    #[arg(long, default_value = "./proxy-client-ca.crt")]
    pub(crate) proxy_client_ca_cert: String,

    /// Address advertised to clients in /api discovery (e.g. "https://1.2.3.4:6443").
    /// Defaults to the listen address, substituting 0.0.0.0 with 127.0.0.1.
    #[arg(long)]
    pub(crate) advertise_address: Option<String>,

    /// Extra IPs or DNS names for the serving certificate's SANs, comma-separated (kubeadm's
    /// `--apiserver-cert-extra-sans`). Carries the node's non-primary addresses (e.g. its
    /// IPv6 address on a dual-stack node) so clients can verify the cert on any of them.
    #[arg(long, value_delimiter = ',')]
    pub(crate) apiserver_cert_extra_sans: Vec<String>,

    /// CIDR range(s) from which clusterIPs are auto-allocated for Services: one CIDR, or two
    /// comma-separated CIDRs of different IP families (e.g. "10.96.0.0/12,fd00:96::/108");
    /// the first is the primary family. No range-size bound is enforced. Matches kubeadm's
    /// default. Set to empty string to disable auto-allocation.
    #[arg(long, default_value = "10.96.0.0/12")]
    pub(crate) service_cluster_ip_range: String,

    /// ClusterIP reserved for the kube-system/kube-dns Service. Must lie inside
    /// `--service-cluster-ip-range` and must not be the network address, the broadcast
    /// address or the `kubernetes` Service's first host. Defaults to the tenth host of the range
    /// (kubeadm's `.10`). It must match the clusterIP in the applied CoreDNS manifest and
    /// the kubelet's `clusterDNS`.
    #[arg(long)]
    pub(crate) kube_dns_cluster_ip: Option<String>,

    /// Pod CIDR(s) of the cluster (kube-controller-manager's `--cluster-cidr`), comma-separated.
    /// Used only to publish `kube-system/u7s-cluster-config` for joining nodes; the apiserver
    /// does not allocate from it.
    #[arg(long, default_value = "")]
    pub(crate) cluster_cidr: String,

    /// Hostname or IP to use for all kubelet proxy requests (log, exec, attach, port-forward).
    /// When set, overrides the node's InternalIP from status.addresses. Useful when the
    /// apiserver runs on a different host than the kubelet (e.g. Mac host + Lima VM) and
    /// the node's InternalIP is not directly reachable from the apiserver.
    #[arg(long)]
    pub(crate) kubelet_preferred_address: Option<String>,

    /// Host-side port the kubelet is reachable on for proxy requests (log, exec, attach,
    /// port-forward). The kubelet always serves on 10250 inside the VM; override this when
    /// the lima port-forward maps guest 10250 to a different host port for per-worktree
    /// isolation. Must match the hostPort in lima/kubelet.yaml portForwards. This is the
    /// PRIMARY node's port — every other node needs its own --node-kubelet-port entry.
    #[arg(long, default_value = "10250")]
    pub(crate) kubelet_port: u16,

    /// Per-node override of --kubelet-port, for every node but the primary. Format:
    /// <node-name>=<host-port>. Repeatable — pass one entry per additional node. VM
    /// InternalIPs are not host-routable, so each node's kubelet is reached through its
    /// own host port-forward to 127.0.0.1; without an entry here, proxy requests (log,
    /// exec, attach, port-forward) for a pod on that node would dial --kubelet-port —
    /// the PRIMARY's forward — instead of the node's own.
    #[arg(long)]
    pub(crate) node_kubelet_port: Vec<String>,

    /// Address of a konnectivity-server HTTP CONNECT proxy used to route admission webhook
    /// calls through the tunnel so that pod IPs inside the Lima VM are reachable from the
    /// Mac host. Format: "host:port" (e.g. "127.0.0.1:8135"). Omit to disable proxying.
    #[arg(long)]
    pub(crate) konnectivity_proxy_addr: Option<String>,

    /// Enable the DenyServiceExternalIPs admission plugin: reject any Service create or
    /// update that adds a `spec.externalIPs` entry (CIS 1.2.3, CVE-2020-8554). Off by
    /// default, matching upstream kube-apiserver. Removing or keeping existing entries stays allowed.
    #[arg(long, default_value_t = false)]
    pub(crate) deny_service_external_ips: bool,

    /// Name of the Node that runs on the same host as this apiserver. Only that Node's
    /// kubelet-serving CSR may carry the apiserver's own address as an IP SAN: its kubelet
    /// already shares the host (and the CA key) with the apiserver, so the cert grants it
    /// nothing. Any other Node asking for that address stays Pending.
    #[arg(long)]
    pub(crate) local_node_name: Option<String>,

    /// Max number of distinct SA-JWT signatures cached to skip the RSA verify (modular
    /// exponentiation) on repeat presentation of the same token. Falls back to the
    /// U7S_SA_SIG_CACHE_SIZE env var, then 512, when unset — see `sa_sig_cache` module doc.
    #[arg(long)]
    pub(crate) sa_sig_cache_size: Option<usize>,

    /// Directory scanned at boot for operator-supplied vendored manifest files, each
    /// server-side-applied via `bootstrap_apply::apply_well_known_manifest_dir` — see
    /// `docs/decisions/well-known-manifest-folder.md`. Defaults to `/etc/u7s/manifests`,
    /// matching kubelet's own `/etc/kubernetes/manifests/` static-pod convention; the
    /// production install.sh systemd unit relies on this default and never passes the flag.
    /// Override for local dev-loop use, where the apiserver runs natively on the host Mac
    /// (not inside the target VM, see `scripts/u7s-start.sh`) and the default path is a
    /// root-owned folder shared across every worktree.
    #[arg(long, default_value = "/etc/u7s/manifests")]
    pub(crate) manifest_dir: String,

    /// Run u7s-scheduler's watch/schedule loop as a supervised background task inside
    /// this process instead of relying on a separately launched `u7s-scheduler` binary --
    /// eliminates a second OS process paying its own tokio-runtime/TLS-stack baseline for
    /// a dependency graph already a strict subset of this one.
    /// Default false here (the flag's own default), so an ad-hoc/dev/conformance
    /// invocation that omits this flag never silently starts scheduling twice against
    /// whatever standalone `u7s-scheduler` it may already have running. Production's
    /// scripts/install.sh passes `--embedded-scheduler true` explicitly and stopped
    /// provisioning u7s-scheduler.service entirely, so the flag's default is not what
    /// production actually runs with. Never run the embedded scheduler and a standalone
    /// `u7s-scheduler` against the same cluster at the same time: each keeps its own
    /// independent per-process preemption dedup state (NodeTally/in_flight in
    /// crates/scheduler/src/lib.rs) with no shared coordination, so both can decide to
    /// preempt the same node's pods -- actual double-preemption, not just wasted work.
    /// Trade-off of bundling: an apiserver restart also interrupts
    /// scheduling (today they restart independently) -- the scheduler's own resync/retry
    /// design re-drives in-flight decisions safely from scratch on reconnect, so the
    /// blast radius is small, but this is a real behavior change, not a free lunch.
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
    pub(crate) embedded_scheduler: bool,

    /// Upstream-format `AdmissionConfiguration` YAML configuring the `PodSecurity` plugin
    /// (cluster-wide default level/version per mode and exemptions for usernames,
    /// runtimeClasses and namespaces). Omitted: every mode defaults to privileged/latest
    /// and nothing is exempt, exactly like an upstream cluster with no config file. Any other
    /// plugin entry is rejected at startup — none of u7s's other admission is configurable.
    #[arg(long)]
    pub(crate) admission_control_config_file: Option<String>,

    /// Key algorithm for every certificate u7s issues (CAs and leaves): `ecdsa-p256` (default)
    /// or `ml-dsa-65` (post-quantum). Applies to keys generated from now on; an existing
    /// persisted CA or leaf keeps its own algorithm until it is deleted or reissued.
    #[arg(long, value_enum, default_value_t)]
    pub(crate) pki_key_algorithm: crate::pki::KeyAlgorithm,
}

impl Args {
    pub(crate) fn primary_listen(&self) -> &str {
        self.listen.first().map_or("0.0.0.0:6443", String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::Args;
    use clap::Parser;

    /// A dual-stack node advertises both families in its cert and kubelet `--node-ip`; if
    /// `--listen` kept only one address the other family would be dialable by nobody.
    #[test]
    fn listen_takes_every_node_address_as_one_comma_separated_flag() {
        let args =
            Args::try_parse_from(["u7s-apiserver", "--listen", "10.0.0.5:6443,[fd00::5]:6443"])
                .expect("--listen must accept a comma-separated list");
        assert_eq!(args.listen, ["10.0.0.5:6443", "[fd00::5]:6443"]);
        assert_eq!(
            args.primary_listen(),
            "10.0.0.5:6443",
            "the first entry is the primary the advertised-address fallbacks derive from"
        );
    }

    #[test]
    fn pki_key_algorithm_flag_selects_ml_dsa_and_defaults_to_ecdsa() {
        use crate::pki::KeyAlgorithm;
        let default = Args::try_parse_from(["u7s-apiserver"]).unwrap();
        assert_eq!(default.pki_key_algorithm, KeyAlgorithm::EcdsaP256);
        let pq =
            Args::try_parse_from(["u7s-apiserver", "--pki-key-algorithm", "ml-dsa-65"]).unwrap();
        assert_eq!(pq.pki_key_algorithm, KeyAlgorithm::MlDsa65);
        assert!(
            Args::try_parse_from(["u7s-apiserver", "--pki-key-algorithm", "rsa"]).is_err(),
            "an unknown algorithm must fail at startup, not fall back silently"
        );
    }

    #[test]
    fn listen_defaults_to_the_single_wildcard_address() {
        let args = Args::try_parse_from(["u7s-apiserver"]).unwrap();
        assert_eq!(args.listen, ["0.0.0.0:6443"]);
    }

    /// `run()` passes `args.manifest_dir` straight through to
    /// `bootstrap_apply::apply_well_known_manifest_dir` as the directory it scans — if the
    /// flag failed to parse into this field, an operator's `--manifest-dir` override would be
    /// silently ignored and the apiserver would keep scanning the hardcoded production path.
    #[test]
    fn manifest_dir_flag_sets_the_scanner_path() {
        let args = Args::try_parse_from([
            "u7s-apiserver",
            "--manifest-dir",
            "/tmp/some-worktree/manifests",
        ])
        .expect("--manifest-dir must be a recognized flag");
        assert_eq!(
            args.manifest_dir, "/tmp/some-worktree/manifests",
            "the parsed flag value must reach args.manifest_dir unchanged — this is the exact \
             path lib.rs::run() hands to the well-known-manifest-folder scanner"
        );
    }

    /// The production `install.sh` systemd unit never passes `--manifest-dir`, so the default
    /// must stay `/etc/u7s/manifests` — changing it here would silently stop every production
    /// install from applying its vendored manifests without any install.sh change to notice.
    #[test]
    fn manifest_dir_defaults_to_the_production_well_known_path_when_flag_is_omitted() {
        let args =
            Args::try_parse_from(["u7s-apiserver"]).expect("Args must parse with no flags set");
        assert_eq!(
            args.manifest_dir, "/etc/u7s/manifests",
            "omitting --manifest-dir must preserve the production default install.sh relies on"
        );
    }

    /// Existing deployments (production `install.sh`'s own `u7s-scheduler.service`,
    /// `scripts/conformance/05-start-scheduler.sh`) already start the standalone
    /// `u7s-scheduler` binary against this apiserver's kubeconfig — if this default ever
    /// flipped to `true` silently, every one of them would double-schedule every pod without
    /// any change on their end to notice.
    #[test]
    fn embedded_scheduler_defaults_to_false() {
        let args =
            Args::try_parse_from(["u7s-apiserver"]).expect("Args must parse with no flags set");
        assert!(
            !args.embedded_scheduler,
            "omitting --embedded-scheduler must leave scheduling to whatever already starts \
             the standalone binary, not silently start a second, redundant scheduler loop \
             inside this apiserver too"
        );
    }

    /// `run()` gates its `tokio::spawn` of the embedded scheduler task directly on
    /// `args.embedded_scheduler` — if `--embedded-scheduler true` failed to parse into this
    /// field, an operator relying on it to consolidate the two processes would silently get
    /// no scheduler at all.
    #[test]
    fn embedded_scheduler_flag_can_be_explicitly_enabled() {
        let args = Args::try_parse_from(["u7s-apiserver", "--embedded-scheduler", "true"])
            .expect("--embedded-scheduler true must be a recognized flag value");
        assert!(
            args.embedded_scheduler,
            "the parsed flag value must reach args.embedded_scheduler unchanged — this is the \
             exact field lib.rs::run() checks before spawning the embedded scheduler task"
        );
    }
}
