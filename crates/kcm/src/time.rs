//! Wall clock and timestamp parsing shared by the narrow projections and controllers.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

pub fn now_secs() -> i64 {
    since_epoch().as_secs() as i64
}

pub fn now_ms() -> i64 {
    since_epoch().as_millis() as i64
}

pub fn now_ns() -> i64 {
    since_epoch().as_nanos() as i64
}

/// Seconds since the epoch of an RFC 3339 UTC timestamp as the apiserver writes them
/// (`2026-01-02T03:04:05Z`).
pub fn parse_time(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || !s.ends_with('Z') || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, sec) = (n(11..13)?, n(14..16)?, n(17..19)?);
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + mi * 60 + sec)
}

/// Microseconds since the epoch of an RFC 3339 UTC timestamp with optional fractional seconds, as
/// a `MicroTime` is written (`2026-01-02T03:04:05.123456Z`).
pub fn parse_time_micros(s: &str) -> Option<i64> {
    let secs = parse_time(s)?;
    let frac = s.get(19..s.len() - 1)?;
    let micros = match frac.strip_prefix('.') {
        None if frac.is_empty() => 0,
        None => return None,
        Some(d) if !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{:0<6}", &d[..d.len().min(6)])
                .parse::<i64>()
                .ok()?
        }
        Some(_) => return None,
    };
    Some(secs * 1_000_000 + micros)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn micro_timestamp_keeps_the_fraction() {
        assert_eq!(parse_time_micros("1970-01-01T00:00:01.5Z"), Some(1_500_000));
        assert_eq!(
            parse_time_micros("1970-01-01T00:00:01.000123Z"),
            Some(1_000_123)
        );
        assert_eq!(parse_time_micros("1970-01-01T00:00:01Z"), Some(1_000_000));
        assert_eq!(parse_time_micros("1970-01-01T00:00:01.xZ"), None);
    }

    #[test]
    fn timestamp_parses_to_epoch_seconds() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2024-02-29T23:59:59Z"), Some(1709251199));
        assert_eq!(parse_time("garbage"), None);
    }
}
