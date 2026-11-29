//! UTC timestamps for review drafts: when a PR was opened and when it was reviewed.
//!
//! A forge reports a PR's creation time as RFC 3339 text. It is forge data, so it is
//! parsed strictly into Unix milliseconds, and anything malformed or out of range is
//! "unknown" (`0` / `None`) rather than a guess. The draft and the portal print those
//! milliseconds as `YYYY-MM-DD HH:MM UTC` plus an age rounded to the nearest hour.
//!
//! Small civil-calendar arithmetic (Howard Hinnant's `days_from_civil`) instead of a
//! date crate: this is all the fleet needs, and it is table-tested below.

/// A cheap length pre-filter, well above the longest real shape (35: nanoseconds
/// and an offset); the field checks below are what reject a malformed value.
const MAX_RFC3339_LEN: usize = 64;

const MS_PER_HOUR: u64 = 3_600_000;
const MS_PER_DAY: i64 = 86_400_000;

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The `(year, month, day)` of a day count since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// `n` ASCII digits at `s[at..]` as a number, or `None`.
fn digits(s: &[u8], at: usize, n: usize) -> Option<u32> {
    let part = s.get(at..at + n)?;
    part.iter().try_fold(0u32, |acc, b| {
        b.is_ascii_digit().then(|| acc * 10 + u32::from(b - b'0'))
    })
}

/// Parse an RFC 3339 timestamp to Unix milliseconds: `2026-11-20T14:03:05Z`, with
/// optional fractional seconds and a `Z` or `±HH:MM` offset (GitHub, Gitea and GitLab
/// all send this). Forge data, so it fails closed: any other shape, an impossible date,
/// or a time before 1970 is `None`. A leap second (`:60`) counts as `:59`.
pub fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() > MAX_RFC3339_LEN || b.len() < 20 {
        return None;
    }
    let year = i64::from(digits(b, 0, 4)?);
    let month = digits(b, 5, 2)?;
    let day = digits(b, 8, 2)?;
    let hour = digits(b, 11, 2)?;
    let min = digits(b, 14, 2)?;
    let sec = digits(b, 17, 2)?;
    if b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || min > 59
        || sec > 60
    {
        return None;
    }
    // Fractional seconds: keep milliseconds, ignore finer digits.
    let mut at = 19;
    let mut millis = 0u32;
    if b.get(at) == Some(&b'.') {
        let start = at + 1;
        let mut end = start;
        while b.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end == start || end - start > 9 {
            return None;
        }
        for (i, d) in b[start..end.min(start + 3)].iter().enumerate() {
            millis += u32::from(d - b'0') * 10u32.pow(2 - i as u32);
        }
        at = end;
    }
    let offset_min: i64 = match b.get(at)? {
        b'Z' | b'z' if at + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if at + 6 == b.len() && b[at + 3] == b':' => {
            let oh = digits(b, at + 1, 2)?;
            let om = digits(b, at + 4, 2)?;
            if oh > 23 || om > 59 {
                return None;
            }
            let o = i64::from(oh * 60 + om);
            if *sign == b'-' {
                -o
            } else {
                o
            }
        }
        _ => return None,
    };
    let secs = days_from_civil(year, month, day) * 86_400
        + i64::from(hour) * 3600
        + i64::from(min) * 60
        + i64::from(sec.min(59))
        - offset_min * 60;
    let ms = secs.checked_mul(1000)?.checked_add(i64::from(millis))?;
    u64::try_from(ms).ok()
}

/// `2026-11-20 14:03 UTC` for Unix milliseconds.
pub fn format_utc_minute(ms: u64) -> String {
    let ms = i64::try_from(ms).unwrap_or(i64::MAX);
    let days = ms.div_euclid(MS_PER_DAY);
    let (y, m, d) = civil_from_days(days);
    let in_day = ms.rem_euclid(MS_PER_DAY) / 60_000;
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        in_day / 60,
        in_day % 60
    )
}

