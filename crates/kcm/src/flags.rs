//! Flags of the node-facing controllers (node-ipam, node-lifecycle), with upstream's names and
//! defaults so the rig and `install.sh` pass the same arguments to Go and Rust.

use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeFlags {
    pub allocate_node_cidrs: bool,
    pub cluster_cidr: Vec<String>,
    pub service_cluster_ip_range: Vec<String>,
    /// `--node-cidr-mask-size`: single-stack only, applies to the one cluster CIDR's family.
    pub node_cidr_mask_size: Option<u8>,
    pub node_cidr_mask_size_ipv4: u8,
    pub node_cidr_mask_size_ipv6: u8,
    pub node_monitor_period: Duration,
    pub node_monitor_grace_period: Duration,
    pub node_startup_grace_period: Duration,
}

impl Default for NodeFlags {
    fn default() -> Self {
        NodeFlags {
            allocate_node_cidrs: false,
            cluster_cidr: Vec::new(),
            service_cluster_ip_range: Vec::new(),
            node_cidr_mask_size: None,
            node_cidr_mask_size_ipv4: 24,
            node_cidr_mask_size_ipv6: 64,
            node_monitor_period: Duration::from_secs(5),
            node_monitor_grace_period: Duration::from_secs(50),
            node_startup_grace_period: Duration::from_secs(60),
        }
    }
}

impl NodeFlags {
    /// Flags that Go accepts without a value (`--allocate-node-cidrs` alone means true).
    pub fn is_bool(key: &str) -> bool {
        key == "--allocate-node-cidrs"
    }

    /// Applies one flag. `Ok(false)` if `key` is not a node flag.
    pub fn set(&mut self, key: &str, v: &str) -> Result<bool, String> {
        let bad = |e: String| format!("{key}: {e}");
        let list = |v: &str| v.split(',').map(str::to_owned).collect::<Vec<_>>();
        match key {
            "--allocate-node-cidrs" => {
                self.allocate_node_cidrs = v.parse().map_err(|e| bad(format!("{e}")))?;
            }
            "--cluster-cidr" => self.cluster_cidr = list(v),
            "--service-cluster-ip-range" => self.service_cluster_ip_range = list(v),
            "--node-cidr-mask-size" => {
                self.node_cidr_mask_size = Some(v.parse().map_err(|e| bad(format!("{e}")))?);
            }
            "--node-cidr-mask-size-ipv4" => {
                self.node_cidr_mask_size_ipv4 = v.parse().map_err(|e| bad(format!("{e}")))?;
            }
            "--node-cidr-mask-size-ipv6" => {
                self.node_cidr_mask_size_ipv6 = v.parse().map_err(|e| bad(format!("{e}")))?;
            }
            "--node-monitor-period" => self.node_monitor_period = duration(v).map_err(bad)?,
            "--node-monitor-grace-period" => {
                self.node_monitor_grace_period = duration(v).map_err(bad)?;
            }
            "--node-startup-grace-period" => {
                self.node_startup_grace_period = duration(v).map_err(bad)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Cross-flag checks upstream makes at startup.
    pub fn validate(&self) -> Result<(), String> {
        if self.node_cidr_mask_size.is_some() && self.cluster_cidr.len() > 1 {
            return Err(
                "--node-cidr-mask-size is not allowed with two --cluster-cidr values; use \
                 --node-cidr-mask-size-ipv4 and --node-cidr-mask-size-ipv6"
                    .into(),
            );
        }
        if self.allocate_node_cidrs && self.cluster_cidr.is_empty() {
            return Err("--allocate-node-cidrs needs --cluster-cidr".into());
        }
        Ok(())
    }
}

/// Go `time.Duration` syntax: one or more `<integer><unit>` segments, units `ms`, `s`, `m`, `h`.
fn duration(s: &str) -> Result<Duration, String> {
    let mut rest = s;
    let mut total = Duration::ZERO;
    if rest.is_empty() {
        return Err("empty duration".into());
    }
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let n: u64 = rest[..digits]
            .parse()
            .map_err(|_| format!("invalid duration {s:?}"))?;
        rest = &rest[digits..];
        let (unit, len) = if rest.starts_with("ms") {
            (Duration::from_millis(n), 2)
        } else if rest.starts_with('s') {
            (Duration::from_secs(n), 1)
        } else if rest.starts_with('m') {
            (Duration::from_secs(n * 60), 1)
        } else if rest.starts_with('h') {
            (Duration::from_secs(n * 3600), 1)
        } else {
            return Err(format!("invalid duration {s:?}"));
        };
        total += unit;
        rest = &rest[len..];
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(args: &[(&str, &str)]) -> Result<NodeFlags, String> {
        let mut f = NodeFlags::default();
        for (k, v) in args {
            assert!(f.set(k, v)?, "{k} must be a node flag");
        }
        f.validate()?;
        Ok(f)
    }

    #[test]
    fn the_rig_dual_stack_arguments_parse_into_two_families() {
        let f = apply(&[
            ("--allocate-node-cidrs", "true"),
            ("--cluster-cidr", "10.244.0.0/16,fd00:244::/56"),
            ("--service-cluster-ip-range", "10.96.0.0/12,fd00:96::/108"),
            ("--node-cidr-mask-size-ipv4", "24"),
            ("--node-cidr-mask-size-ipv6", "64"),
        ])
        .unwrap();
        assert_eq!(f.cluster_cidr, ["10.244.0.0/16", "fd00:244::/56"]);
        assert_eq!(f.service_cluster_ip_range.len(), 2);
        assert!(f.allocate_node_cidrs);
    }

    #[test]
    fn a_single_node_mask_size_with_two_cluster_cidrs_is_rejected_like_upstream() {
        let e = apply(&[
            ("--cluster-cidr", "10.244.0.0/16,fd00:244::/56"),
            ("--node-cidr-mask-size", "24"),
        ])
        .unwrap_err();
        assert!(e.contains("--node-cidr-mask-size"), "{e}");
    }

    #[test]
    fn allocating_without_a_cluster_cidr_would_hand_out_nothing_so_it_is_rejected() {
        assert!(apply(&[("--allocate-node-cidrs", "true")]).is_err());
    }

    #[test]
    fn go_duration_syntax_is_what_the_install_passes() {
        assert_eq!(duration("50s").unwrap(), Duration::from_secs(50));
        assert_eq!(duration("1m30s").unwrap(), Duration::from_secs(90));
        assert_eq!(duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(duration("200ms").unwrap(), Duration::from_millis(200));
        assert!(duration("50").is_err(), "a bare number has no unit in Go");
        assert!(duration("").is_err());
    }

    #[test]
    fn defaults_match_upstream_so_an_unset_flag_behaves_like_go() {
        let f = NodeFlags::default();
        assert_eq!(f.node_monitor_grace_period, Duration::from_secs(50));
        assert_eq!(f.node_monitor_period, Duration::from_secs(5));
        assert_eq!(
            (f.node_cidr_mask_size_ipv4, f.node_cidr_mask_size_ipv6),
            (24, 64)
        );
    }

    #[test]
    fn unrelated_flags_are_left_for_the_caller() {
        assert_eq!(NodeFlags::default().set("--kubeconfig", "x"), Ok(false));
    }
}
