//! Bitmap of the node-sized blocks of one cluster CIDR, as upstream's `cidrset`.
//!
//! Addresses are plain integers (IPv4 in the low 32 bits) so block arithmetic is shifts, not
//! per-family byte juggling. The bitmap has one bit per node block: at most `1 << MAX_DIFF` bits
//! (8 KiB) for IPv6, but IPv4 is uncapped, e.g. a /8 cluster CIDR with /32 nodes is 2^24 bits
//! (2 MiB).

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

/// Largest allowed difference between node and cluster prefix lengths for an IPv6 cluster CIDR
/// (`clusterSubnetMaxDiff`, "due to the uncompressed bitmap"). Upstream's `NewCIDRSet` applies it
/// to IPv6 only, so IPv4 accepts any difference, e.g. a /8 cluster CIDR with /26 node blocks.
const MAX_DIFF: u8 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    net: u128,
    prefix: u8,
    v6: bool,
}

impl Cidr {
    /// The network the string names: host bits are cleared, as `net.ParseCIDR` does.
    pub fn parse(s: &str) -> Result<Cidr, String> {
        let (addr, prefix) = s.split_once('/').ok_or(format!("{s:?} is not a CIDR"))?;
        let ip: IpAddr = addr
            .parse()
            .map_err(|e| format!("{s:?}: invalid address: {e}"))?;
        let prefix: u8 = prefix
            .parse()
            .map_err(|e| format!("{s:?}: invalid prefix length: {e}"))?;
        let (net, v6) = match ip {
            IpAddr::V4(a) => (u128::from(u32::from(a)), false),
            IpAddr::V6(a) => (u128::from(a), true),
        };
        let c = Cidr { net: 0, prefix, v6 };
        if prefix > c.bits() {
            return Err(format!("{s:?}: prefix length {prefix} out of range"));
        }
        Ok(Cidr {
            net: net & !c.host_mask(),
            ..c
        })
    }

    pub fn is_v6(&self) -> bool {
        self.v6
    }

    pub fn prefix(&self) -> u8 {
        self.prefix
    }

    fn bits(&self) -> u8 {
        if self.v6 {
            128
        } else {
            32
        }
    }

    fn host_mask(&self) -> u128 {
        match self.bits() - self.prefix {
            128 => u128::MAX,
            n => (1u128 << n) - 1,
        }
    }

    fn last(&self) -> u128 {
        self.net | self.host_mask()
    }

    fn contains(&self, ip: u128) -> bool {
        (self.net..=self.last()).contains(&ip)
    }

    /// CIDRs nest or are disjoint, so overlapping means one holds the other's first address.
    pub fn overlaps(&self, o: &Cidr) -> bool {
        self.v6 == o.v6 && (self.contains(o.net) || o.contains(self.net))
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.v6 {
            write!(f, "{}/{}", Ipv6Addr::from(self.net), self.prefix)
        } else {
            write!(f, "{}/{}", Ipv4Addr::from(self.net as u32), self.prefix)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// Every block is taken.
    Exhausted,
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Exhausted => f.write_str(
                "CIDR allocation failed; there are no remaining CIDRs left to allocate in the accepted range",
            ),
            Error::Invalid(m) => f.write_str(m),
        }
    }
}

pub struct CidrSet {
    cluster: Cidr,
    node_prefix: u8,
    max: usize,
    allocated: usize,
    next: usize,
    used: Vec<u64>,
}

impl CidrSet {
    pub fn new(cluster: Cidr, node_prefix: u8) -> Result<CidrSet, Error> {
        if node_prefix < cluster.prefix || node_prefix > cluster.bits() {
            return Err(Error::Invalid(format!(
                "node CIDR mask size {node_prefix} must be between the cluster CIDR {cluster} mask size and {}",
                cluster.bits()
            )));
        }
        if cluster.is_v6() && node_prefix - cluster.prefix > MAX_DIFF {
            return Err(Error::Invalid(format!(
                "the node CIDR size is too big: mask size {node_prefix} is more than {MAX_DIFF} bits longer than cluster CIDR {cluster}"
            )));
        }
        let max = 1usize << (node_prefix - cluster.prefix);
        Ok(CidrSet {
            cluster,
            node_prefix,
            max,
            allocated: 0,
            next: 0,
            used: vec![0; max.div_ceil(64)],
        })
    }

