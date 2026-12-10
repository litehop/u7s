//! `resource.Quantity` as the HPA reads and writes it: the wire string is kept verbatim, and read
//! as a milli-value (`MilliValue`, rounded away from zero like upstream) or an approximate float
//! (`AsApproximateFloat64`, used for tolerances).

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Quantity(pub String);

impl Quantity {
    pub fn milli_value(&self) -> Option<i64> {
        milli_value(&self.0)
    }

    pub fn as_approximate_f64(&self) -> Option<f64> {
        as_approximate_f64(&self.0)
    }
}

struct Parsed {
    negative: bool,
    digits: i128,
    frac_len: i32,
    exp10: i32,
    binary_power: u32,
}

fn parse(s: &str) -> Option<Parsed> {
    let (negative, rest) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let (num, suffix) = rest.split_at(end);
    let (int_part, frac_part) = match num.split_once('.') {
        Some((i, f)) => (i, f),
        None => (num, ""),
    };
    if (int_part.is_empty() && frac_part.is_empty()) || frac_part.contains('.') {
        return None;
    }
    let digits: i128 = format!("{int_part}{frac_part}").parse().ok()?;
    let mut parsed = Parsed {
        negative,
        digits,
        frac_len: frac_part.len() as i32,
        exp10: 0,
        binary_power: 0,
    };
    let exponent = suffix
        .strip_prefix(['e', 'E'])
        .and_then(|e| e.parse::<i32>().ok());
    if let Some(e) = exponent {
        parsed.exp10 = e;
        return Some(parsed);
    }
    match suffix {
        "" => {}
        "n" => parsed.exp10 = -9,
        "u" => parsed.exp10 = -6,
        "m" => parsed.exp10 = -3,
        "k" => parsed.exp10 = 3,
        "M" => parsed.exp10 = 6,
        "G" => parsed.exp10 = 9,
        "T" => parsed.exp10 = 12,
        "P" => parsed.exp10 = 15,
        "E" => parsed.exp10 = 18,
        "Ki" => parsed.binary_power = 1,
        "Mi" => parsed.binary_power = 2,
        "Gi" => parsed.binary_power = 3,
        "Ti" => parsed.binary_power = 4,
        "Pi" => parsed.binary_power = 5,
        "Ei" => parsed.binary_power = 6,
        _ => return None,
    }
    Some(parsed)
}

pub fn milli_value(s: &str) -> Option<i64> {
    let p = parse(s)?;
    let magnitude = p
        .digits
        .checked_mul(1024i128.checked_pow(p.binary_power)?)?;
    let e = p.exp10 - p.frac_len + 3;
    let scaled = if e >= 0 {
        magnitude.checked_mul(10i128.checked_pow(u32::try_from(e).ok()?)?)?
    } else {
        let div = 10i128.checked_pow(u32::try_from(-e).ok()?)?;
        magnitude / div + i128::from(magnitude % div != 0)
    };
    let signed = if p.negative { -scaled } else { scaled };
    i64::try_from(signed).ok()
}

pub fn as_approximate_f64(s: &str) -> Option<f64> {
    let p = parse(s)?;
    let v =
        p.digits as f64 * 10f64.powi(p.exp10 - p.frac_len) * 1024f64.powi(p.binary_power as i32);
    Some(if p.negative { -v } else { v })
}

/// `buildQuantity`: memory is BinarySI, everything else DecimalSI, from a milli-value.
pub fn build_quantity(resource: &str, milli: i64) -> Quantity {
    Quantity(format_milli(milli, resource == "memory"))
}

/// Canonical form of `resource.NewMilliQuantity(milli, format)`. BinarySI cannot carry a
/// fraction, so a milli-valued binary quantity falls back to DecimalSI as upstream does.
pub fn format_milli(milli: i64, binary: bool) -> String {
    if milli == 0 {
        return "0".to_string();
    }
    if milli % 1000 != 0 {
        return format!("{milli}m");
    }
    let units = milli / 1000;
    if binary {
        for (suffix, shift) in [
            ("Ei", 60),
            ("Pi", 50),
            ("Ti", 40),
            ("Gi", 30),
            ("Mi", 20),
            ("Ki", 10),
        ] {
            let unit = 1i64 << shift;
            if units % unit == 0 {
                return format!("{}{suffix}", units / unit);
            }
        }
        return units.to_string();
    }
    for (suffix, exp) in [
        ("E", 18),
        ("P", 15),
        ("T", 12),
        ("G", 9),
        ("M", 6),
        ("k", 3),
    ] {
        let unit = 10i64.pow(exp);
        if units % unit == 0 {
            return format!("{}{suffix}", units / unit);
        }
    }
    units.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn milli_value_reads_every_spelling_a_target_can_use() {
        for (s, want) in [
            ("500m", Some(500)),
            ("1", Some(1000)),
            ("1.5", Some(1500)),
            ("100Mi", Some(100 * 1024 * 1024 * 1000)),
            ("2k", Some(2_000_000)),
            ("1e3", Some(1_000_000)),
            ("-2", Some(-2000)),
            ("0.0001", Some(1)),
            ("", None),
            ("abc", None),
            ("1Xi", None),
            ("1.2.3", None),
            ("1E", None),
        ] {
            assert_eq!(
                milli_value(s),
                want,
                "{s}: a wrong target makes the HPA scale to the wrong size"
            );
        }
    }

    #[test]
    fn milli_value_rounds_sub_milli_up_like_upstream() {
        assert_eq!(
            milli_value("1500u"),
            Some(2),
            "MilliValue rounds up, never to zero"
        );
        assert_eq!(milli_value("-1500u"), Some(-2));
    }

    #[test]
    fn tolerance_float_matches_the_decimal_the_user_wrote() {
        let t = Quantity("0.05".into());
        assert!((t.as_approximate_f64().unwrap() - 0.05).abs() < 1e-12);
        assert!((Quantity("500m".into()).as_approximate_f64().unwrap() - 0.5).abs() < 1e-12);
    }

    #[test]
    fn built_quantity_uses_the_format_metrics_server_reports() {
        for (resource, milli, want) in [
            ("cpu", 500, "500m"),
            ("cpu", 2000, "2"),
            ("cpu", 1_000_000, "1k"),
            ("cpu", 1_500_000, "1500"),
            ("cpu", 0, "0"),
            ("memory", 1024 * 1024 * 1000, "1Mi"),
            ("memory", 1500 * 1000, "1500"),
            ("memory", 1500, "1500m"),
            ("memory", 3 * 1024 * 1000, "3Ki"),
        ] {
            assert_eq!(
                build_quantity(resource, milli).0,
                want,
                "{resource} {milli}"
            );
        }
    }

    #[test]
    fn formatted_quantities_parse_back_to_the_same_value() {
        for milli in [1, 999, 1000, 1_500_000, 7 * 1024 * 1000, 1 << 40] {
            for binary in [false, true] {
                assert_eq!(milli_value(&format_milli(milli, binary)), Some(milli));
            }
        }
    }
}
