//! UTC instant helpers that reproduce the exact text formats this crate
//! persisted while it used `chrono` 0.4.45, implemented on `jiff`.
//!
//! RUSTSEC-2026-0543 marks `chrono` unmaintained. Gloss replaces it with
//! `jiff`, but timestamps already live in SQLite rows, receipts and JSON
//! payloads, so every formatter here is byte-identical to the chrono call it
//! replaces (see the golden vectors in the tests and in
//! `validation/chrono_compat_oracle`). Parsers accept both the historical
//! chrono spellings and jiff's own.
//!
//! Keep this file identical across crates; `validate_patched_crates.py`
//! checks every copy against the canonical one.

// Shared verbatim by several crates; each uses a different subset.
#![allow(dead_code)]

use std::fmt::Write as _;

pub use jiff::{SignedDuration, Timestamp};

/// `chrono::Utc::now()`.
pub fn now() -> Timestamp {
    Timestamp::now()
}

/// `DateTime<Utc>::to_rfc3339()`: `+00:00` offset, fraction printed with
/// 0, 3, 6 or 9 digits (chrono `SecondsFormat::AutoSi`).
pub fn to_rfc3339(ts: Timestamp) -> String {
    rfc3339(ts, "+00:00")
}

/// chrono's serde text for `DateTime<Utc>`: identical to [`to_rfc3339`] except
/// the offset is written as `Z` (chrono `write_rfc3339(.., use_z = true)`).
pub fn to_rfc3339_z(ts: Timestamp) -> String {
    rfc3339(ts, "Z")
}

fn rfc3339(ts: Timestamp, offset: &str) -> String {
    let mut out = ymd_hms(ts, 'T');
    push_auto_si_fraction(&mut out, civil_nanos(ts));
    out.push_str(offset);
    out
}

/// `chrono::Utc::now().to_rfc3339()`.
pub fn now_rfc3339() -> String {
    to_rfc3339(now())
}

/// `DateTime<Utc>::format("%Y-%m-%d %H:%M:%S%.6f")`.
pub fn to_sql_micros(ts: Timestamp) -> String {
    let mut out = ymd_hms(ts, ' ');
    let _ = write!(out, ".{:06}", civil_nanos(ts) / 1_000);
    out
}

/// `DateTime<Utc>::format("%Y-%m-%d %H:%M:%S")`.
pub fn to_sql_seconds(ts: Timestamp) -> String {
    ymd_hms(ts, ' ')
}

/// Error from the chrono-compatible parsers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError(&'static str);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ParseError {}

/// `DateTime::parse_from_rfc3339(s)` converted to UTC — a port of chrono
/// 0.4.45 `format::parse::parse_rfc3339`:
/// `YYYY-MM-DD(T|t| )HH:MM:SS[.f+](Z|z|(+|-|U+2212)HH:MM)`, fraction digits
/// past nine ignored, second 60 accepted as a leap second, offset hours
/// 00-23 (chrono rejects 24+ via `FixedOffset::east_opt`).
pub fn parse_rfc3339(s: &str) -> Result<Timestamp, ParseError> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return Err(ParseError("premature end of input"));
    }
    let (date, nanos, rest) = date_time_prefix(s, b"Tt ")?;
    let offset = offset_seconds(rest)?;
    let local = civil_to_timestamp(date, nanos)?;
    local
        .checked_sub(SignedDuration::from_secs(i64::from(offset)))
        .map_err(|_| ParseError("input is out of range"))
}

/// `NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")` read as UTC.
/// Like chrono's strftime parser: numeric fields accept 1-N digits after
/// optional leading whitespace; the fraction (`.` + 1-9 digits, further
/// digits ignored) is optional; nothing may follow.
pub fn parse_sql_naive(s: &str) -> Option<Timestamp> {
    parse_sql_naive_with(s, FractionRule::Any)
}

