//! Ports of the apimachinery `util/validation` helpers the networking validators use. Each
//! returns upstream's message strings, so callers wrap them in `field.Invalid`.

use crate::cel_runtime::format::{
    anchored, is_dns1123_subdomain, max_len_error, regex_error, DNS1123_SUBDOMAIN_FMT,
};
use crate::field_manager::go_quote;
use crate::status::FieldError;
use regex::Regex;
use std::net::IpAddr;
use std::sync::OnceLock;

const WILDCARD_SUBDOMAIN_MSG: &str = "a wildcard DNS-1123 subdomain must start with '*.', followed by a valid DNS subdomain, which must consist of lower case alphanumeric characters, '-' or '.' and end with an alphanumeric character";
const HTTP_PATH_FMT: &str = r"[A-Za-z0-9/\-._~%!$&'()*+,;=:]+";

/// `IsWildcardDNS1123Subdomain`.
pub(super) fn is_wildcard_dns1123_subdomain(v: &str) -> Vec<String> {
    static FMT: OnceLock<String> = OnceLock::new();
    static RE: OnceLock<Regex> = OnceLock::new();
    let fmt = FMT.get_or_init(|| format!(r"\*\.{DNS1123_SUBDOMAIN_FMT}"));
    let mut errs = Vec::new();
    if v.len() > 253 {
        errs.push(max_len_error(253));
    }
    if !RE.get_or_init(|| anchored(fmt)).is_match(v) {
        errs.push(regex_error(WILDCARD_SUBDOMAIN_MSG, fmt, &["*.example.com"]));
    }
    errs
}

/// `IsValidPortNum`.
pub(super) fn is_valid_port_num(port: i64) -> Vec<String> {
    if (1..=65535).contains(&port) {
        Vec::new()
    } else {
        vec!["must be between 1 and 65535, inclusive".into()]
    }
}

/// `IsValidPortName`.
pub(super) fn is_valid_port_name(port: &str) -> Vec<String> {
    let mut errs = Vec::new();
    if port.len() > 15 {
        errs.push(max_len_error(15));
    }
    if port.is_empty()
        || !port
            .bytes()
            .all(|b| b == b'-' || b.is_ascii_digit() || b.is_ascii_lowercase())
    {
        errs.push("must contain only alpha-numeric characters (a-z, 0-9), and hyphens (-)".into());
    }
    if !port.bytes().any(|b| b.is_ascii_lowercase()) {
        errs.push("must contain at least one letter (a-z)".into());
    }
    if port.contains("--") {
        errs.push("must not contain consecutive hyphens".into());
    }
    if port.starts_with('-') || port.ends_with('-') {
        errs.push("must not begin or end with a hyphen".into());
    }
    errs
}

/// `content.IsPathSegmentName`.
pub(super) fn is_path_segment_name(name: &str) -> Vec<String> {
    for illegal in [".", ".."] {
        if name == illegal {
            return vec![format!("may not be '{illegal}'")];
        }
    }
    ["/", "%"]
        .into_iter()
        .filter(|illegal| name.contains(illegal))
        .map(|illegal| format!("may not contain '{illegal}'"))
        .collect()
}

/// `IsDomainPrefixedPath`.
pub(super) fn domain_prefixed_path_errors(path: &str, value: &str) -> Vec<FieldError> {
    if value.is_empty() {
        return vec![FieldError::required(path, "")];
    }
    let (host, rest) = match value.split_once('/') {
        Some((h, r)) if !h.is_empty() && !r.is_empty() => (h, r),
        _ => {
            return vec![FieldError::invalid(
                path,
                go_quote(value),
                "must be a domain-prefixed path (such as \"acme.io/foo\")",
            )]
        }
    };
    let mut errs: Vec<FieldError> = is_dns1123_subdomain(host)
        .into_iter()
        .map(|m| FieldError::invalid(path, go_quote(host), m))
        .collect();
    if !rest
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/-._~%!$&'()*+,;=:".contains(c))
    {
        errs.push(FieldError::invalid(
            path,
            go_quote(rest),
            regex_error("Invalid path", HTTP_PATH_FMT, &[]),
        ));
    }
    errs
}

/// `netutils.ParseIPSloppy`: like `ParseIP`, but IPv4 octets may carry leading zeros.
pub(super) fn parse_ip_sloppy(s: &str) -> Option<IpAddr> {
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(ip);
    }
    let (head, v4) = match s.rfind(':') {
        Some(i) if s[i + 1..].contains('.') => (&s[..=i], &s[i + 1..]),
        Some(_) => return None,
        None => ("", s),
    };
    let octets: Vec<&str> = v4.split('.').collect();
    if octets.len() != 4
        || !octets
            .iter()
            .all(|o| !o.is_empty() && o.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let trimmed: Vec<&str> = octets
        .iter()
        .map(|o| match o.trim_start_matches('0') {
            "" => "0",
            t => t,
        })
        .collect();
    format!("{head}{}", trimmed.join(".")).parse().ok()
}

fn is_4in6(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some())
}

