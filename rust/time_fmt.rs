//! Fast UTC ISO-8601 microsecond timestamp formatting and parsing.
//!
//! Matches Python's `datetime.now(timezone.utc).isoformat(timespec="microseconds")`:
//! `YYYY-MM-DDTHH:MM:SS.ffffff+00:00` (always 32 ASCII bytes).

use std::time::{SystemTime, UNIX_EPOCH};

/// Format Unix epoch microseconds into a 32-byte UTC ISO-8601 string.
///
/// Uses Howard Hinnant's civil-from-days algorithm (exact for years 0001..=9999).
/// Returns `None` if the year falls outside `1..=9999` (matches Python's `OverflowError`).
#[inline]
pub fn format_utc_us(total_us: i128) -> Option<String> {
    let secs = total_us.div_euclid(1_000_000);
    let us = total_us.rem_euclid(1_000_000) as u32;

    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400) as u32;

    let hour = sod / 3600;
    let rem = sod % 3600;
    let min = rem / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil_from_days: shift epoch from 1970-01-01 to 0000-03-01
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let mut y = (yoe as i128) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    if m <= 2 {
        y += 1;
    }

    if !(1..=9999).contains(&y) {
        return None;
    }
    let y = y as u32;

    let mut buf = [0u8; 32];
    buf[0] = b'0' + (y / 1000) as u8;
    buf[1] = b'0' + ((y / 100) % 10) as u8;
    buf[2] = b'0' + ((y / 10) % 10) as u8;
    buf[3] = b'0' + (y % 10) as u8;
    buf[4] = b'-';
    buf[5] = b'0' + (m / 10) as u8;
    buf[6] = b'0' + (m % 10) as u8;
    buf[7] = b'-';
    buf[8] = b'0' + (d / 10) as u8;
    buf[9] = b'0' + (d % 10) as u8;
    buf[10] = b'T';
    buf[11] = b'0' + (hour / 10) as u8;
    buf[12] = b'0' + (hour % 10) as u8;
    buf[13] = b':';
    buf[14] = b'0' + (min / 10) as u8;
    buf[15] = b'0' + (min % 10) as u8;
    buf[16] = b':';
    buf[17] = b'0' + (sec / 10) as u8;
    buf[18] = b'0' + (sec % 10) as u8;
    buf[19] = b'.';
    buf[20] = b'0' + (us / 100_000) as u8;
    buf[21] = b'0' + ((us / 10_000) % 10) as u8;
    buf[22] = b'0' + ((us / 1_000) % 10) as u8;
    buf[23] = b'0' + ((us / 100) % 10) as u8;
    buf[24] = b'0' + ((us / 10) % 10) as u8;
    buf[25] = b'0' + (us % 10) as u8;
    buf[26] = b'+';
    buf[27] = b'0';
    buf[28] = b'0';
    buf[29] = b':';
    buf[30] = b'0';
    buf[31] = b'0';

    // SAFETY: every byte in buf is valid ASCII.
    Some(unsafe { String::from_utf8_unchecked(buf.to_vec()) })
}

#[inline]
pub fn now_us() -> i128 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    dur.as_micros() as i128
}

#[inline]
pub fn now_iso() -> String {
    format_utc_us(now_us()).expect("current wall clock year within 1..=9999")
}

/// Parse a standard 32-byte UTC ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS.ffffff+00:00`)
/// into epoch microseconds. Returns `None` for non-standard formats.
pub fn parse_utc_us(s: &str) -> Option<i128> {
    let b = s.as_bytes();
    if b.len() != 32
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'.'
        || &b[26..32] != b"+00:00"
    {
        return None;
    }
    let parse_n = |slice: &[u8]| -> Option<i128> {
        let mut val: i128 = 0;
        for &c in slice {
            if !c.is_ascii_digit() {
                return None;
            }
            val = val * 10 + (c - b'0') as i128;
        }
        Some(val)
    };
    let mut y = parse_n(&b[0..4])?;
    let m = parse_n(&b[5..7])?;
    let d = parse_n(&b[8..10])?;
    let hour = parse_n(&b[11..13])?;
    let min = parse_n(&b[14..16])?;
    let sec = parse_n(&b[17..19])?;
    let us = parse_n(&b[20..26])?;

    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    // Howard Hinnant's days_from_civil
    if m <= 2 {
        y -= 1;
    }
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    let secs = days * 86_400 + hour * 3600 + min * 60 + sec;
    Some(secs * 1_000_000 + us)
}

/// Return a UTC ISO-8601 timestamp strictly greater than `previous`.
#[inline]
pub fn next_token(previous: &str, now_override: Option<&str>) -> String {
    let now = match now_override {
        Some(s) => s.to_owned(),
        None => now_iso(),
    };
    if now.as_str() > previous {
        return now;
    }
    if let Some(prev_us) = parse_utc_us(previous) {
        if let Some(bumped) = format_utc_us(prev_us + 1) {
            return bumped;
        }
    }
    // Fallback for unusual ISO formats (never happens in normal usage):
    now
}

#[inline]
pub fn cutoff_iso(older_than: f64) -> Option<String> {
    if !older_than.is_finite() {
        return None;
    }
    let delta_us = (older_than * 1_000_000.0).round() as i128;
    format_utc_us(now_us() - delta_us)
}

#[inline]
pub fn expiry_iso(ttl: f64) -> Option<String> {
    if !ttl.is_finite() {
        return None;
    }
    let delta_us = (ttl * 1_000_000.0).round() as i128;
    format_utc_us(now_us() + delta_us)
}
