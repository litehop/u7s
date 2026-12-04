/// Convert a Unix timestamp (seconds since epoch, may be negative for pre-1970 dates) to an
/// RFC3339 string (`YYYY-MM-DDThh:mm:ssZ`). Uses only `std::time` — no chrono dependency.
///
/// The Kubernetes `metav1.Time`/`MicroTime` wire format allows any date from
/// `0001-01-01T00:00:00Z` onward (see proto comment), which is a negative Unix timestamp.
/// Must use `div_euclid`/`rem_euclid` rather than `/`/`%` — those truncate toward zero and
/// produce the wrong calendar day for negative `secs` (e.g. -1 would wrongly land on
/// 1970-01-01 instead of 1969-12-31).
pub fn secs_to_rfc3339(secs: i64) -> String {
    let secs_of_day = secs.rem_euclid(86400);
    let s = secs_of_day % 60;
    let m = (secs_of_day / 60) % 60;
    let h = (secs_of_day / 3600) % 24;
    let days = secs.div_euclid(86400); // days since 1970-01-01, may be negative

    let (year, month, day) = days_to_ymd(days);

    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

fn days_to_ymd(days: i64) -> (i64, i64, i64) {
    // Shift epoch from 1970-01-01 to 0000-03-01 so that the leap day (Feb 29)
    // falls at the end of each year in the shifted representation, eliminating
    // off-by-one errors when the leap year is not the first year of a 4-year block.
    // Algorithm: Howard Hinnant's civil_from_days (public domain).
    //
    // Days from 0000-03-01 proleptic Gregorian to 1970-01-01:
    //   = 719468
    let z = days + 719468;
    // `era` uses floor division (not `/`, which truncates toward zero) so dates before
    // 0000-03-01 proleptic Gregorian still resolve to the correct 400-year block. Not
    // reachable via the Kubernetes Time/MicroTime wire format (min year is 0001), but
    // keeping the canonical algorithm's negative-z branch avoids a silent trap door.
    let era = if z >= 0 {
        z / 146097
    } else {
        (z - 146096) / 146097
    };
    let doe = z - era * 146097; // day of era [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // year of era [0, 399]
    let y = yoe + era * 400; // year in proleptic calendar (March-based)
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year [0, 365]
    let mp = (5 * doy + 2) / 153; // month of year [0, 11] (March=0 .. February=11)
    let day = doy - (153 * mp + 2) / 5 + 1; // day of month [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // convert to Jan=1..Dec=12
    let year = if month <= 2 { y + 1 } else { y }; // adjust year for Jan/Feb
    (year, month, day)
}