/// How long from `from_ms` to `to_ms`, rounded to the nearest hour: `<1h`, `7h`,
/// `5d 3h`. `None` when either end is unknown (`0`) or `from_ms` is after `to_ms` (a
/// skewed clock or a hostile forge date), so the caller prints no age at all.
pub fn age_hours(from_ms: u64, to_ms: u64) -> Option<String> {
    if from_ms == 0 || to_ms == 0 || from_ms > to_ms {
        return None;
    }
    let hours = (to_ms - from_ms).saturating_add(MS_PER_HOUR / 2) / MS_PER_HOUR;
    Some(match hours {
        0 => "<1h".to_string(),
        h if h < 24 => format!("{h}h"),
        h => format!("{}d {}h", h / 24, h % 24),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// 2026-11-20T14:03:05Z in Unix milliseconds.
    const NOV20: u64 = 1_795_183_385_000;

    /// desc / input / expected milliseconds.
    #[rstest]
    #[case::positive_github_z("GitHub's shape", "2026-11-20T14:03:05Z", Some(NOV20))]
    #[case::positive_fraction("GitLab's millis", "2026-11-20T14:03:05.123Z", Some(NOV20 + 123))]
    #[case::positive_offset(
        "a +02:00 offset is earlier in UTC",
        "2026-11-20T16:03:05+02:00",
        Some(NOV20)
    )]
    #[case::positive_negative_offset("a -05:30 offset", "2026-11-20T08:33:05-05:30", Some(NOV20))]
    #[case::corner_nanoseconds_truncated("finer digits ignored", "2026-11-20T14:03:05.123456789Z", Some(NOV20 + 123))]
    #[case::corner_one_fraction_digit(".5 is 500 ms", "2026-11-20T14:03:05.5Z", Some(NOV20 + 500))]
    #[case::corner_lowercase_t_z("lowercase t and z", "2026-11-20t14:03:05z", Some(NOV20))]
    #[case::corner_leap_second(
        "leap second counts as :59",
        "2016-12-31T23:59:60Z",
        Some(1_483_228_799_000)
    )]
    #[case::corner_leap_day(
        "Feb 29 in a leap year",
        "2024-02-29T00:00:00Z",
        Some(1_709_164_800_000)
    )]
    #[case::boundary_epoch("the epoch", "1970-01-01T00:00:00Z", Some(0))]
    #[case::boundary_year_9999(
        "the last 4-digit year",
        "9999-12-31T23:59:59Z",
        Some(253_402_300_799_000)
    )]
    #[case::negative_empty("empty", "", None)]
    #[case::negative_date_only("a date without a time", "2026-11-20", None)]
    #[case::negative_no_zone("no zone is ambiguous", "2026-11-20T14:03:05", None)]
    #[case::negative_space_separator("a space instead of T", "2026-11-20 14:03:05Z", None)]
    #[case::negative_feb_29_non_leap("Feb 29 in 2026", "2026-02-29T00:00:00Z", None)]
    #[case::negative_month_13("month 13", "2026-13-01T00:00:00Z", None)]
    #[case::negative_hour_24("hour 24", "2026-11-20T24:00:00Z", None)]
    #[case::negative_offset_hours_24("offset +24:00", "2026-11-20T14:03:05+24:00", None)]
    #[case::negative_before_epoch("before 1970", "1969-12-31T23:59:59Z", None)]
    #[case::negative_empty_fraction("a dot with no digits", "2026-11-20T14:03:05.Z", None)]
    #[case::adversarial_trailing_text("text after the zone", "2026-11-20T14:03:05Zjunk", None)]
    #[case::adversarial_sign_in_field("a sign inside a field", "2026-+1-20T14:03:05Z", None)]
    #[case::adversarial_multibyte("non-ASCII digits", "２026-11-20T14:03:05Z", None)]
    #[case::adversarial_huge_fraction(
        "a fraction over 9 digits",
        "2026-11-20T14:03:05.1234567890Z",
        None
    )]
    #[case::adversarial_overlong("over the length cap", &format!("2026-11-20T14:03:05.{}Z", "1".repeat(80)), None)]
    fn parse_rfc3339_cases(#[case] desc: &str, #[case] input: &str, #[case] want: Option<u64>) {
        assert_eq!(parse_rfc3339_ms(input), want, "{desc}: {input:?}");
    }

    /// desc / milliseconds / expected text.
    #[rstest]
    #[case::positive_minute("a plain time", NOV20, "2026-11-20 14:03 UTC")]
    #[case::boundary_epoch("the epoch", 0, "1970-01-01 00:00 UTC")]
    #[case::corner_leap_day("Feb 29", 1_709_164_800_000, "2024-02-29 00:00 UTC")]
    #[case::corner_seconds_dropped("seconds are not rounded up", NOV20 + 54_999, "2026-11-20 14:03 UTC")]
    #[case::adversarial_u64_max("u64::MAX doesn't panic", u64::MAX, "292278994-08-17 07:12 UTC")]
    fn format_utc_minute_cases(#[case] desc: &str, #[case] ms: u64, #[case] want: &str) {
        assert_eq!(format_utc_minute(ms), want, "{desc}");
    }

    /// desc / from / to / expected age.
    #[rstest]
    #[case::positive_hours("7 hours", NOV20, NOV20 + 7 * MS_PER_HOUR, Some("7h"))]
    #[case::positive_days("5 days 3 hours", NOV20, NOV20 + (5 * 24 + 3) * MS_PER_HOUR, Some("5d 3h"))]
    #[case::boundary_under_half_hour("29 minutes rounds down", NOV20, NOV20 + 29 * 60_000, Some("<1h"))]
    #[case::boundary_half_hour("30 minutes rounds up", NOV20, NOV20 + 30 * 60_000, Some("1h"))]
    #[case::boundary_23h30("23h 30m rounds to a day", NOV20, NOV20 + 23 * MS_PER_HOUR + 30 * 60_000, Some("1d 0h"))]
    #[case::corner_same_instant("no time at all", NOV20, NOV20, Some("<1h"))]
    #[case::negative_unknown_from("unknown open time", 0, NOV20, None)]
    #[case::negative_unknown_to("unknown review time", NOV20, 0, None)]
    #[case::adversarial_future_open("a PR opened after its review", NOV20 + 1, NOV20, None)]
    #[case::adversarial_u64_span(
        "the widest span doesn't overflow",
        1,
        u64::MAX,
        Some("213503982334d 14h")
    )]
    fn age_hours_cases(
        #[case] desc: &str,
        #[case] from: u64,
        #[case] to: u64,
        #[case] want: Option<&str>,
    ) {
        assert_eq!(age_hours(from, to).as_deref(), want, "{desc}");
    }

    /// Every day of 1970..2100 round-trips through the civil conversions.
    #[test]
    fn boundary_civil_round_trip_every_day() {
        let end = days_from_civil(2100, 1, 1);
        for z in 0..end {
            let (y, m, d) = civil_from_days(z);
            assert!(d >= 1 && d <= days_in_month(y, m), "day {z}: {y}-{m}-{d}");
            assert_eq!(days_from_civil(y, m, d), z, "day {z}: {y}-{m}-{d}");
        }
    }
}