/// Which fractional-second shapes a naive SQL format accepts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FractionRule {
    /// `%S` with no fraction item: no `.` allowed.
    None,
    /// `%.f`: optional `.` plus 1-9 digits (more digits are skipped).
    Any,
    /// `%.3f` / `%.6f` / `%.9f`: optional `.` plus exactly N digits.
    Exactly(usize),
}

/// `NaiveDateTime::parse_from_str(s, fmt)` for the `%Y-%m-%d %H:%M:%S` family.
pub fn parse_sql_naive_with(s: &str, rule: FractionRule) -> Option<Timestamp> {
    let (fields, rest) = strftime_fields(s)?;
    let (nanos, rest) = match (rest.strip_prefix('.'), rule) {
        (None, _) => (0, rest),
        (Some(_), FractionRule::None) => return None,
        (Some(f), FractionRule::Any) => fraction(f, 1, 9, true)?,
        (Some(f), FractionRule::Exactly(n)) => fraction(f, n, n, false)?,
    };
    if !rest.is_empty() {
        return None;
    }
    let (y, mo, d, h, mi, sec) = fields;
    let (sec, leap) = if sec == 60 {
        (59, 1_000_000_000u32)
    } else {
        (sec, 0)
    };
    let date = jiff::civil::Date::new(y, mo, d).ok()?;
    let time = jiff::civil::Time::new(h, mi, sec, 0).ok()?;
    civil_to_timestamp(date.to_datetime(time), nanos + leap).ok()
}

fn date_time_prefix<'a>(
    s: &'a str,
    seps: &[u8],
) -> Result<(jiff::civil::DateTime, u32, &'a str), ParseError> {
    let b = s.as_bytes();
    let digit = |i: usize| -> Result<i16, ParseError> {
        b.get(i)
            .filter(|c| c.is_ascii_digit())
            .map(|c| i16::from(c - b'0'))
            .ok_or(ParseError("input contains invalid characters"))
    };
    let year = digit(0)? * 1000 + digit(1)? * 100 + digit(2)? * 10 + digit(3)?;
    let sep = |i: usize, c: u8| {
        if b.get(i) == Some(&c) {
            Ok(())
        } else {
            Err(ParseError("input contains invalid characters"))
        }
    };
    sep(4, b'-')?;
    let month = digit(5)? * 10 + digit(6)?;
    sep(7, b'-')?;
    let day = digit(8)? * 10 + digit(9)?;
    if !b.get(10).is_some_and(|c| seps.contains(c)) {
        return Err(ParseError("input contains invalid characters"));
    }
    let hour = digit(11)? * 10 + digit(12)?;
    sep(13, b':')?;
    let minute = digit(14)? * 10 + digit(15)?;
    sep(16, b':')?;
    let second = digit(17)? * 10 + digit(18)?;
    let (second, leap) = if second == 60 {
        (59, 1_000_000_000)
    } else {
        (second, 0)
    };
    let date = jiff::civil::Date::new(year, month as i8, day as i8)
        .map_err(|_| ParseError("input is out of range"))?;
    let time = jiff::civil::Time::new(hour as i8, minute as i8, second as i8, 0)
        .map_err(|_| ParseError("input is out of range"))?;
    let (nanos, rest) = match s[19..].strip_prefix('.') {
        Some(f) => {
            fraction(f, 1, 9, true).ok_or(ParseError("input contains invalid characters"))?
        }
        None => (0, &s[19..]),
    };
    Ok((date.to_datetime(time), nanos + leap, rest))
}

/// chrono `scan::nanosecond` (`skip_excess = true`) / `nanosecond_fixed`.
fn fraction(s: &str, min: usize, max: usize, skip_excess: bool) -> Option<(u32, &str)> {
    let n = s.bytes().take(max).take_while(u8::is_ascii_digit).count();
    if n < min {
        return None;
    }
    let mut value: u32 = s[..n].parse().ok()?;
    for _ in n..9 {
        value *= 10;
    }
    let rest = if skip_excess {
        s[n..].trim_start_matches(|c: char| c.is_ascii_digit())
    } else {
        &s[n..]
    };
    Some((value, rest))
}

