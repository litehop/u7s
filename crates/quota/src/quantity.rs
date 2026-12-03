/// Parse the numeric portion of a quantity (everything before the unit suffix) scaled by
/// `mult`, into a milli-unit integer.
///
/// Whole-number input is parsed as `i64` and multiplied exactly — this is the original,
/// unchanged path and matters for large magnitudes (e.g. multi-exabyte quantities) where
/// routing through `f64` would lose precision. Only input containing a fractional
/// component (e.g. "1.5") falls back to `f64` parsing, and the milli-unit result is
/// rounded to the nearest integer since milli is this representation's finest granularity
/// — a deliberate, explicit choice rather than the silent truncation-to-zero that `i64`
/// parsing alone would produce. `NaN`/`inf` are rejected: Rust's `f64::from_str` accepts
/// them, but they are not valid Kubernetes quantity values. The scaled (post-`mult`) value
/// is also range-checked against `i64` before the final cast: `f64 as i64` SATURATES to
/// `i64::MAX`/`i64::MIN` on overflow rather than signaling failure, so without this check a
/// monster fractional quantity (e.g. "1e19") would be silently accepted as the saturated
/// max/min instead of rejected as unparseable.
fn parse_number_milli(s: &str, mult: i64) -> Option<i64> {
    if let Ok(n) = s.parse::<i64>() {
        return n.checked_mul(mult);
    }
    let f: f64 = s.parse().ok()?;
    let scaled = f * mult as f64;
    // `i64::MAX` (2^63 - 1) needs 63 bits and isn't exactly representable in f64's 53-bit
    // mantissa, so `i64::MAX as f64` rounds UP to 2^63. A strict `>` would let `scaled ==
    // 2^63.0` through the guard, then saturate to `i64::MAX` on the cast below — so the
    // upper bound must be `>=`, not `>`. `i64::MIN` (-2^63) is a power of two and IS exact,
    // so `<` is correct there.
    if !scaled.is_finite() || scaled < i64::MIN as f64 || scaled >= i64::MAX as f64 {
        return None;
    }
    Some(scaled.round() as i64)
}

/// Parse a Kubernetes quantity string into a raw integer in milli-units.
/// For CPU: "500m" → 500, "1" → 1000, "1.5" → 1500.
/// For memory/storage: "252Mi" → 252*1024*1024*1000, "30Gi" → 30*1024^3*1000.
/// For plain integers: "2" → 2000.
/// Fractional quantities (e.g. "1.5", "1.5Gi") are rounded to the nearest milli-unit —
/// see `parse_number_milli` for why rounding was chosen over rejection.
/// Returns None if the string cannot be parsed.
pub fn parse_quantity_milli(s: &str) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    // Milli suffix
    if let Some(rest) = s.strip_suffix('m') {
        return parse_number_milli(rest, 1);
    }
    // Binary suffixes (Ki, Mi, Gi, Ti, Pi, Ei)
    let binary_suffixes = [
        ("Ki", 1024i64),
        ("Mi", 1024 * 1024),
        ("Gi", 1024 * 1024 * 1024),
        ("Ti", 1024 * 1024 * 1024 * 1024),
        ("Pi", 1024 * 1024 * 1024 * 1024 * 1024),
        ("Ei", 1024 * 1024 * 1024 * 1024 * 1024 * 1024),
    ];
    for (suf, mult) in &binary_suffixes {
        if let Some(rest) = s.strip_suffix(suf) {
            return parse_number_milli(rest, mult * 1000);
        }
    }
    // Decimal SI suffixes (k, M, G, T, P, E)
    let decimal_suffixes = [
        ("k", 1_000i64),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
        ("T", 1_000_000_000_000),
        ("P", 1_000_000_000_000_000),
        ("E", 1_000_000_000_000_000_000),
    ];
    for (suf, mult) in &decimal_suffixes {
        if let Some(rest) = s.strip_suffix(suf) {
            return parse_number_milli(rest, mult * 1000);
        }
    }
    // Plain integer
    parse_number_milli(s, 1000)
}

/// Format a milli-quantity back to a canonical Kubernetes quantity string.
/// For CPU use format_milli_cpu; for memory/storage use format_milli_bytes.
pub fn format_milli_cpu(milli: i64) -> String {
    if milli == 0 {
        return "0".to_string();
    }
    if milli % 1000 == 0 {
        (milli / 1000).to_string()
    } else {
        format!("{}m", milli)
    }
}

pub fn format_milli_bytes(milli: i64) -> String {
    if milli == 0 {
        return "0".to_string();
    }
    let bytes = milli / 1000;
    const EI: i64 = 1024 * 1024 * 1024 * 1024 * 1024 * 1024;
    const PI: i64 = 1024 * 1024 * 1024 * 1024 * 1024;
    const TI: i64 = 1024 * 1024 * 1024 * 1024;
    const GI: i64 = 1024 * 1024 * 1024;
    const MI: i64 = 1024 * 1024;
    const KI: i64 = 1024;
    for (unit, mult) in &[
        ("Ei", EI),
        ("Pi", PI),
        ("Ti", TI),
        ("Gi", GI),
        ("Mi", MI),
        ("Ki", KI),
    ] {
        if bytes % mult == 0 {
            return format!("{}{}", bytes / mult, unit);
        }
    }
    bytes.to_string()
}

pub fn format_milli_integer(milli: i64) -> String {
    (milli / 1000).to_string()
}
/// Classify a quota resource as CPU, memory/storage, or integer for output formatting.
pub fn quantity_format_type(resource_name: &str) -> &'static str {
    match resource_name {
        "cpu" => "cpu",
        r if r.ends_with("cpu") => "cpu",
        "memory" | "ephemeral-storage" => "bytes",
        r if r.ends_with("memory") || r.ends_with("storage") => "bytes",
        r if r.starts_with("hugepages-") => "bytes",
        _ => "integer",
    }
}
