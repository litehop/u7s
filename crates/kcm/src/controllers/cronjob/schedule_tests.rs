use super::schedule::{parse, Schedule};
use jiff::{tz::TimeZone, Timestamp};
use std::collections::BTreeMap;

const FIXTURE: &str = include_str!("testdata/robfig_schedule.tsv");

fn rfc3339(s: &str) -> i64 {
    s.parse::<Timestamp>().unwrap().as_second()
}

fn show(v: &[i64]) -> String {
    v.iter()
        .map(|t| Timestamp::from_second(*t).unwrap().to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn fire_times(s: &Schedule, start: i64, n: usize) -> Vec<i64> {
    let mut out = Vec::new();
    let mut t = start;
    while out.len() < n {
        match s.next(t) {
            Some(next) => {
                out.push(next);
                t = next;
            }
            None => break,
        }
    }
    out
}

/// The fixture is what upstream's scheduler returned (robfig/cron v3.0.1 `ParseStandard` and
/// `Next`), so a failing row means a CronJob fires at a different time than on a real Kubernetes
/// control plane (a missed or doubled run around DST), or a schedule is accepted that upstream
/// rejects.
#[test]
fn schedule_engine_matches_robfig_on_every_fixture_row() {
    let mut per_category: BTreeMap<&str, usize> = BTreeMap::new();
    let mut failures = Vec::new();
    for line in FIXTURE.lines().filter(|l| !l.starts_with('#')) {
        let f: Vec<&str> = line.split('\t').collect();
        assert_eq!(f.len(), 5, "malformed row {line:?}");
        let (cat, src, spec, start, want) = (f[0], f[1], f[2], f[3], f[4]);
        *per_category.entry(cat).or_default() += 1;
        let s = match (parse(spec, &TimeZone::UTC), want) {
            (Err(_), "ERR") => continue,
            (Err(e), _) => {
                failures.push(format!("{src} {spec:?}: upstream accepts, we reject: {e}"));
                continue;
            }
            (Ok(_), "ERR") => {
                failures.push(format!("{src} {spec:?}: upstream rejects, we accept"));
                continue;
            }
            (Ok(s), _) => s,
        };
        let expected: Vec<i64> = if want == "NONE" {
            vec![]
        } else {
            want.split(',').map(rfc3339).collect()
        };
        let got = fire_times(&s, rfc3339(start), expected.len().max(1));
        if got != expected {
            failures.push(format!(
                "{src} {spec:?} from {start}: want {}, got {}",
                show(&expected),
                show(&got)
            ));
        }
    }
    eprintln!("fixture rows per category: {per_category:?}");
    assert!(
        failures.is_empty(),
        "{} rows differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// A schedule with no zone prefix runs in the KCM process's zone, so a daily midnight CronJob on a
/// non-UTC control plane fires at local midnight, not UTC midnight; an explicit `TZ=` still wins.
#[test]
fn unprefixed_schedule_follows_the_injected_system_zone() {
    let ny = jiff::tz::TimeZone::get("America/New_York").unwrap();
    let start = rfc3339("2024-06-01T12:00:00Z");
    let local = parse("0 0 * * *", &ny).unwrap();
    assert_eq!(
        show(&fire_times(&local, start, 2)),
        "2024-06-02T04:00:00Z,2024-06-03T04:00:00Z"
    );
    let utc = parse("0 0 * * *", &TimeZone::UTC).unwrap();
    assert_eq!(show(&fire_times(&utc, start, 1)), "2024-06-02T00:00:00Z");
    let explicit = parse("TZ=UTC 0 0 * * *", &ny).unwrap();
    assert_eq!(
        show(&fire_times(&explicit, start, 1)),
        "2024-06-02T00:00:00Z"
    );
    let named = parse("CRON_TZ=Local 0 0 * * *", &ny).unwrap();
    assert_eq!(show(&fire_times(&named, start, 1)), "2024-06-02T04:00:00Z");
}