/// chrono `scan::timezone_offset(s, colon, allow_zulu = true,
/// allow_missing_minutes = false, allow_tz_minus_sign = true)`, then
/// `FixedOffset::east_opt` (|offset| < 24h). Returns seconds east of UTC.
fn offset_seconds(s: &str) -> Result<i32, ParseError> {
    let invalid = ParseError("input contains invalid characters");
    let (negative, rest) = match s.chars().next() {
        Some('Z' | 'z') if s.len() == 1 => return Ok(0),
        Some('Z' | 'z') => return Err(ParseError("trailing input")),
        Some('+') => (false, &s[1..]),
        Some('-') => (true, &s[1..]),
        Some('\u{2212}') => (true, &s['\u{2212}'.len_utf8()..]),
        Some(_) => return Err(invalid),
        None => return Err(ParseError("premature end of input")),
    };
    let b = rest.as_bytes();
    if b.len() < 5 {
        return Err(ParseError("premature end of input"));
    }
    if !(b[0].is_ascii_digit() && b[1].is_ascii_digit()) || b[2] != b':' {
        return Err(invalid);
    }
    let hours = i32::from((b[0] - b'0') * 10 + (b[1] - b'0'));
    let minutes = match (b[3], b[4]) {
        (m1 @ b'0'..=b'5', m2 @ b'0'..=b'9') => i32::from((m1 - b'0') * 10 + (m2 - b'0')),
        (b'6'..=b'9', b'0'..=b'9') => return Err(ParseError("input is out of range")),
        _ => return Err(invalid),
    };
    if b.len() > 5 {
        return Err(ParseError("trailing input"));
    }
    let seconds = hours * 3600 + minutes * 60;
    if seconds >= 86_400 {
        return Err(ParseError("input is out of range"));
    }
    Ok(if negative { -seconds } else { seconds })
}

type Fields = (i16, i8, i8, i8, i8, i8);

/// ASCII whitespace that chrono's strftime parser skips before numeric fields.
const WS: [char; 6] = [' ', '\t', '\n', '\r', '\u{b}', '\u{c}'];

/// `%Y-%m-%d %H:%M:%S` with chrono strftime numeric rules: each field may be
/// preceded by whitespace and has 1..=width digits (`%Y` allows a sign and
/// up to 4+ digits; here years outside 0..=9999 are rejected as jiff's range).
fn strftime_fields(s: &str) -> Option<(Fields, &str)> {
    fn num(s: &str, max: usize) -> Option<(i64, &str)> {
        let s = s.trim_start_matches(WS);
        let n = s.bytes().take(max).take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        Some((s[..n].parse().ok()?, &s[n..]))
    }
    fn lit(s: &str, c: char) -> Option<&str> {
        s.strip_prefix(c)
    }
    // %Y: optional sign; unsigned takes up to 4 digits (5 digits fails on the
    // following '-'), signed takes any count (chrono `Item::Numeric(Year)`).
    let s0 = s.trim_start_matches(WS);
    let (y, s) = match s0.as_bytes().first() {
        Some(b'+') | Some(b'-') => {
            let negative = s0.starts_with('-');
            let digits = s0[1..].bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            let v: i64 = s0[1..1 + digits].parse().ok()?;
            (if negative { -v } else { v }, &s0[1 + digits..])
        }
        _ => num(s0, 4)?,
    };
    if !(-9999..=9999).contains(&y) {
        return None;
    }
    let s = lit(s, '-')?;
    let (mo, s) = num(s, 2)?;
    let s = lit(s, '-')?;
    let (d, s) = num(s, 2)?;
    // A space in the format matches any amount of whitespace (including none).
    let s = s.trim_start_matches(WS);
    let (h, s) = num(s, 2)?;
    let s = lit(s, ':')?;
    let (mi, s) = num(s, 2)?;
    let s = lit(s, ':')?;
    let (sec, s) = num(s, 2)?;
    if mo > 12 || d > 31 || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    Some((
        (y as i16, mo as i8, d as i8, h as i8, mi as i8, sec as i8),
        s,
    ))
}

