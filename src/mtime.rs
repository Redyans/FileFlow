//! Cloud listings report RFC 3339 timestamps. Keep the advertised precision
//! alongside UTC time so a seconds-only backend can round-trip a local file.
use std::time::Duration;

fn number(s: &[u8]) -> Option<u32> {
    let mut n = 0;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n * 10 + u32::from(b - b'0');
    }
    Some(n)
}

/// Returns the offset from the Unix epoch and the resolution in nanoseconds.
pub(crate) fn rfc3339(s: &str) -> Option<(Duration, u32)> {
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let y = number(&b[..4])?;
    let m = number(&b[5..7])?;
    let d = number(&b[8..10])?;
    let hh = number(&b[11..13])?;
    let mm = number(&b[14..16])?;
    let ss = number(&b[17..19])?;
    if y == 0 || !(1..=12).contains(&m) || hh > 23 || mm > 59 || ss > 59 {
        return None;
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let month_days = [
        31,
        28 + u32::from(leap),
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
    let month = m as usize - 1;
    if !(1..=month_days[month]).contains(&d) {
        return None;
    }
    let mut zone = &b[19..];
    let mut resolution = 1_000_000_000;
    let mut nanos = 0;
    if let Some(fraction) = zone.strip_prefix(b".") {
        let digits = fraction.iter().position(|b| !b.is_ascii_digit())?;
        if !(1..=9).contains(&digits) {
            return None;
        }
        resolution = 10u32.pow(9 - digits as u32);
        nanos = number(&fraction[..digits])? * resolution;
        zone = &fraction[digits..];
    }
    let offset = match zone {
        b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let h = number(&zone[1..3])?;
            let min = number(&zone[4..6])?;
            if h > 23 || min > 59 {
                return None;
            }
            let seconds = i64::from(h * 3600 + min * 60);
            if *sign == b'-' {
                -seconds
            } else {
                seconds
            }
        }
        _ => return None,
    };
    // Count completed calendar years, then days within this year.
    let years = |n: u32| i64::from(n * 365 + n / 4 - n / 100 + n / 400);
    let days =
        years(y - 1) - years(1969) + i64::from(month_days[..month].iter().sum::<u32>() + d - 1);
    let seconds = days * 86_400 + i64::from(hh * 3600 + mm * 60 + ss) - offset;
    Some((Duration::new(seconds.try_into().ok()?, nanos), resolution))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_preserve_precision_and_normalize_offsets() {
        assert_eq!(
            rfc3339("2023-11-15T06:13:20.123+08:00"),
            Some((Duration::new(1_700_000_000, 123_000_000), 1_000_000))
        );
        assert_eq!(
            rfc3339("2024-02-29T20:00:00.000000001-04:00"),
            rfc3339("2024-03-01T00:00:00.000000001Z")
        );
        assert_eq!(
            rfc3339("1969-12-31T23:00:00-01:00"),
            Some((Duration::ZERO, 1_000_000_000))
        );
        for invalid in [
            "1969-12-31T23:59:59Z",
            "2023-02-29T00:00:00Z",
            "2100-02-29T00:00:00Z",
            "2023-11-15T06:13:20",
            "2023-11-15T06:13:20+24:00",
            "2023-11-15T06:13:20.1234567890Z",
            "2023-11-15T06:13:20.Z",
            "2023-11-15T06:13:20+09:70",
            "2023-11-15T06:13:20Zx",
        ] {
            assert_eq!(rfc3339(invalid), None, "{invalid}");
        }
    }
}