    #[cfg(test)]
    pub fn allocated(&self) -> usize {
        self.allocated
    }

    fn bit(&self, i: usize) -> bool {
        (self.used[i / 64] >> (i % 64)) & 1 == 1
    }

    fn set(&mut self, i: usize, on: bool) {
        if on {
            self.used[i / 64] |= 1 << (i % 64);
        } else {
            self.used[i / 64] &= !(1 << (i % 64));
        }
    }

    fn block(&self, index: usize) -> Cidr {
        let shift = self.cluster.bits() - self.node_prefix;
        Cidr {
            net: self.cluster.net | ((index as u128) << shift),
            prefix: self.node_prefix,
            v6: self.cluster.v6,
        }
    }

    /// The next free block, scanning forward from the one after the last allocation and wrapping.
    pub fn allocate_next(&mut self) -> Result<Cidr, Error> {
        if self.allocated == self.max {
            return Err(Error::Exhausted);
        }
        let mut candidate = self.next;
        while self.bit(candidate) {
            candidate = (candidate + 1) % self.max;
        }
        self.next = (candidate + 1) % self.max;
        self.set(candidate, true);
        self.allocated += 1;
        Ok(self.block(candidate))
    }

    fn index_of(&self, ip: u128) -> Result<usize, Error> {
        let out = || {
            Error::Invalid(format!(
                "CIDR containing {ip} is out of the range of {}",
                self.cluster
            ))
        };
        let off = ip.checked_sub(self.cluster.net).ok_or_else(out)?;
        let idx = off
            .checked_shr(u32::from(self.cluster.bits() - self.node_prefix))
            .unwrap_or(0);
        if idx >= self.max as u128 {
            return Err(out());
        }
        Ok(idx as usize)
    }

    /// The blocks `cidr` touches: all of them when it holds the cluster, else those from its
    /// first to its last address.
    fn blocks(&self, cidr: &Cidr) -> Result<(usize, usize), Error> {
        if !self.cluster.overlaps(cidr) {
            return Err(Error::Invalid(format!(
                "cidr {cidr} is out the range of cluster cidr {}",
                self.cluster
            )));
        }
        if self.cluster.prefix >= cidr.prefix {
            return Ok((0, self.max - 1));
        }
        Ok((self.index_of(cidr.net)?, self.index_of(cidr.last())?))
    }

    pub fn release(&mut self, cidr: &Cidr) -> Result<(), Error> {
        let (begin, end) = self.blocks(cidr)?;
        for i in begin..=end {
            if self.bit(i) {
                self.set(i, false);
                self.allocated -= 1;
            }
        }
        Ok(())
    }