fn civil_to_timestamp(dt: jiff::civil::DateTime, nanos: u32) -> Result<Timestamp, ParseError> {
    let base = jiff::tz::Offset::UTC
        .to_timestamp(dt)
        .map_err(|_| ParseError("input is out of range"))?;
    base.checked_add(SignedDuration::new(0, nanos as i32))
        .map_err(|_| ParseError("input is out of range"))
}

/// `Utc.timestamp_opt(secs, nanos).single()`.
pub fn from_unix(secs: i64, nanos: u32) -> Option<Timestamp> {
    i32::try_from(nanos)
        .ok()
        .and_then(|nanos| Timestamp::new(secs, nanos).ok())
}

/// `DateTime<Utc>::timestamp()`: whole seconds, floored. jiff's
/// `as_second()` truncates toward zero, which differs before 1970.
pub fn unix_seconds(ts: Timestamp) -> i64 {
    let secs = ts.as_second();
    if ts.subsec_nanosecond() < 0 {
        secs - 1
    } else {
        secs
    }
}

/// `chrono::Duration::from_std(d)` saturating like chrono's `unwrap_or` callers.
pub fn duration_from_std(d: std::time::Duration) -> Option<SignedDuration> {
    SignedDuration::try_from(d).ok()
}

/// `a.signed_duration_since(b)`.
pub fn since(a: Timestamp, b: Timestamp) -> SignedDuration {
    a.duration_since(b)
}

/// `ts + chrono::Duration` / `ts - chrono::Duration`, saturating on overflow
/// instead of panicking (chrono panics).
pub fn checked_add(ts: Timestamp, d: SignedDuration) -> Option<Timestamp> {
    ts.checked_add(d).ok()
}

/// Fraction of the civil second, always 0..1e9. `Timestamp::subsec_nanosecond`
/// is signed relative to the epoch (negative before 1970), so it must not be
/// used for display; chrono's fraction is the civil one.
fn civil_nanos(ts: Timestamp) -> i32 {
    jiff::tz::Offset::UTC.to_datetime(ts).subsec_nanosecond()
}

fn ymd_hms(ts: Timestamp, sep: char) -> String {
    let dt = jiff::tz::Offset::UTC.to_datetime(ts);
    let mut out = String::with_capacity(32);
    let year = dt.year();
    if (0..=9999).contains(&year) {
        let _ = write!(out, "{year:04}");
    } else {
        let _ = write!(out, "{year:+05}");
    }
    let _ = write!(
        out,
        "-{:02}-{:02}{sep}{:02}:{:02}:{:02}",
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    );
    out
}

fn push_auto_si_fraction(out: &mut String, nano: i32) {
    if nano == 0 {
    } else if nano % 1_000_000 == 0 {
        let _ = write!(out, ".{:03}", nano / 1_000_000);
    } else if nano % 1_000 == 0 {
        let _ = write!(out, ".{:06}", nano / 1_000);
    } else {
        let _ = write!(out, ".{nano:09}");
    }
}

