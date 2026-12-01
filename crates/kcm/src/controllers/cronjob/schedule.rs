//! Cron schedule parsing and next-fire-time, with the semantics upstream's CronJob controller gets
//! from `robfig/cron/v3` `ParseStandard`.
//!
//! robfig's grammar is parsed here (it is narrower than croner's: no `L`, `W`, `#`, no `7` for
//! Sunday, `?` allowed in every field, `N/step` meaning `N-max/step`), validated, and handed to
//! croner as an explicit pattern. croner then does the search in a jiff time zone. Two croner
//! behaviours are configured to match robfig:
//!
//! - robfig runs a 01:00 job on both passes of a fall-back hour and skips a 02:00 job in a
//!   spring-forward gap. croner does that for "interval" jobs only, so every hour is emitted with
//!   a step (`h-23/24`, one value), which makes croner classify the job as an interval job.
//! - robfig runs on a day matching day-of-month OR day-of-week unless either field starts with a
//!   star, in which case both must match; the parser is built with `dom_and_dow` accordingly.

use croner::{
    parser::{CronParser, FixedTimeRule, Seconds, Year},
    Cron,
};
use jiff::{tz::TimeZone, Timestamp};

pub enum Schedule {
    Every {
        secs: i64,
    },
    /// A field with no value in range, such as an empty list: never fires.
    Never,
    Cron {
        cron: Box<Cron>,
        tz: TimeZone,
    },
}

impl Schedule {
    /// Seconds since the epoch of the first fire time strictly after `after`, or `None` if there
    /// is none within five years (robfig's search limit).
    pub fn next(&self, after: i64) -> Option<i64> {
        match self {
            Schedule::Every { secs } => after.checked_add(*secs),
            Schedule::Never => None,
            Schedule::Cron { cron, tz } => {
                let start = Timestamp::from_second(after)
                    .ok()?
                    .to_zoned_datetime(tz.clone());
                let found = cron.find_next_occurrence(&start, false).ok()?;
                (i32::from(found.year()) <= i32::from(start.year()) + 5)
                    .then(|| found.timestamp().as_second())
            }
        }
    }
}

struct Bounds {
    min: u32,
    max: u32,
    names: &'static [(&'static str, u32)],
}

const MINUTES: Bounds = Bounds {
    min: 0,
    max: 59,
    names: &[],
};
const HOURS: Bounds = Bounds {
    min: 0,
    max: 23,
    names: &[],
};
const DOM: Bounds = Bounds {
    min: 1,
    max: 31,
    names: &[],
};
const MONTHS: Bounds = Bounds {
    min: 1,
    max: 12,
    names: &[
        ("jan", 1),
        ("feb", 2),
        ("mar", 3),
        ("apr", 4),
        ("may", 5),
        ("jun", 6),
        ("jul", 7),
        ("aug", 8),
        ("sep", 9),
        ("oct", 10),
        ("nov", 11),
        ("dec", 12),
    ],
};
const DOW: Bounds = Bounds {
    min: 0,
    max: 6,
    names: &[
        ("sun", 0),
        ("mon", 1),
        ("tue", 2),
        ("wed", 3),
        ("thu", 4),
        ("fri", 5),
        ("sat", 6),
    ],
};

struct Field {
    bits: u64,
    /// robfig's star bit: the field contained `*` or `?` with a step of at most 1.
    star: bool,
}

impl Field {
    fn values(&self) -> Vec<u32> {
        (0..64).filter(|v| self.bits >> v & 1 == 1).collect()
    }

    fn is_full(&self, b: &Bounds) -> bool {
        (b.min..=b.max).all(|v| self.bits >> v & 1 == 1)
    }