/// `IsValidIPForLegacyField` with strict validation (`StrictIPCIDRValidation` is on by default).
pub(super) fn legacy_ip_errors(path: &str, value: &str, valid_old: &[&str]) -> Vec<FieldError> {
    if valid_old.contains(&value) {
        return Vec::new();
    }
    let invalid = |m: &str| vec![FieldError::invalid(path, go_quote(value), m)];
    if parse_ip_sloppy(value).is_none() {
        return invalid("must be a valid IP address, (e.g. 10.9.8.7 or 2001:db8::ffff)");
    }
    match value.parse::<IpAddr>() {
        Err(_) => invalid("must not have leading 0s"),
        Ok(ip) if is_4in6(&ip) => invalid("must not be an IPv4-mapped IPv6 address"),
        Ok(_) => Vec::new(),
    }
}

/// `ValidateEndpointIP`.
pub(super) fn endpoint_ip_errors(path: &str, value: &str) -> Vec<FieldError> {
    let Some(ip) = parse_ip_sloppy(value) else {
        return vec![FieldError::invalid(
            path,
            go_quote(value),
            "must be a valid IP address",
        )];
    };
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    let mut msgs = Vec::new();
    if ip.is_unspecified() {
        msgs.push(format!("may not be unspecified ({value})"));
    }
    if ip.is_loopback() {
        msgs.push("may not be in the loopback range (127.0.0.0/8, ::1/128)".to_owned());
    }
    let (link_local, link_local_multicast) = match ip {
        IpAddr::V4(v4) => (v4.is_link_local(), v4.octets()[..3] == [224, 0, 0]),
        IpAddr::V6(v6) => (
            v6.segments()[0] & 0xffc0 == 0xfe80,
            v6.segments()[0] & 0xff0f == 0xff02,
        ),
    };
    if link_local {
        msgs.push("may not be in the link-local range (169.254.0.0/16, fe80::/10)".to_owned());
    }
    if link_local_multicast {
        msgs.push(
            "may not be in the link-local multicast range (224.0.0.0/24, ff02::/10)".to_owned(),
        );
    }
    msgs.into_iter()
        .map(|m| FieldError::invalid(path, go_quote(value), m))
        .collect()
}

/// `netutils.ParseCIDRSloppy`: the IP part is sloppy and the prefix may carry leading zeros.
fn parse_cidr_sloppy(s: &str) -> Option<(IpAddr, u32)> {
    let (ip, bits) = s.split_once('/')?;
    let ip = parse_ip_sloppy(ip)?;
    if bits.is_empty() || !bits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let bits: u32 = bits.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    (bits <= max).then_some((ip, bits))
}

/// `netip.ParsePrefix`: no leading zeros anywhere, no zones.
fn parse_prefix_strict(s: &str) -> Option<(IpAddr, u32)> {
    let (ip, bits) = s.split_once('/')?;
    let ip: IpAddr = ip.parse().ok()?;
    if bits.is_empty()
        || !bits.bytes().all(|b| b.is_ascii_digit())
        || (bits.len() > 1 && bits.starts_with('0'))
    {
        return None;
    }
    let bits: u32 = bits.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    (bits <= max).then_some((ip, bits))
}

fn has_host_bits(ip: IpAddr, bits: u32) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let n = u32::from(v4);
            let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
            n & !mask != 0
        }
        IpAddr::V6(v6) => {
            let n = u128::from(v6);
            let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
            n & !mask != 0
        }
    }
}

/// `IsValidCIDRForLegacyField` with strict validation.
pub(super) fn legacy_cidr_errors(path: &str, value: &str, valid_old: &[&str]) -> Vec<FieldError> {
    if valid_old.contains(&value) {
        return Vec::new();
    }
    let invalid = |m: &str| vec![FieldError::invalid(path, go_quote(value), m)];
    if parse_cidr_sloppy(value).is_none() {
        return invalid("must be a valid CIDR value, (e.g. 10.9.8.0/24 or 2001:db8::/64)");
    }
    match parse_prefix_strict(value) {
        None => invalid("must not have leading 0s in IP or prefix length"),
        Some((IpAddr::V6(v6), _)) if v6.to_ipv4_mapped().is_some() => {
            invalid("must not have an IPv4-mapped IPv6 address")
        }
        Some((ip, bits)) if has_host_bits(ip, bits) => {
            invalid("must not have bits set beyond the prefix length")
        }
        Some(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn sloppy_ip_parsing_accepts_only_leading_zero_variants() {
        assert_eq!(
            parse_ip_sloppy("010.002.003.004"),
            Some(IpAddr::V4(Ipv4Addr::new(10, 2, 3, 4)))
        );
        assert_eq!(
            parse_ip_sloppy("::ffff:010.0.0.1"),
            Some(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x0a00, 1)))
        );
        for bad in ["", "1.2.3", "1.2.3.4.5", "1.2.3.256", "a.b.c.d", "1::2::3"] {
            assert_eq!(parse_ip_sloppy(bad), None, "{bad}");
        }
    }
}
