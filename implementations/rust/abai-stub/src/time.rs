//! Wall-clock time as text, without a calendar library.

use std::time::{SystemTime, UNIX_EPOCH};

/// The civil date of a day counted from 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Milliseconds since the Unix epoch as RFC 3339 in UTC, such as
/// `2026-11-12T08:30:00.125Z`.
pub fn rfc3339(epoch_ms: u64) -> String {
    let seconds = epoch_ms / 1000;
    let (year, month, day) = civil((seconds / 86_400) as i64);
    let of_day = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60,
        epoch_ms % 1000
    )
}

/// The day counted from 1970-01-01 of a civil date (Howard Hinnant's
/// `days_from_civil`), the inverse of [`civil`].
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted_month = i64::from((month + 9) % 12);
    let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The days in a month of a year.
fn month_days(year: u32, month: u32) -> u32 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The milliseconds since the Unix epoch of an RFC 3339 UTC time as this
/// module writes it and as JavaScript's `toISOString` does:
/// `2026-11-30T12:00:00Z` or `2026-11-30T12:00:00.123Z`. None for any other text.
pub fn parse_rfc3339_utc_ms(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[bytes.len() - 1] != b'Z' {
        return None;
    }
    let number = |from: usize, to: usize| -> Option<u32> {
        let digits = bytes.get(from..to)?;
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(digits.iter().fold(0, |n, d| n * 10 + u32::from(d - b'0')))
    };
    let marks = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')];
    if !marks.iter().all(|&(at, mark)| bytes[at] == mark) {
        return None;
    }
    let year = number(0, 4)?;
    let month = number(5, 7)?;
    let day = number(8, 10)?;
    let hour = number(11, 13)?;
    let minute = number(14, 16)?;
    let second = number(17, 19)?;
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > month_days(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let fraction = &bytes[19..bytes.len() - 1];
    let millis = match fraction.split_first() {
        None => 0,
        Some((b'.', digits))
            if (1..=9).contains(&digits.len()) && digits.iter().all(u8::is_ascii_digit) =>
        {
            (0..3).fold(0, |n, i| {
                n * 10 + digits.get(i).map_or(0, |d| u64::from(d - b'0'))
            })
        }
        Some(_) => return None,
    };
    let days = days_from_civil(i64::from(year), month, day) as u64;
    let seconds =
        days * 86_400 + u64::from(hour) * 3_600 + u64::from(minute) * 60 + u64::from(second);
    Some(seconds * 1_000 + millis)
}

/// Now, in milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_instants() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(rfc3339(1_794_472_200_125), "2026-11-12T08:30:00.125Z");
        assert_eq!(rfc3339(4_102_444_799_999), "2099-12-31T23:59:59.999Z");
    }

    /// Days from 1970-01-01 to a date, counted year by year and month by month.
    fn days_counted(year: u32, month: u32, day: u32) -> u64 {
        let leap =
            |y: u32| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
        let mut days = 0u64;
        for y in 1970..year {
            days += if leap(y) { 366 } else { 365 };
        }
        let lengths = [
            31,
            if leap(year) { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        for length in &lengths[..(month - 1) as usize] {
            days += length;
        }
        days + u64::from(day - 1)
    }

    #[test]
    fn parsed_instants() {
        assert_eq!(parse_rfc3339_utc_ms("1970-01-01T00:00:00Z"), Some(0));
        let noon = days_counted(2026, 11, 30) * 86_400_000 + 12 * 3_600_000;
        assert_eq!(noon, 1_796_040_000_000);
        assert_eq!(rfc3339(noon), "2026-11-30T12:00:00.000Z");
        assert_eq!(parse_rfc3339_utc_ms("2026-11-30T12:00:00Z"), Some(noon));
        assert_eq!(
            parse_rfc3339_utc_ms("2026-11-30T12:00:00.5Z"),
            Some(noon + 500)
        );
        assert_eq!(
            parse_rfc3339_utc_ms("2026-11-30T12:00:00.123456Z"),
            Some(noon + 123)
        );
        assert_eq!(
            parse_rfc3339_utc_ms("2026-11-30T12:00:00.123456789Z"),
            Some(noon + 123)
        );
        assert_eq!(
            parse_rfc3339_utc_ms("2024-02-29T00:00:00Z"),
            Some(days_counted(2024, 2, 29) * 86_400_000)
        );
    }

    #[test]
    fn other_text_is_not_a_time() {
        for bad in [
            "2023-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-00-01T00:00:00Z",
            "2026-01-32T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-01-00T00:00:00Z",
            "2026-11-30T24:00:00Z",
            "2026-11-30T12:60:00Z",
            "2026-11-30T12:00:60Z",
            "1969-12-31T23:59:59Z",
            "2026-11-30 12:00:00Z",
            "2026-11-30T12:00:00+00:00",
            "2026-11-30T12:00:00",
            "2026-11-30t12:00:00z",
            "2026-11-30T12:00:00.Z",
            "2026-11-30T12:00:00.1234567890Z",
            "2026-11-30T12:00:00.12aZ",
            " 2026-11-30T12:00:00Z",
            "+026-11-30T12:00:00Z",
            "",
        ] {
            assert_eq!(parse_rfc3339_utc_ms(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_formatter_round_trips() {
        for ms in [0, 951_782_400_000, 1_794_472_200_125, 4_102_444_799_999] {
            assert_eq!(parse_rfc3339_utc_ms(&rfc3339(ms)), Some(ms), "{ms}");
        }
    }
}
