//! Differential oracle: chrono 0.4.45 (the replaced implementation) vs the
//! jiff-based `time_compat` module.
//!
//! Formatting is compared on fixed vectors plus random instants across jiff's
//! whole range. Parsing is compared on chrono-produced text and on mutated
//! text (separator/case/whitespace/fraction/offset/leap-second edits), for
//! every parser the migrated crates call.
#![allow(dead_code)]
#[path = "../../../src-tauri/time_compat.rs"]
mod time_compat;

use chrono::{DateTime, Datelike, NaiveDateTime, TimeZone, Utc};
use jiff::Timestamp;
use time_compat::FractionRule;

fn chrono_at(secs: i64, nanos: u32) -> DateTime<Utc> {
    Utc.timestamp_opt(secs, nanos)
        .single()
        .expect("valid instant")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ChronoRow {
    at: DateTime<Utc>,
    maybe: Option<DateTime<Utc>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CompatRow {
    #[serde(with = "time_compat::serde_rfc3339")]
    at: Timestamp,
    #[serde(with = "time_compat::serde_rfc3339::option")]
    maybe: Option<Timestamp>,
}

/// (seconds, nanos) as chrono sees an instant; jiff Timestamps map 1:1.
fn key_c(d: DateTime<Utc>) -> (i64, u32) {
    (d.timestamp(), d.timestamp_subsec_nanos())
}
fn key_j(t: Timestamp) -> (i64, u32) {
    let secs = time_compat::unix_seconds(t);
    let nanos = (t.as_nanosecond() - i128::from(secs) * 1_000_000_000) as u32;
    (secs, nanos)
}

const NAIVE_FORMATS: &[(&str, FractionRule)] = &[
    ("%Y-%m-%d %H:%M:%S", FractionRule::None),
    ("%Y-%m-%d %H:%M:%S%.f", FractionRule::Any),
    ("%Y-%m-%d %H:%M:%S%.3f", FractionRule::Exactly(3)),
    ("%Y-%m-%d %H:%M:%S%.6f", FractionRule::Exactly(6)),
];

/// Instant on the UTC timeline in nanoseconds. chrono encodes a leap second
/// `:60` as `:59` + >=1e9 ns; on the timeline that equals the next second.
fn total_c(k: (i64, u32)) -> i128 {
    i128::from(k.0) * 1_000_000_000 + i128::from(k.1)
}

/// jiff `Timestamp` range: -009999-01-02T01:59:59Z ..= 9999-12-30T22:00:00Z.
fn representable(k: (i64, u32)) -> bool {
    let t = total_c(k);
    (-377_705_023_201_i128 * 1_000_000_000..=253_402_207_200_i128 * 1_000_000_000).contains(&t)
}

/// Recorded divergences (see src-tauri/patched-crates/PATCHES.md):
/// * leap second `:60` -> same instant as `:00` of the next minute (jiff has
///   no leap seconds; chrono's timeline value is identical);
/// * instants outside jiff's range parse to None instead of Some.
/// Anything else is a failure.
fn same(c: Option<(i64, u32)>, j: Option<(i64, u32)>, stats: &mut Stats) -> bool {
    match (c, j) {
        (a, b) if a == b => true,
        (Some(a), Some(b)) if total_c(a) == total_c(b) && a.1 >= 1_000_000_000 => {
            stats.leap += 1;
            true
        }
        (Some(a), None) if !representable(a) => {
            stats.out_of_range += 1;
            true
        }
        _ => false,
    }
}

#[derive(Default)]
struct Stats {
    leap: u64,
    out_of_range: u64,
}

fn compare_parsers(text: &str, stats: &mut Stats) -> Result<(), String> {
    let c = DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|d| key_c(d.with_timezone(&Utc)));
    let j = time_compat::parse_rfc3339(text).ok().map(key_j);
    if !same(c, j, stats) {
        return Err(format!("parse_rfc3339 {text:?}: chrono={c:?} compat={j:?}"));
    }
    for &(fmt, rule) in NAIVE_FORMATS {
        let c = NaiveDateTime::parse_from_str(text, fmt)
            .ok()
            .map(|n| key_c(n.and_utc()));
        let j = time_compat::parse_sql_naive_with(text, rule).map(key_j);
        if !same(c, j, stats) {
            return Err(format!(
                "parse_sql_naive {text:?} fmt={fmt}: chrono={c:?} compat={j:?}"
            ));
        }
    }
    Ok(())
}

fn check_instant(secs: i64, nanos: u32, stats: &mut Stats) -> Result<(), String> {
    let c = chrono_at(secs, nanos);
    let j = Timestamp::new(secs, nanos as i32).map_err(|e| e.to_string())?;
    let chrono_json = serde_json::to_string(&ChronoRow {
        at: c,
        maybe: Some(c),
    })
    .unwrap();
    let compat_json = serde_json::to_string(&CompatRow {
        at: j,
        maybe: Some(j),
    })
    .unwrap();
    let pairs = [
        ("to_rfc3339", c.to_rfc3339(), time_compat::to_rfc3339(j)),
        ("serde_struct", chrono_json.clone(), compat_json.clone()),
        (
            "sql_micros",
            c.format("%Y-%m-%d %H:%M:%S%.6f").to_string(),
            time_compat::to_sql_micros(j),
        ),
        (
            "sql_seconds",
            c.format("%Y-%m-%d %H:%M:%S").to_string(),
            time_compat::to_sql_seconds(j),
        ),
        (
            "timestamp",
            c.timestamp().to_string(),
            time_compat::unix_seconds(j).to_string(),
        ),
    ];
    for (name, want, got) in pairs {
        if want != got {
            return Err(format!("{name} {secs}.{nanos}: chrono={want} compat={got}"));
        }
    }
    if time_compat::from_unix(c.timestamp(), c.timestamp_subsec_nanos()) != Some(j) {
        return Err(format!("from_unix {secs}.{nanos}"));
    }
    let anchor_c = chrono_at(1_797_206_400, 0);
    let anchor_j = Timestamp::new(1_797_206_400, 0).unwrap();
    let dc = c.signed_duration_since(anchor_c);
    let dj = time_compat::since(j, anchor_j);
    if dc.num_seconds() != dj.as_secs() || dc.num_milliseconds() != dj.as_millis() as i64 {
        return Err(format!("since {secs}.{nanos}"));
    }
    if (c < anchor_c) != (j < anchor_j) {
        return Err(format!("ordering {secs}.{nanos}"));
    }
    for (cd, jd) in [
        (
            chrono::Duration::seconds(37),
            jiff::SignedDuration::from_secs(37),
        ),
        (
            chrono::Duration::minutes(5),
            jiff::SignedDuration::from_mins(5),
        ),
        (
            chrono::Duration::days(-3),
            jiff::SignedDuration::from_hours(-72),
        ),
    ] {
        let want = c.checked_add_signed(cd).map(|x| x.to_rfc3339());
        let got = time_compat::checked_add(j, jd).map(time_compat::to_rfc3339);
        if got.is_some() && want != got {
            return Err(format!("checked_add {secs}.{nanos}"));
        }
    }
    // Text chrono itself produced must parse identically through every parser.
    if (0..=9999).contains(&c.year()) {
        let a: CompatRow =
            serde_json::from_str(&chrono_json).map_err(|e| format!("compat<-chrono {e}"))?;
        let b: ChronoRow =
            serde_json::from_str(&compat_json).map_err(|e| format!("chrono<-compat {e}"))?;
        if a.at != j || b.at != c {
            return Err(format!("serde cross-decode {secs}.{nanos}"));
        }
        for text in [
            c.to_rfc3339(),
            serde_json::from_str::<String>(&chrono_json[6..chrono_json.find(",").unwrap()])
                .unwrap(),
            c.format("%Y-%m-%d %H:%M:%S").to_string(),
            c.format("%Y-%m-%d %H:%M:%S%.6f").to_string(),
            c.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            c.format("%Y-%m-%d %H:%M:%S%.f").to_string(),
        ] {
            compare_parsers(&text, stats)?;
        }
    }
    Ok(())
}

fn main() {
    let mut failures = Vec::new();
    let mut stats = Stats::default();
    let fixed: &[(i64, u32)] = &[
        (0, 0),
        (1_797_206_400, 0),
        (1_797_206_400, 120_000_000),
        (1_797_206_400, 123_456_000),
        (1_797_206_400, 123_456_789),
        (1_797_206_400, 1),
        (1_797_206_400, 1_000),
        (1_797_206_400, 1_000_000),
        (951_782_400, 999_999_999),
        (-1, 0),
        (-135_713_172, 876_839_000),
        (253_402_207_200, 0),
    ];
    println!("golden_vectors_from_chrono_0_4_45 (to_rfc3339 | serde):");
    for &(s, n) in fixed {
        let c = chrono_at(s, n);
        println!(
            "  ({s}, {n}, \"{}\") | {}",
            c.to_rfc3339(),
            serde_json::to_string(&c).unwrap()
        );
        if let Err(e) = check_instant(s, n, &mut stats) {
            failures.push(e);
        }
    }

    // Hand-picked parser edge cases (from chrono-parse/strftime probes).
    let edge: &[&str] = &[
        "2026-01-02T03:04:05Z",
        "2026-01-02t03:04:05z",
        "2026-01-02 03:04:05Z",
        "2026-01-02T03:04:05.25-05:00",
        "2026-01-02T03:04:05+00",
        "2026-01-02T03:04:05-0500",
        "2026-01-02T03:04:05.1234567891Z",
        "2026-01-02T03:04:05Z[UTC]",
        "2026-01-02T03:04Z",
        " 2026-01-02T03:04:05Z",
        "+002026-01-02T03:04:05Z",
        "2026-01-02T24:00:00Z",
        "2026-01-02T03:04:60Z",
        "2026-01-02T03:04:05\u{2212}05:00",
        "2026-01-02T03:04:05+24:00",
        "2026-01-02T03:04:05+23:59",
        "2026-01-02T03:04:05+05:60",
        "2026-01-02T03:04:05.Z",
        "2026-02-29T00:00:00Z",
        "2024-02-29T00:00:00Z",
        "2026-01-02 03:04:05",
        "2026-01-02  03:04:05",
        "2026-01-0203:04:05",
        "2026-01-02\t03:04:05",
        "2026-1-2 3:4:5",
        "2026-01-02 03:04: 5",
        "2026-01- 2 03:04:05",
        " 2026-01-02 03:04:05",
        "02026-01-02 03:04:05",
        "+2026-01-02 03:04:05",
        "-0001-01-02 03:04:05",
        "12026-01-02 03:04:05",
        "2026-01-02 03:04:05 ",
        "2026-01-02 03:04:60",
        "2026-01-02 03:04:05.",
        "2026-01-02 03:04:05.12",
        "2026-01-02 03:04:05.123",
        "2026-01-02 03:04:05.123456",
        "2026-01-02 03:04:05.1234567",
        "2026-01-02 03:04:05.1234567891",
        "2026-02-30 03:04:05",
        "2026-01-02 24:00:00",
        "26-01-02 03:04:05",
        "2026-01-02 03:04:05.123456 ",
        "",
        "garbage",
        "2026-01-02",
        "2026-01-02T03:04:05",
        "9999-12-31T23:59:59Z",
        "0000-01-01T00:00:00Z",
    ];
    for s in edge {
        if let Err(e) = compare_parsers(s, &mut stats) {
            failures.push(e);
        }
    }

    let (lo, hi) = (-377_705_023_201_i64, 253_402_207_200_i64);
    let span = (hi - lo) as u64;
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    let trials = 300_000;
    let mut mutated = 0u64;
    for i in 0..trials {
        let secs = if i % 2 == 0 {
            (next() % 9_467_280_000) as i64 - 2_208_988_800
        } else {
            lo + (next() % span) as i64
        };
        let raw = (next() % 1_000_000_000) as u32;
        let nanos = match i % 4 {
            0 => 0,
            1 => raw / 1_000_000 * 1_000_000,
            2 => raw / 1_000 * 1_000,
            _ => raw,
        };
        if let Err(e) = check_instant(secs, nanos, &mut stats) {
            failures.push(e);
        }
        // Mutation fuzz of parse inputs around realistic instants.
        if i % 2 == 0 {
            let c = chrono_at(secs, nanos);
            let base = if next() % 2 == 0 {
                c.to_rfc3339()
            } else {
                c.format("%Y-%m-%d %H:%M:%S%.f").to_string()
            };
            let mut bytes: Vec<u8> = base.into_bytes();
            let alphabet = b"0123456789-:.TtZz +\t";
            for _ in 0..(1 + next() % 3) {
                let pos = (next() as usize) % (bytes.len() + 1);
                match next() % 3 {
                    0 if pos < bytes.len() => {
                        bytes[pos] = alphabet[(next() as usize) % alphabet.len()]
                    }
                    1 if pos < bytes.len() => {
                        bytes.remove(pos);
                    }
                    _ => bytes.insert(pos, alphabet[(next() as usize) % alphabet.len()]),
                }
            }
            if let Ok(text) = String::from_utf8(bytes) {
                mutated += 1;
                if let Err(e) = compare_parsers(&text, &mut stats) {
                    failures.push(e);
                }
            }
        }
        if failures.len() > 25 {
            break;
        }
    }
    println!(
        "fixed={} edge={} random_instants={} mutated_parse_inputs={} failures={} \
         recorded_divergences(leap_second={} out_of_jiff_range={})",
        fixed.len(),
        edge.len(),
        trials,
        mutated,
        failures.len(),
        stats.leap,
        stats.out_of_range
    );
    for f in &failures {
        println!("FAIL {f}");
    }
    std::process::exit(if failures.is_empty() { 0 } else { 1 });
}
