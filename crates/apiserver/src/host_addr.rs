//! Default advertise address selection, ported from upstream
//! `k8s.io/apimachinery/pkg/util/net` (`ResolveBindAddress`, `ChooseHostInterface`) and
//! `ServerRunOptions.DefaultAdvertiseAddress`.
//!
//! Routing tables come from `/proc/net/route` and `/proc/net/ipv6_route`. Where the IPv4 file
//! is absent (macOS, the dev host) upstream falls back to the first usable interface address,
//! and so does this. `getifaddrs` serves both platforms.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyhow::{anyhow, bail};

const V4_ROUTE_FILE: &str = "/proc/net/route";
const V6_ROUTE_FILE: &str = "/proc/net/ipv6_route";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    V4,
    V6,
}

const PREFER_V4: [Family; 2] = [Family::V4, Family::V6];
const PREFER_V6: [Family; 2] = [Family::V6, Family::V4];

fn family_of(ip: IpAddr) -> Family {
    match ip.to_canonical() {
        IpAddr::V4(_) => Family::V4,
        IpAddr::V6(_) => Family::V6,
    }
}

fn is_global_unicast(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => {
            !a.is_unspecified()
                && !a.is_loopback()
                && !a.is_multicast()
                && !a.is_link_local()
                && a != Ipv4Addr::BROADCAST
        }
        IpAddr::V6(a) => {
            !a.is_unspecified()
                && !a.is_loopback()
                && !a.is_multicast()
                && (a.segments()[0] & 0xffc0) != 0xfe80
        }
    }
}

pub(crate) struct Iface {
    name: String,
    up: bool,
    loopback: bool,
    point_to_point: bool,
    addrs: Vec<IpAddr>,
}

/// A snapshot of what the host exposes. `v4_routes` is `None` when the routing file does not
/// exist; `v6_routes` is `None` when it cannot be read (it is optional upstream).
pub(crate) struct HostNet {
    v4_routes: Option<String>,
    v6_routes: Option<String>,
    ifaces: Vec<Iface>,
}

impl HostNet {
    pub(crate) fn probe() -> std::io::Result<Self> {
        let v4_routes = match std::fs::read_to_string(V4_ROUTE_FILE) {
            Ok(s) => Some(s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(Self {
            v4_routes,
            v6_routes: std::fs::read_to_string(V6_ROUTE_FILE).ok(),
            ifaces: interfaces()?,
        })
    }
}

fn interfaces() -> std::io::Result<Vec<Iface>> {
    let mut ifaces: Vec<Iface> = Vec::new();
    // SAFETY: getifaddrs fills a list we only read until freeifaddrs; every pointer is
    // null-checked and the sockaddr cast is guarded by its address family.
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            cur = ifa.ifa_next;
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                .to_string_lossy()
                .into_owned();
            let flags = ifa.ifa_flags as libc::c_int;
            let idx = match ifaces.iter().position(|i| i.name == name) {
                Some(i) => i,
                None => {
                    ifaces.push(Iface {
                        name,
                        up: flags & libc::IFF_UP != 0,
                        loopback: flags & libc::IFF_LOOPBACK != 0,
                        point_to_point: flags & libc::IFF_POINTOPOINT != 0,
                        addrs: Vec::new(),
                    });
                    ifaces.len() - 1
                }
            };
            if ifa.ifa_addr.is_null() {
                continue;
            }
            match (*ifa.ifa_addr).sa_family as libc::c_int {
                libc::AF_INET => {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    ifaces[idx].addrs.push(IpAddr::V4(ip));
                }
                libc::AF_INET6 => {
                    let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    ifaces[idx]
                        .addrs
                        .push(IpAddr::V6(sin6.sin6_addr.s6_addr.into()));
                }
                _ => {}
            }
        }
        libc::freeifaddrs(head);
    }
    Ok(ifaces)
}

struct Route {
    iface: String,
    family: Family,
}

fn decode_hex(s: &str, len: usize) -> anyhow::Result<Vec<u8>> {
    if s.is_empty() {
        bail!("input is nil");
    }
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        bail!("invalid hex address {s:?} in route");
    }
    let bytes = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|e| anyhow!("invalid hex address {s:?} in route: {e}"))?;
    if bytes.len() != len {
        bail!("invalid IP address in route");
    }
    Ok(bytes)
}

