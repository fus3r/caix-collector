use crate::json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const APPLE_EPOCH: f64 = 978_307_200.0;

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

fn digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(bytes.iter().fold(0, |n, digit| n * 10 + (digit - b'0') as i64))
}

pub fn date(bytes: &[u8]) -> Option<f64> {
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = digits(&bytes[..4])?;
    let month = digits(&bytes[5..7])?;
    let day = digits(&bytes[8..10])?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        4 | 6 | 9 | 11 => 30,
        2 => 28 + i64::from(leap),
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return None,
    };
    if year == 0 || day == 0 || day > days {
        return None;
    }
    // Gregorian civil date to days since the Unix epoch.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yo = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let days = era * 146097 + yo * 365 + yo / 4 - yo / 100 + (153 * m + 2) / 5 + day - 1 - 719468;
    Some((days * 86400) as f64)
}

pub fn parse_iso(raw: &[u8]) -> Option<f64> {
    let day = date(raw.get(..10)?)?;
    if !matches!(raw.get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let clock = raw.get(11..)?;
    let zone_index = clock.iter().position(|c| matches!(c, b'Z' | b'z' | b'+' | b'-'))?;
    let (clock, zone) = clock.split_at(zone_index);
    let (whole, fraction) = match clock.iter().position(|c| matches!(c, b'.' | b',')) {
        Some(index) => {
            let frac = &clock[index + 1..];
            if frac.is_empty() || !frac.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let frac = &frac[..frac.len().min(6)];
            (&clock[..index], digits(frac)? as f64 / 10f64.powi(frac.len() as i32))
        }
        None => (clock, 0.0),
    };
    fn clock_seconds(bytes: &[u8]) -> Option<i64> {
        let h = digits(bytes.get(..2)?)?;
        let (m, s) = match bytes.len() {
            2 => (0, 0),
            4 => (digits(&bytes[2..4])?, 0),
            5 if bytes[2] == b':' => (digits(&bytes[3..5])?, 0),
            6 => (digits(&bytes[2..4])?, digits(&bytes[4..6])?),
            8 if bytes[2] == b':' && bytes[5] == b':' => (digits(&bytes[3..5])?, digits(&bytes[6..8])?),
            _ => return None,
        };
        (h < 24 && m < 60 && s < 60).then_some(h * 3600 + m * 60 + s)
    }
    let offset = match zone {
        b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), rest @ ..] => clock_seconds(rest)? * if *sign == b'-' { -1 } else { 1 },
        _ => return None,
    };
    let at = day + (clock_seconds(whole)? - offset) as f64 + fraction;
    (-62_135_596_800.0..253_402_300_800.0).contains(&at).then_some(at)
}

pub fn parse_reset(raw: &str) -> Option<f64> {
    parse_iso(raw.as_bytes()).or_else(|| numeric_date(raw.parse().ok()?, 0.0))
}

fn numeric_date(value: f64, epoch: f64) -> Option<f64> {
    let at = if epoch == 0.0 && value > 1e12 { value / 1000.0 } else { value + epoch };
    (at > 0.0 && at < 253_402_300_799.0).then_some(at)
}

pub(crate) fn timestamp(value: Value<'_>, epoch: f64) -> Option<f64> {
    if let Some(bytes) = value.bytes() {
        parse_iso(bytes)
    } else {
        numeric_date(value.number()?, epoch)
    }
}

fn microseconds(at: f64) -> i64 {
    let seconds = at.floor();
    seconds as i64 * 1_000_000 + ((at - seconds) * 1e6).round_ties_even() as i64
}

pub(crate) fn journal_time(at: f64) -> f64 {
    let micros = microseconds(at);
    micros.div_euclid(1_000_000) as f64 + micros.rem_euclid(1_000_000) as f64 / 1e6
}

pub fn iso(at: f64) -> String {
    let micros = microseconds(at);
    let seconds = micros.div_euclid(1_000_000);
    let subsecond = micros.rem_euclid(1_000_000);
    let z = seconds.div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let tod = seconds.rem_euclid(86400);
    let (h, m, s) = (tod / 3600, tod / 60 % 60, tod % 60);
    let mut stamp = format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}");
    if subsecond != 0 {
        use std::fmt::Write;
        write!(stamp, ".{subsecond:06}").unwrap();
    }
    stamp.push('Z');
    stamp
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utc_offsets_fractional_seconds_and_leap_day() {
        let stamp = parse_iso(b"2024-03-01T00:04:05.1234567+01:00").unwrap();
        assert_eq!(iso(stamp), "2024-02-29T23:04:05.123456Z");
        assert!(date(b"2023-02-29").is_none());
        assert!(date(b"2024-2-29").is_none());
        assert_eq!(iso(0.0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(-0.5), "1969-12-31T23:59:59.500000Z");
    }
}