/// Serde adapter matching chrono's `DateTime<Utc>` (de)serialization:
/// serializes as chrono's serde text ([`to_rfc3339_z`]), deserializes any
/// RFC 3339 instant.
/// Use as `#[serde(with = "crate::time_compat::serde_rfc3339")]`.
pub mod serde_rfc3339 {
    use super::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(ts: &Timestamp, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::to_rfc3339_z(*ts))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Timestamp, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        super::parse_rfc3339(&text).map_err(serde::de::Error::custom)
    }

    /// `Option<DateTime<Utc>>` counterpart.
    pub mod option {
        use super::Timestamp;
        use serde::{Deserialize, Deserializer, Serializer};

        pub fn serialize<S: Serializer>(ts: &Option<Timestamp>, s: S) -> Result<S::Ok, S::Error> {
            match ts {
                Some(ts) => s.serialize_some(&super::super::to_rfc3339_z(*ts)),
                None => s.serialize_none(),
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Timestamp>, D::Error> {
            let text = <Option<std::borrow::Cow<'de, str>>>::deserialize(d)?;
            text.map(|text| super::super::parse_rfc3339(&text).map_err(serde::de::Error::custom))
                .transpose()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Golden vectors captured from chrono 0.4.45 by
    // validation/chrono_compat_oracle (to_rfc3339 output).
    const RFC3339: &[(i64, i32, &str)] = &[
        (0, 0, "1970-01-01T00:00:00+00:00"),
        (1_797_206_400, 0, "2026-12-14T00:00:00+00:00"),
        (1_797_206_400, 120_000_000, "2026-12-14T00:00:00.120+00:00"),
        (
            1_797_206_400,
            123_456_000,
            "2026-12-14T00:00:00.123456+00:00",
        ),
        (
            1_797_206_400,
            123_456_789,
            "2026-12-14T00:00:00.123456789+00:00",
        ),
        (1_797_206_400, 1, "2026-12-14T00:00:00.000000001+00:00"),
        (1_797_206_400, 1_000, "2026-12-14T00:00:00.000001+00:00"),
        (1_797_206_400, 1_000_000, "2026-12-14T00:00:00.001+00:00"),
        (
            951_782_400,
            999_999_999,
            "2000-02-29T00:00:00.999999999+00:00",
        ),
        (-1, 0, "1969-12-31T23:59:59+00:00"),
        (
            -135_713_172,
            876_839_000,
            "1965-09-13T05:53:48.876839+00:00",
        ),
        (253_402_207_200, 0, "9999-12-30T22:00:00+00:00"),
    ];

    #[test]
    fn rfc3339_matches_chrono_auto_si() {
        for &(secs, nanos, want) in RFC3339 {
            let ts = Timestamp::new(secs, nanos).unwrap();
            assert_eq!(to_rfc3339(ts), want, "{secs}.{nanos}");
            assert_eq!(parse_rfc3339(want).unwrap(), ts, "{want}");
        }
    }

    #[test]
    fn sql_formats_match_chrono() {
        let ts = Timestamp::new(1_797_206_400 + 3_723, 123_456_789).unwrap();
        assert_eq!(to_sql_micros(ts), "2026-12-14 01:02:03.123456");
        assert_eq!(to_sql_seconds(ts), "2026-12-14 01:02:03");
        let whole = Timestamp::new(1_797_206_400, 0).unwrap();
        assert_eq!(to_sql_micros(whole), "2026-12-14 00:00:00.000000");
    }

    #[test]
    fn naive_sql_parse_accepts_chrono_spellings_and_rejects_offsets() {
        let base = Timestamp::new(1_797_206_400 + 3_723, 0).unwrap();
        assert_eq!(parse_sql_naive("2026-12-14 01:02:03"), Some(base));
        assert_eq!(
            parse_sql_naive("2026-12-14 01:02:03.5"),
            Some(Timestamp::new(base.as_second(), 500_000_000).unwrap())
        );
        assert_eq!(
            parse_sql_naive("2026-12-14 01:02:03.123456"),
            Some(Timestamp::new(base.as_second(), 123_456_000).unwrap())
        );
        assert_eq!(parse_sql_naive("2026-12-14T01:02:03"), None);
        assert_eq!(parse_sql_naive("2026-12-14 01:02:03+00:00"), None);
        assert_eq!(parse_sql_naive("garbage"), None);
    }

    #[test]
    fn rfc3339_parse_accepts_z_and_offsets() {
        let ts = Timestamp::new(1_797_206_400, 0).unwrap();
        assert_eq!(parse_rfc3339("2026-12-14T00:00:00Z").unwrap(), ts);
        assert_eq!(parse_rfc3339("2026-12-13T19:00:00-05:00").unwrap(), ts);
        assert!(parse_rfc3339("2026-12-14 00:00:00").is_err());
    }

    // serde_rfc3339 is proven against chrono's own serde output (both
    // directions) by validation/chrono_compat_oracle; no serde_json dev-dep here.
}