fn parse_v4_default_routes(input: &str) -> anyhow::Result<Vec<Route>> {
    let mut routes = Vec::new();
    for line in input.lines() {
        if line.starts_with("Iface") {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.is_empty() {
            continue;
        }
        if fields.len() < 3 {
            bail!("malformed route line {line:?}");
        }
        let dest = decode_hex(fields[1], 4)?;
        decode_hex(fields[2], 4)?;
        if dest.iter().any(|b| *b != 0) {
            continue;
        }
        routes.push(Route {
            iface: fields[0].to_owned(),
            family: Family::V4,
        });
    }
    Ok(routes)
}

fn parse_v6_default_routes(input: &str) -> anyhow::Result<Vec<Route>> {
    let mut routes = Vec::new();
    for line in input.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.is_empty() {
            continue;
        }
        if fields.len() < 10 {
            bail!("malformed route line {line:?}");
        }
        let dest = decode_hex(fields[0], 16)?;
        let gw = decode_hex(fields[4], 16)?;
        if dest.iter().any(|b| *b != 0) || gw.iter().all(|b| *b == 0) {
            continue;
        }
        routes.push(Route {
            iface: fields[9].to_owned(),
            family: Family::V6,
        });
    }
    Ok(routes)
}

fn up_global_ip(iface: &Iface, family: Family) -> Option<IpAddr> {
    if !iface.up {
        return None;
    }
    iface
        .addrs
        .iter()
        .copied()
        .find(|ip| family_of(*ip) == family && is_global_unicast(*ip))
}

fn ip_from_loopback_interface(ifaces: &[Iface], family: Family) -> Option<IpAddr> {
    ifaces
        .iter()
        .filter(|i| i.loopback)
        .find_map(|i| up_global_ip(i, family))
}

fn choose_ip_from_host_interfaces(ifaces: &[Iface], prefs: [Family; 2]) -> anyhow::Result<IpAddr> {
    if ifaces.is_empty() {
        bail!("no interfaces found on host.");
    }
    for family in prefs {
        for iface in ifaces {
            if !iface.up || iface.loopback || iface.point_to_point {
                continue;
            }
            if let Some(ip) = iface
                .addrs
                .iter()
                .copied()
                .find(|ip| family_of(*ip) == family && is_global_unicast(*ip))
            {
                return Ok(ip);
            }
        }
    }
    bail!("no acceptable interface with global unicast address found on host")
}

fn choose_host_interface(host: &HostNet, prefs: [Family; 2]) -> anyhow::Result<IpAddr> {
    let Some(v4) = &host.v4_routes else {
        return choose_ip_from_host_interfaces(&host.ifaces, prefs);
    };
    let mut routes = parse_v4_default_routes(v4)?;
    if let Some(Ok(v6)) = host.v6_routes.as_deref().map(parse_v6_default_routes) {
        routes.extend(v6);
    }
    if routes.is_empty() {
        bail!("no default routes found in {V4_ROUTE_FILE:?} or {V6_ROUTE_FILE:?}");
    }
    for family in prefs {
        for route in routes.iter().filter(|r| r.family == family) {
            let iface = host
                .ifaces
                .iter()
                .find(|i| i.name == route.iface)
                .ok_or_else(|| anyhow!("route ip+net: no such network interface"))?;
            if let Some(ip) = up_global_ip(iface, family) {
                return Ok(ip);
            }
            // A default route over link-local-only interfaces: the global address lives on lo.
            if let Some(ip) = ip_from_loopback_interface(&host.ifaces, family) {
                return Ok(ip);
            }
        }
    }
    bail!("unable to select an IP from default routes.")
}

/// Upstream `ResolveBindAddress`: an unset, unspecified or loopback address becomes the host's
/// default-route IP of the same family; anything else is returned as given.
pub(crate) fn resolve_bind_address(
    bind: Option<IpAddr>,
    probe: impl FnOnce() -> std::io::Result<HostNet>,
) -> anyhow::Result<IpAddr> {
    match bind {
        Some(ip) if !ip.is_unspecified() && !ip.is_loopback() => Ok(ip),
        _ => {
            let prefs = match bind {
                Some(ip) if family_of(ip) == Family::V6 => PREFER_V6,
                _ => PREFER_V4,
            };
            choose_host_interface(&probe()?, prefs)
        }
    }
}

