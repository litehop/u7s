use super::schedule::{parse, Schedule};
use jiff::Timestamp;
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
        let s = match (parse(spec), want) {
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