    fn list(&self) -> String {
        self.values()
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Go's `strconv.Atoi` for the values cron accepts.
fn parse_int(s: &str) -> Result<u32, String> {
    let n: i64 = s
        .parse()
        .map_err(|_| format!("failed to parse int from {s}"))?;
    u32::try_from(n).map_err(|_| format!("negative number ({n}) not allowed: {s}"))
}

fn int_or_name(s: &str, b: &Bounds) -> Result<u32, String> {
    let lower = s.to_ascii_lowercase();
    match b.names.iter().find(|(n, _)| *n == lower) {
        Some((_, v)) => Ok(*v),
        None => parse_int(s),
    }
}

fn parse_range(expr: &str, b: &Bounds) -> Result<(u64, bool), String> {
    let range_and_step: Vec<&str> = expr.split('/').collect();
    let low_and_high: Vec<&str> = range_and_step[0].split('-').collect();
    let single = low_and_high.len() == 1;
    let (start, mut end, mut star);
    if low_and_high[0] == "*" || low_and_high[0] == "?" {
        (start, end, star) = (b.min, b.max, true);
    } else {
        start = int_or_name(low_and_high[0], b)?;
        end = match low_and_high.len() {
            1 => start,
            2 => int_or_name(low_and_high[1], b)?,
            _ => return Err(format!("too many hyphens: {expr}")),
        };
        star = false;
    }
    let step = match range_and_step.len() {
        1 => 1,
        2 => {
            let step = parse_int(range_and_step[1])?;
            if single {
                end = b.max;
            }
            if step > 1 {
                star = false;
            }
            step
        }
        _ => return Err(format!("too many slashes: {expr}")),
    };
    if start < b.min {
        return Err(format!(
            "beginning of range ({start}) below minimum ({}): {expr}",
            b.min
        ));
    }
    if end > b.max {
        return Err(format!(
            "end of range ({end}) above maximum ({}): {expr}",
            b.max
        ));
    }
    if start > end {
        return Err(format!(
            "beginning of range ({start}) beyond end of range ({end}): {expr}"
        ));
    }
    if step == 0 {
        return Err(format!("step of range should be a positive number: {expr}"));
    }
    let bits = (start..=end)
        .step_by(step as usize)
        .fold(0u64, |acc, v| acc | 1 << v);
    Ok((bits, star))
}

fn parse_field(field: &str, b: &Bounds) -> Result<Field, String> {
    let mut out = Field {
        bits: 0,
        star: false,
    };
    for expr in field.split(',').filter(|e| !e.is_empty()) {
        let (bits, star) = parse_range(expr, b)?;
        out.bits |= bits;
        out.star |= star;
    }
    Ok(out)
}

/// Whether `name` is a zone `load_zone` accepts, whatever the local zone is.
pub fn zone_valid(name: &str) -> bool {
    load_zone(name, &TimeZone::UTC).is_ok()
}

/// Go's `time.LoadLocation` for the names a schedule or `spec.timeZone` can carry. `Local` is the
/// KCM process's zone upstream, passed in as `local`.
pub fn load_zone(name: &str, local: &TimeZone) -> Result<TimeZone, String> {
    if name.is_empty() || name == "Local" {
        return Ok(local.clone());
    }
    match TimeZone::get(name) {
        Ok(tz) if tz.iana_name() == Some(name) => Ok(tz),
        _ => Err(format!("unknown time zone {name}")),
    }
}

/// Go's `time.ParseDuration`, in whole seconds (a fraction below one second is dropped).
fn parse_go_duration_secs(s: &str) -> Result<i64, String> {
    let bad = || format!("invalid duration {s:?}");
    let (neg, mut rest) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if rest == "0" {
        return Ok(0);
    }
    if rest.is_empty() {
        return Err(bad());
    }
    let mut total_ns: f64 = 0.0;
    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let (num, tail) = rest.split_at(num_end);
        if num.is_empty() || num == "." {
            return Err(bad());
        }
        let unit_end = tail
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(tail.len());
        let (unit, next) = tail.split_at(unit_end);
        let scale = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return Err(bad()),
        };
        total_ns += num.parse::<f64>().map_err(|_| bad())? * scale;
        rest = next;
    }
    if total_ns >= 9.2e18 {
        return Err(bad());
    }
    let secs = (total_ns / 1e9) as i64;
    Ok(if neg { -secs } else { secs })
}

fn descriptor(spec: &str, tz: TimeZone) -> Result<Schedule, String> {
    let pattern = match spec {
        "@yearly" | "@annually" => "0 0 1 1 *",
        "@monthly" => "0 0 1 * *",
        "@weekly" => "0 0 * * 0",
        "@daily" | "@midnight" => "0 0 * * *",
        "@hourly" => "0 * * * *",
        _ => {
            let d = spec
                .strip_prefix("@every ")
                .ok_or_else(|| format!("unrecognized descriptor: {spec}"))?;
            let secs = parse_go_duration_secs(d)
                .map_err(|e| format!("failed to parse duration {spec}: {e}"))?;
            return Ok(Schedule::Every { secs: secs.max(1) });
        }
    };
    fields(&pattern.split(' ').collect::<Vec<_>>(), tz)
}

fn fields(f: &[&str], tz: TimeZone) -> Result<Schedule, String> {
    let minute = parse_field(f[0], &MINUTES)?;
    let hour = parse_field(f[1], &HOURS)?;
    let dom = parse_field(f[2], &DOM)?;
    let month = parse_field(f[3], &MONTHS)?;
    let dow = parse_field(f[4], &DOW)?;
    if [&minute, &hour, &dom, &month, &dow]
        .iter()
        .any(|f| f.bits == 0)
    {
        return Ok(Schedule::Never);
    }
    let and = dom.star || dow.star;
    let (dom_s, dow_s) = if !and && (dom.is_full(&DOM) || dow.is_full(&DOW)) {
        ("*".to_owned(), "*".to_owned())
    } else {
        (dom.list(), dow.list())
    };
    let hours = hour
        .values()
        .iter()
        .map(|h| format!("{h}-23/24"))
        .collect::<Vec<_>>()
        .join(",");
    let pattern = format!("{} {hours} {dom_s} {} {dow_s}", minute.list(), month.list());
    let cron = CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .dom_and_dow(and)
        .fixed_time_rule(FixedTimeRule::NoWildcard)
        .build()
        .parse(&pattern)
        .map_err(|e| format!("{e}: {pattern}"))?;
    Ok(Schedule::Cron {
        cron: Box::new(cron),
        tz,
    })
}

/// `cron.ParseStandard`: five fields or a descriptor, optionally behind `TZ=` or `CRON_TZ=`.
pub fn parse(spec: &str, local: &TimeZone) -> Result<Schedule, String> {
    if spec.is_empty() {
        return Err("empty spec string".into());
    }
    let (tz, spec) = if spec.starts_with("TZ=") || spec.starts_with("CRON_TZ=") {
        let (Some(i), Some(eq)) = (spec.find(' '), spec.find('=')) else {
            return Err(format!("invalid schedule format: {spec}"));
        };
        let tz = load_zone(&spec[eq + 1..i], local)
            .map_err(|e| format!("provided bad location {}: {e}", &spec[eq + 1..i]))?;
        (tz, spec[i..].trim())
    } else {
        (local.clone(), spec)
    };
    if spec.starts_with('@') {
        return descriptor(spec, tz);
    }
    let f: Vec<&str> = spec.split_whitespace().collect();
    if f.len() != 5 {
        return Err(format!(
            "expected exactly 5 fields, found {}: {f:?}",
            f.len()
        ));
    }
    fields(&f, tz)
}