/// Upstream `DefaultAdvertiseAddress` for an unset `--advertise-address`, with `--listen`'s
/// primary entry as the bind address. The port stays the listen port.
pub(crate) fn default_advertise_address(
    listen: &str,
    probe: impl FnOnce() -> std::io::Result<HostNet>,
) -> anyhow::Result<SocketAddr> {
    let sock = listen
        .parse::<SocketAddr>()
        .map_err(|e| anyhow!("--listen {listen:?} is not an IP:port socket address: {e}"))?;
    let ip = resolve_bind_address(Some(sock.ip()), probe).map_err(|e| {
        anyhow!(
            "Unable to find suitable network address.error='{e}'. Try to set the \
             AdvertiseAddress directly or provide a valid BindAddress to fix this."
        )
    })?;
    Ok(SocketAddr::new(ip, sock.port()))
}

/// An unset or unspecified (`0.0.0.0` / `::`) advertise host is resolved like upstream's
/// `DefaultAdvertiseAddress`, on the secure (`--listen`) port; the resolved IP is added to
/// the serving certificate SANs because clients are told to dial it.
pub(crate) fn resolve_server_address(
    advertise: Option<&str>,
    listen: &str,
    cert_sans: &mut Vec<String>,
    probe: impl FnOnce() -> std::io::Result<HostNet>,
) -> anyhow::Result<String> {
    if let Some(addr) = advertise {
        let unspecified = matches!(
            crate::tls::parse_advertise(addr),
            Ok(Some((host, _))) if host.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified())
        );
        if !unspecified {
            return Ok(addr.to_owned());
        }
    }
    let sock = default_advertise_address(listen, probe)?;
    cert_sans.push(sock.ip().to_string());
    Ok(format!("https://{sock}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const V4_HEADER: &str =
        "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n";
    // 0100A8C0 is 192.168.0.1 in the kernel's little-endian hex.
    const V4_DEFAULT_ETH0: &str = "eth0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n";
    const V4_LOCAL_ETH0: &str = "eth0\t0000A8C0\t00000000\t0001\t0\t0\t100\t0000FFFF\t0\t0\t0\n";

    fn v6_default(iface: &str) -> String {
        format!(
            "00000000000000000000000000000000 00 00000000000000000000000000000000 00 \
             fe800000000000000000000000000001 00000064 00000001 00000000 00000003 {iface}\n"
        )
    }

    fn v6_unreachable_default(iface: &str) -> String {
        format!(
            "00000000000000000000000000000000 00 00000000000000000000000000000000 00 \
             00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 {iface}\n"
        )
    }

    fn iface(name: &str, flags: &[&str], addrs: &[&str]) -> Iface {
        Iface {
            name: name.to_owned(),
            up: flags.contains(&"up"),
            loopback: flags.contains(&"lo"),
            point_to_point: flags.contains(&"p2p"),
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
        }
    }

    fn lo() -> Iface {
        iface("lo", &["up", "lo"], &["127.0.0.1", "::1"])
    }

    fn host(v4: Option<String>, v6: Option<String>, ifaces: Vec<Iface>) -> HostNet {
        HostNet {
            v4_routes: v4,
            v6_routes: v6,
            ifaces,
        }
    }

    fn v4_table() -> String {
        format!("{V4_HEADER}{V4_DEFAULT_ETH0}{V4_LOCAL_ETH0}")
    }

    fn resolve(bind: Option<&str>, h: HostNet) -> anyhow::Result<IpAddr> {
        resolve_bind_address(bind.map(|b| b.parse().unwrap()), || Ok(h))
    }

    #[test]
    fn single_node_with_only_ipv4_publishes_the_default_route_interface_address_not_loopback() {
        let h = host(
            Some(v4_table()),
            None,
            vec![
                lo(),
                iface("docker0", &["up"], &["172.17.0.1"]),
                iface("eth0", &["up"], &["fe80::1", "192.168.0.50"]),
            ],
        );
        assert_eq!(
            resolve(None, h).unwrap().to_string(),
            "192.168.0.50",
            "the kubernetes endpoint must be the interface the default route leaves through, \
             not the first interface and not loopback, or pods cannot reach the apiserver"
        );
    }

    #[test]
    fn ipv6_only_host_publishes_its_default_route_ipv6_address() {
        let h = host(
            Some(V4_HEADER.to_owned()),
            Some(v6_default("eth0")),
            vec![lo(), iface("eth0", &["up"], &["fe80::1", "2001:db8::5"])],
        );
        assert_eq!(
            resolve(Some("::"), h).unwrap().to_string(),
            "2001:db8::5",
            "an IPv6-only host has no v4 default route; the endpoint must come from the v6 table"
        );
    }

    #[test]
    fn dual_stack_prefers_ipv4_for_unset_bind_and_ipv6_for_an_ipv6_bind() {
        let build = || {
            host(
                Some(v4_table()),
                Some(v6_default("eth0")),
                vec![
                    lo(),
                    iface("eth0", &["up"], &["192.168.0.50", "2001:db8::5"]),
                ],
            )
        };
        assert_eq!(resolve(None, build()).unwrap().to_string(), "192.168.0.50");
        assert_eq!(
            resolve(Some("0.0.0.0"), build()).unwrap().to_string(),
            "192.168.0.50"
        );
        assert_eq!(
            resolve(Some("::1"), build()).unwrap().to_string(),
            "2001:db8::5",
            "an IPv6 bind address keeps the endpoint in its own family on a dual-stack host"
        );
    }

    #[test]
    fn ipv6_unreachable_default_route_is_not_a_usable_default() {
        let h = host(
            Some(V4_HEADER.to_owned()),
            Some(v6_unreachable_default("eth0")),
            vec![lo(), iface("eth0", &["up"], &["2001:db8::5"])],
        );
        assert!(
            resolve(Some("::"), h)
                .unwrap_err()
                .to_string()
                .contains("no default routes found"),
            "a gateway-less v6 default (kernel loopback/unreachable entry) must not be chosen"
        );
    }

    #[test]
    fn host_without_a_default_route_fails_loudly_instead_of_publishing_loopback() {
        let h = host(
            Some(format!("{V4_HEADER}{V4_LOCAL_ETH0}")),
            None,
            vec![lo(), iface("eth0", &["up"], &["192.168.0.50"])],
        );
        let err = resolve(None, h).unwrap_err().to_string();
        assert_eq!(
            err, "no default routes found in \"/proc/net/route\" or \"/proc/net/ipv6_route\"",
            "with no default route the apiserver must refuse to start with upstream's error"
        );
    }

    #[test]
    fn default_route_interface_without_a_global_address_falls_back_to_the_loopback_interface_global_ip(
    ) {
        let h = host(
            Some(v4_table()),
            None,
            vec![
                iface("lo", &["up", "lo"], &["127.0.0.1", "10.1.1.1"]),
                iface("eth0", &["up"], &["169.254.3.3"]),
            ],
        );
        assert_eq!(resolve(None, h).unwrap().to_string(), "10.1.1.1");
    }

    #[test]
    fn default_route_over_a_down_interface_errors_like_upstream() {
        let h = host(
            Some(v4_table()),
            None,
            vec![lo(), iface("eth0", &[], &["192.168.0.50"])],
        );
        assert_eq!(
            resolve(None, h).unwrap_err().to_string(),
            "unable to select an IP from default routes."
        );
    }

    #[test]
    fn host_without_routing_files_takes_the_first_up_global_interface_skipping_loopback_and_p2p() {
        let h = host(
            None,
            None,
            vec![
                lo(),
                iface("utun0", &["up", "p2p"], &["100.64.0.2"]),
                iface("en1", &[], &["10.9.9.9"]),
                iface("en0", &["up"], &["fe80::1", "192.168.1.7"]),
            ],
        );
        assert_eq!(
            resolve(None, h).unwrap().to_string(),
            "192.168.1.7",
            "a macOS dev host has no /proc routing table; it must still land on a LAN address"
        );
    }

    #[test]
    fn host_with_nothing_usable_errors() {
        assert_eq!(
            resolve(None, host(None, None, vec![lo()]))
                .unwrap_err()
                .to_string(),
            "no acceptable interface with global unicast address found on host"
        );
        assert_eq!(
            resolve(None, host(None, None, vec![]))
                .unwrap_err()
                .to_string(),
            "no interfaces found on host."
        );
    }

    #[test]
    fn specific_non_loopback_bind_address_is_used_without_probing_the_host() {
        let ip = resolve_bind_address(Some("10.0.0.5".parse().unwrap()), || {
            panic!("a routable bind address needs no host probe")
        })
        .unwrap();
        assert_eq!(ip.to_string(), "10.0.0.5");
    }

    #[test]
    fn default_advertise_address_keeps_the_listen_port_and_replaces_wildcard_and_loopback() {
        let build = || {
            Ok(host(
                Some(v4_table()),
                None,
                vec![lo(), iface("eth0", &["up"], &["192.168.0.50"])],
            ))
        };
        for listen in ["0.0.0.0:6448", "127.0.0.1:6448"] {
            assert_eq!(
                default_advertise_address(listen, build)
                    .unwrap()
                    .to_string(),
                "192.168.0.50:6448",
                "{listen}"
            );
        }
        assert_eq!(
            default_advertise_address("10.0.0.5:6448", build)
                .unwrap()
                .to_string(),
            "10.0.0.5:6448"
        );
    }

    fn eth0_host() -> std::io::Result<HostNet> {
        Ok(host(
            Some(v4_table()),
            None,
            vec![lo(), iface("eth0", &["up"], &["192.168.0.50"])],
        ))
    }

    #[test]
    fn unset_and_unspecified_advertise_resolve_identically_and_land_in_the_cert_sans() {
        let mut results = vec![];
        for advertise in [None, Some("https://0.0.0.0:7000"), Some("[::]:7000")] {
            let mut sans = vec!["extra.example".to_owned()];
            let addr =
                resolve_server_address(advertise, "0.0.0.0:6448", &mut sans, eth0_host).unwrap();
            assert_eq!(
                sans,
                ["extra.example", "192.168.0.50"],
                "{advertise:?}: clients dial the resolved IP, so the serving cert must cover it"
            );
            results.push(addr);
        }
        assert_eq!(
            results, ["https://192.168.0.50:6448"; 3],
            "an explicit unspecified host must behave as unset (upstream IsUnspecified), \
             on the secure port, or no kubernetes endpoint is published"
        );
    }

    #[test]
    fn specified_advertise_is_kept_verbatim_and_adds_no_san() {
        let mut sans = vec![];
        let addr = resolve_server_address(
            Some("https://10.1.2.3:7000"),
            "0.0.0.0:6448",
            &mut sans,
            eth0_host,
        )
        .unwrap();
        assert_eq!(addr, "https://10.1.2.3:7000");
        assert!(sans.is_empty());
    }

    #[test]
    fn default_advertise_address_rejects_an_unparsable_listen_instead_of_guessing_a_port() {
        let err = default_advertise_address("myhost:6448", || Ok(host(None, None, vec![lo()])))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--listen"),
            "a guessed 6443 would publish an endpoint nothing listens on: {err}"
        );
    }

    #[test]
    fn default_advertise_address_error_tells_the_operator_to_set_the_flag() {
        let err = default_advertise_address("0.0.0.0:6443", || Ok(host(None, None, vec![lo()])))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Unable to find suitable network address.error='")
                && err.contains("Try to set the AdvertiseAddress directly"),
            "{err}"
        );
    }

    #[test]
    fn global_unicast_matches_go() {
        for (ip, want) in [
            ("192.168.0.1", true),
            ("2001:db8::1", true),
            ("127.0.0.1", false),
            ("169.254.1.1", false),
            ("fe80::1", false),
            ("224.0.0.1", false),
            ("ff02::1", false),
            ("0.0.0.0", false),
            ("255.255.255.255", false),
        ] {
            assert_eq!(is_global_unicast(ip.parse().unwrap()), want, "{ip}");
        }
    }

    #[test]
    fn live_host_probe_enumerates_a_loopback_interface() {
        let ifaces = interfaces().expect("getifaddrs");
        assert!(
            ifaces
                .iter()
                .any(|i| i.loopback && i.addrs.iter().any(|a| a.is_loopback())),
            "getifaddrs wrapper must see lo with a loopback address, or flag/sockaddr decoding is broken"
        );
    }
}
