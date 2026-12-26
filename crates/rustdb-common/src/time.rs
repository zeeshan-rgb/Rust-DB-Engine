//! Dates and times as text, in UTC.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds since 1970, by the computer's clock.
pub fn unix_now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

/// Milliseconds since 1970, by the computer's clock.
pub fn unix_millis() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_millis() as u64
}

/// Now, as `2026-12-25 14:03:07Z`.
pub fn utc_now() -> String {
    utc(unix_now())
}

/// Seconds since 1970 as a date and time, in the Gregorian calendar without leap seconds.
pub fn utc(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let (mut year, mut day) = (1970, days);
    while day >= 365 + u64::from(is_leap(year)) {
        day -= 365 + u64::from(is_leap(year));
        year += 1;
    }
    let mut month = 1;
    for length in month_lengths(year) {
        if day < length {
            break;
        }
        day -= length;
        month += 1;
    }
    format!(
        "{year:04}-{month:02}-{:02} {:02}:{:02}:{:02}Z",
        day + 1,
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// `30m`, `24h` or `7d`: at least a minute, at most ten years.
pub fn interval(text: &str) -> Option<Duration> {
    let (number, unit) = text.split_at_checked(text.len().checked_sub(1)?)?;
    let unit = match unit {
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return None,
    };
    let seconds = number.parse::<u64>().ok()?.checked_mul(unit)?;
    (60..=3650 * 24 * 60 * 60)
        .contains(&seconds)
        .then(|| Duration::from_secs(seconds))
}

/// A moment, in milliseconds since 1970: `2026-12-25 14:03:07Z`, or `+05:30` instead of
/// `Z`, the seconds and their fraction as one likes; or an age like `10m`, before `now`.
///
/// The zone must be there: the standard library does not know the computer's own.
pub fn moment(text: &str, now: u64) -> Option<u64> {
    if let Some(age) = interval(text) {
        return now.checked_sub(age.as_millis() as u64);
    }
    let text = text.trim();
    let number = |s: &str, digits: usize| -> Option<u64> {
        let good = s.len() == digits && s.bytes().all(|b| b.is_ascii_digit());
        good.then(|| s.parse().ok())?
    };
    let two = |s: &str, sign: char, most: u64| -> Option<(u64, u64)> {
        let (a, b) = s.split_once(sign)?;
        Some((number(a, 2)?, number(b, 2).filter(|&b| b <= most)?))
    };
    let (date, rest) = text.split_at_checked(10)?;
    let rest = rest.strip_prefix([' ', 'T'])?;
    let (clock, east) = if let Some(clock) = rest.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else {
        let at = rest.rfind(['+', '-'])?;
        let (hours, minutes) = two(&rest[at + 1..], ':', 59)?;
        if hours > 15 {
            return None;
        }
        let east = (hours * 60 + minutes) as i64 * 60_000;
        let west = rest[at..].starts_with('-');
        (&rest[..at], if west { -east } else { east })
    };
    let mut date = date.splitn(3, '-');
    let year = number(date.next()?, 4)?;
    let (month, day) = (number(date.next()?, 2)?, number(date.next()?, 2)?);
    let (minutes, seconds) = match clock.trim_end().get(5..) {
        Some("") => (clock.trim_end(), 0),
        Some(seconds) => {
            let (whole, part) = seconds.strip_prefix(':')?.split_at_checked(2)?;
            let part = match part.strip_prefix('.') {
                Some(part) if (1..=3).contains(&part.len()) => {
                    number(part, part.len())? * [100, 10, 1][part.len() - 1]
                }
                None if part.is_empty() => 0,
                _ => return None,
            };
            let whole = number(whole, 2).filter(|&s| s < 60)?;
            (clock.get(..5)?, whole * 1000 + part)
        }
        None => return None,
    };
    let (hour, minute) = two(minutes, ':', 59)?;
    if hour > 23 || year < 1970 || !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let days = |y: u64| y * 365 + y / 4 - y / 100 + y / 400;
    let lengths = month_lengths(year);
    if day > lengths[month as usize - 1] {
        return None;
    }
    let before: u64 = lengths[..month as usize - 1].iter().sum();
    let day = days(year - 1) - days(1969) + before + day - 1;
    let millis = ((day * 24 + hour) * 60 + minute) * 60_000 + seconds;
    u64::try_from(millis as i64 - east).ok()
}

fn is_leap(year: u64) -> bool {
    let every = |n: u64| year.is_multiple_of(n);
    (every(4) && !every(100)) || every(400)
}

fn month_lengths(year: u64) -> [u64; 12] {
    let february = 28 + u64::from(is_leap(year));
    [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        for (seconds, text) in [
            (0, "1970-01-01 00:00:00Z"),
            (951_782_399, "2000-02-28 23:59:59Z"),
            (951_782_400, "2000-02-29 00:00:00Z"),
            (978_307_199, "2000-12-31 23:59:59Z"),
            (1_709_251_200, "2024-03-01 00:00:00Z"),
            (4_107_542_400, "2100-03-01 00:00:00Z"),
        ] {
            assert_eq!(utc(seconds), text);
            assert_eq!(moment(text, 0), Some(seconds * 1000), "{text}");
        }
    }

    #[test]
    fn moments() {
        let day = 86_400_000;
        for (text, millis) in [
            ("1970-01-02 00:00Z", day),
            ("1970-01-02 05:30 +05:30", day),
            ("1970-01-01T22:15:00-01:45", day),
            ("1970-01-02 00:00:01.5Z", day + 1500),
            ("1970-01-02 00:00:01.25Z", day + 1250),
            ("1970-01-02 00:00:01.007Z", day + 1007),
            ("10m", 100 * day - 600_000),
            ("2d", 98 * day),
        ] {
            assert_eq!(moment(text, 100 * day), Some(millis), "{text}");
        }
        for text in [
            "",
            "Z",
            "1970-01-02 00:00",
            "1970-01-02",
            "1970-02-29 00:00Z",
            "2026-13-01 00:00Z",
            "2026-00-01 00:00Z",
            "2026-01-00 00:00Z",
            "2026-01-01 24:00Z",
            "2026-01-01 00:60Z",
            "2026-01-01 00:00:60Z",
            "2026-01-01 00:00:0Z",
            "2026-01-01 00:00:00.Z",
            "2026-01-01 00:00:00.1234Z",
            "2026-01-01 00:00+16:00",
            "2026-01-01 00:00+5",
            "1970-01-01 00:00+01:00",
            "1969-12-31 00:00Z",
            "101d",
            "\u{e4}\u{e4}\u{e4}\u{e4}\u{e4} 00:00Z",
            "2026-01-01 0\u{e4}:00Z",
        ] {
            assert_eq!(moment(text, 100 * day), None, "{text}");
        }
    }
}