    /// Marks every block `cidr` touches as used; blocks already used stay used.
    pub fn occupy(&mut self, cidr: &Cidr) -> Result<(), Error> {
        let (begin, end) = self.blocks(cidr)?;
        for i in begin..=end {
            if !self.bit(i) {
                self.set(i, true);
                self.allocated += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(cluster: &str, node_prefix: u8) -> CidrSet {
        CidrSet::new(Cidr::parse(cluster).unwrap(), node_prefix).unwrap()
    }

    fn next(s: &mut CidrSet) -> String {
        s.allocate_next().unwrap().to_string()
    }

    #[test]
    fn nodes_get_consecutive_blocks_so_podcidrs_never_overlap() {
        let mut s = set("10.244.0.0/16", 24);
        assert_eq!(next(&mut s), "10.244.0.0/24");
        assert_eq!(next(&mut s), "10.244.1.0/24");
        assert_eq!(next(&mut s), "10.244.2.0/24");
    }

    #[test]
    fn exhausted_range_errors_instead_of_reusing_a_block_so_two_nodes_never_share_a_podcidr() {
        let mut s = set("10.0.0.0/24", 26);
        for _ in 0..4 {
            s.allocate_next().unwrap();
        }
        assert_eq!(s.allocate_next(), Err(Error::Exhausted));
    }

    #[test]
    fn released_block_is_reused_after_the_scan_wraps_so_node_churn_does_not_leak_the_range() {
        let mut s = set("10.0.0.0/24", 26);
        let first = s.allocate_next().unwrap();
        for _ in 0..3 {
            s.allocate_next().unwrap();
        }
        s.release(&first).unwrap();
        assert_eq!(s.allocate_next().unwrap(), first);
        assert_eq!(s.allocate_next(), Err(Error::Exhausted));
    }

    #[test]
    fn ipv6_slash64_blocks_are_carved_from_the_slash56_cluster_range() {
        let mut s = set("fd00:244::/56", 64);
        assert_eq!(next(&mut s), "fd00:244::/64");
        assert_eq!(next(&mut s), "fd00:244:0:1::/64");
    }

    #[test]
    fn ipv6_last_block_of_a_slash48_is_addressable_and_the_range_is_65536_wide() {
        let mut s = set("2001:db8:1234::/48", 64);
        s.occupy(&Cidr::parse("2001:db8:1234:ffff::/64").unwrap())
            .unwrap();
        assert_eq!(s.allocated(), 1);
        for _ in 0..65535 {
            s.allocate_next().unwrap();
        }
        assert_eq!(s.allocate_next(), Err(Error::Exhausted));
    }

    #[test]
    fn an_ipv6_range_wider_than_the_bitmap_cap_is_rejected_so_a_typo_cannot_allocate_megabytes() {
        let e = CidrSet::new(Cidr::parse("fd00::/32").unwrap(), 64).err();
        assert!(matches!(e, Some(Error::Invalid(m)) if m.contains("too big")));
    }

    #[test]
    fn ipv4_slash8_with_slash26_nodes_is_accepted_as_upstream_does_so_existing_configs_still_start() {
        let mut s = set("10.0.0.0/8", 26);
        assert_eq!(next(&mut s), "10.0.0.0/26");
        assert_eq!(next(&mut s), "10.0.0.64/26");
    }

    #[test]
    fn node_mask_shorter_than_the_cluster_mask_is_rejected() {
        assert!(CidrSet::new(Cidr::parse("10.0.0.0/24").unwrap(), 16).is_err());
    }

    #[test]
    fn occupied_blocks_are_skipped_so_a_restarted_controller_never_hands_out_a_live_podcidr() {
        let mut s = set("10.0.0.0/16", 24);
        s.occupy(&Cidr::parse("10.0.0.0/24").unwrap()).unwrap();
        s.occupy(&Cidr::parse("10.0.2.0/24").unwrap()).unwrap();
        assert_eq!(next(&mut s), "10.0.1.0/24");
        assert_eq!(next(&mut s), "10.0.3.0/24");
    }

    #[test]
    fn occupying_twice_counts_once_so_a_repeated_node_update_does_not_shrink_the_range() {
        let mut s = set("10.0.0.0/16", 24);
        let c = Cidr::parse("10.0.5.0/24").unwrap();
        s.occupy(&c).unwrap();
        s.occupy(&c).unwrap();
        assert_eq!(s.allocated(), 1);
        s.release(&c).unwrap();
        s.release(&c).unwrap();
        assert_eq!(s.allocated(), 0);
    }

    #[test]
    fn occupying_a_range_larger_than_a_block_takes_every_block_it_touches() {
        let mut s = set("10.0.0.0/16", 24);
        s.occupy(&Cidr::parse("10.0.4.0/22").unwrap()).unwrap();
        assert_eq!(s.allocated(), 4);
        s.occupy(&Cidr::parse("10.0.0.0/8").unwrap()).unwrap();
        assert_eq!(s.allocated(), 256);
    }

    #[test]
    fn cidr_outside_the_cluster_range_is_an_error_not_a_silent_no_op() {
        let mut s = set("10.0.0.0/16", 24);
        assert!(s.occupy(&Cidr::parse("10.1.0.0/24").unwrap()).is_err());
        assert!(s.release(&Cidr::parse("fd00::/64").unwrap()).is_err());
    }

    #[test]
    fn parse_clears_host_bits_like_net_parsecidr() {
        assert_eq!(
            Cidr::parse("10.0.0.7/24").unwrap().to_string(),
            "10.0.0.0/24"
        );
        assert!(Cidr::parse("10.0.0.0").is_err());
        assert!(Cidr::parse("10.0.0.0/33").is_err());
        assert!(Cidr::parse("garbage/8").is_err());
    }
}
