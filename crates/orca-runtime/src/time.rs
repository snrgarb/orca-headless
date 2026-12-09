//! UTC timestamps for `orca-runtime.json`.

use std::time::{SystemTime, UNIX_EPOCH};

/// The current time as `2026-12-09T02:01:03.123Z`.
pub fn now_iso8601() -> String {
    let (seconds, millis) = now_parts();
    format_iso8601(seconds, millis)
}

/// The current time as milliseconds since the Unix epoch (0 before 1970).
pub fn now_millis() -> i64 {
    let (seconds, millis) = now_parts();
    seconds
        .saturating_mul(1_000)
        .saturating_add(i64::from(millis))
}

/// Format an epoch-millisecond instant as `2026-12-09T02:01:03.123Z`.
pub fn iso8601_from_millis(millis: i64) -> String {
    format_iso8601(millis.div_euclid(1_000), millis.rem_euclid(1_000) as u32)
}

fn now_parts() -> (i64, u32) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration.as_secs() as i64, duration.subsec_millis()),
        // A clock before 1970 is not a reason to panic at startup.
        Err(_) => (0, 0),
    }
}

fn format_iso8601(seconds: i64, millis: u32) -> String {
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to a calendar date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = (shifted - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_and_known_instants() {
        assert_eq!(format_iso8601(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_iso8601(1_700_000_000, 123),
            "2023-11-14T22:13:20.123Z"
        );
    }

    #[test]
    fn now_has_the_expected_shape() {
        let now = now_iso8601();
        assert_eq!(now.len(), 24, "{now}");
        assert!(now.ends_with('Z'));
        assert_eq!(&now[4..5], "-");
        assert_eq!(&now[10..11], "T");
    }
}
