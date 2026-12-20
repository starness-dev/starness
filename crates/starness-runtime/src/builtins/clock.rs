//! Built-in `@starness/clock` in-process deterministic time service.

use anyhow::{Context, bail};
use serde_json::{Value, json};

/// Executes `@starness/clock` directly from [`ExecCtx::clock`] without spawning any subprocess.
pub fn execute_clock(
    exec: &crate::exec_ctx::ExecCtx,
    _ctx: &Value,
    input: &Value,
) -> anyhow::Result<Value> {
    let tz_raw = match input {
        Value::Null => "UTC",
        Value::Object(map) => match map.get("tz") {
            None | Some(Value::Null) => "UTC",
            Some(Value::String(s)) => s.trim(),
            Some(other) => bail!("`@starness/clock` field `tz` must be a string, got `{other}`"),
        },
        Value::String(s) => s.trim(),
        other => bail!("`@starness/clock` input must be an object or timezone string, got `{other}`"),
    };
    let tz = if tz_raw.is_empty() { "UTC" } else { tz_raw };
    let (offset_secs, canonical_tz, offset_sign, is_utc) = parse_tz_offset(tz)?;

    let clock = exec.clock();
    let epoch_ms = clock
        .wall_epoch_ms()
        .unwrap_or_else(|| clock.now_ms().round() as i64);
    let rfc3339 = format_rfc3339_with_sign(epoch_ms, offset_secs, offset_sign, is_utc)?;

    Ok(json!({
        "epoch_ms": epoch_ms,
        "rfc3339": rfc3339,
        "tz": canonical_tz,
    }))
}

/// Parses `"UTC"`, `"Z"`, or a fixed RFC 3339 numeric offset (`+HH:MM`, `-HH:MM`, `+HHMM`, `-HHMM`).
///
/// Returns `(offset_secs, canonical_tz, offset_sign, is_utc)` where `offset_sign` preserves `-00:00`
/// per RFC 3339 §4.3.
pub fn parse_tz_offset(tz: &str) -> anyhow::Result<(i32, String, i8, bool)> {
    if tz.eq_ignore_ascii_case("UTC") || tz.eq_ignore_ascii_case("Z") {
        return Ok((0, "UTC".to_owned(), 1, true));
    }

    let bytes = tz.as_bytes();
    let sign: i8 = match bytes.first() {
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => bail!(
            "unsupported timezone `{tz}` (expected `UTC`, `Z`, or fixed offset `+HH:MM`/`-HH:MM`)"
        ),
    };
    let rest = &tz[1..];
    let (hh_str, mm_str) = if let Some((h, m)) = rest.split_once(':') {
        (h, m)
    } else if rest.len() == 4 && rest.bytes().all(|b| b.is_ascii_digit()) {
        (&rest[..2], &rest[2..])
    } else {
        bail!(
            "invalid timezone offset `{tz}` (expected `UTC`, `Z`, or fixed offset `+HH:MM`/`-HH:MM`)"
        );
    };

    if hh_str.len() != 2
        || mm_str.len() != 2
        || !hh_str.bytes().all(|b| b.is_ascii_digit())
        || !mm_str.bytes().all(|b| b.is_ascii_digit())
    {
        bail!(
            "invalid timezone offset `{tz}` (expected two-digit hours and minutes `+HH:MM`/`-HH:MM`)"
        );
    }
    let hours: i32 = hh_str
        .parse()
        .with_context(|| format!("invalid hours in timezone offset `{tz}`"))?;
    let minutes: i32 = mm_str
        .parse()
        .with_context(|| format!("invalid minutes in timezone offset `{tz}`"))?;
    if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
        bail!("timezone offset `{tz}` out of range (hours 00..23, minutes 00..59)");
    }

    let total_secs = i32::from(sign) * (hours * 3600 + minutes * 60);
    let sign_char = if sign >= 0 { '+' } else { '-' };
    let canonical = format!("{sign_char}{hours:02}:{minutes:02}");
    Ok((total_secs, canonical, sign, false))
}

/// Formats `epoch_ms` as an RFC 3339 timestamp with millisecond precision.
///
/// Rejects local timestamps outside years `0000..=9999` or arithmetic overflows.
pub fn format_rfc3339(epoch_ms: i64, offset_secs: i32, is_utc: bool) -> anyhow::Result<String> {
    let sign = if offset_secs >= 0 { 1 } else { -1 };
    format_rfc3339_with_sign(epoch_ms, offset_secs, sign, is_utc)
}

/// Formats `epoch_ms` as an RFC 3339 timestamp while preserving explicit `-00:00` offset sign.
pub fn format_rfc3339_with_sign(
    epoch_ms: i64,
    offset_secs: i32,
    offset_sign: i8,
    is_utc: bool,
) -> anyhow::Result<String> {
    let offset_ms = i64::from(offset_secs)
        .checked_mul(1000)
        .context("timezone offset overflows i64")?;
    let shifted_ms = epoch_ms
        .checked_add(offset_ms)
        .context("timestamp overflows i64 when applying timezone offset")?;
    let total_secs = shifted_ms.div_euclid(1000);
    let millis = shifted_ms.rem_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);

    let (year, month, day) = civil_from_days(days)?;
    if !(0..=9999).contains(&year) {
        bail!("timestamp year `{year}` is outside RFC 3339 range 0000..=9999");
    }
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    if is_utc {
        Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
        ))
    } else {
        let sign = if offset_sign < 0 || offset_secs < 0 {
            '-'
        } else {
            '+'
        };
        let abs_secs = offset_secs.unsigned_abs();
        let oh = abs_secs / 3600;
        let om = (abs_secs % 3600) / 60;
        Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}{sign}{oh:02}:{om:02}"
        ))
    }
}

/// Converts days since 1970-01-01 to proleptic Gregorian `(year, month, day)`.
fn civil_from_days(z: i64) -> anyhow::Result<(i64, u32, u32)> {
    let z = z
        .checked_add(719_468)
        .context("timestamp overflows calendar conversion")?;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = era
        .checked_mul(400)
        .and_then(|base| base.checked_add(yoe as i64))
        .context("timestamp overflows calendar year")?;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y
        .checked_add(i64::from(m <= 2))
        .context("timestamp overflows calendar year")?;
    Ok((y, m as u32, d as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::SimulatedClock;
    use crate::exec_ctx::ExecCtx;
    use std::sync::Arc;

    #[test]
    fn formats_utc_leap_years_negative_epochs_and_fixed_offsets() {
        assert_eq!(format_rfc3339(0, 0, true).unwrap(), "1970-01-01T00:00:00.000Z");
        // 2000-02-29T12:34:56.789Z = 951827696789 ms
        assert_eq!(
            format_rfc3339(951_827_696_789, 0, true).unwrap(),
            "2000-02-29T12:34:56.789Z"
        );
        // 2024-02-29T23:30:00.000Z in +05:30 -> 2024-03-01T05:00:00.000+05:30
        assert_eq!(
            format_rfc3339(1_709_249_400_000, 5 * 3600 + 30 * 60, false).unwrap(),
            "2024-03-01T05:00:00.000+05:30"
        );
        // 1969-12-31T23:59:59.500Z
        assert_eq!(
            format_rfc3339(-500, 0, true).unwrap(),
            "1969-12-31T23:59:59.500Z"
        );
    }

    #[test]
    fn executes_deterministically_from_simulated_clock() {
        let clock = SimulatedClock::with_wall_epoch_ms(1_700_000_000_123);
        let exec = ExecCtx::empty().with_clock(Arc::new(clock.clone()));

        let utc = execute_clock(&exec, &Value::Null, &json!({})).unwrap();
        assert_eq!(utc["epoch_ms"], 1_700_000_000_123_i64);
        assert_eq!(utc["tz"], "UTC");
        assert_eq!(utc["rfc3339"], "2023-11-14T22:13:20.123Z");

        clock.advance_ms(60_500.0);
        let ny = execute_clock(&exec, &Value::Null, &json!({"tz": "-05:00"})).unwrap();
        assert_eq!(ny["epoch_ms"], 1_700_000_060_623_i64);
        assert_eq!(ny["tz"], "-05:00");
        assert_eq!(ny["rfc3339"], "2023-11-14T17:14:20.623-05:00");

        let err = execute_clock(&exec, &Value::Null, &json!({"tz": "Not/ATz"})).unwrap_err();
        assert!(err.to_string().contains("unsupported timezone"), "{err}");

        // Reject signed digits inside HH:MM and preserve RFC 3339 `-00:00`.
        for bad in ["++5:+0", "-+5:+0", "+05:+0", "+24:00", "+00:60", "+5:00", "++0000"] {
            assert!(parse_tz_offset(bad).is_err(), "expected `{bad}` to be rejected");
        }
        let neg_zero = execute_clock(&exec, &Value::Null, &json!({"tz": "-00:00"})).unwrap();
        assert_eq!(neg_zero["tz"], "-00:00");
        assert!(neg_zero["rfc3339"].as_str().unwrap().ends_with("-00:00"), "{neg_zero}");

        // Reject extreme timestamps outside RFC 3339 years 0000..=9999 without panicking.
        assert!(format_rfc3339(i64::MAX, 0, true).is_err());
        assert!(format_rfc3339(i64::MIN, 0, true).is_err());
        assert!(format_rfc3339(253_402_300_800_000, 0, true).is_err()); // 10000-01-01T00:00:00Z
        assert!(format_rfc3339(-62_167_219_200_001, 0, true).is_err()); // -0001-12-31T23:59:59.999Z
    }

    fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
        let y = y - i64::from(m <= 2);
        let era = y.div_euclid(400);
        let yoe = (y - era * 400) as u64;
        let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
        let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe as i64 - 719_468
    }

    fn parse_rfc3339_roundtrip_ms(s: &str) -> i64 {
        let y: i64 = s[0..4].parse().unwrap();
        let m: u32 = s[5..7].parse().unwrap();
        let d: u32 = s[8..10].parse().unwrap();
        let hh: i64 = s[11..13].parse().unwrap();
        let mm: i64 = s[14..16].parse().unwrap();
        let ss: i64 = s[17..19].parse().unwrap();
        let ms: i64 = s[20..23].parse().unwrap();
        let tail = &s[23..];
        let offset_secs = if tail == "Z" {
            0
        } else {
            let sign = if tail.starts_with('-') { -1_i64 } else { 1_i64 };
            let oh: i64 = tail[1..3].parse().unwrap();
            let om: i64 = tail[4..6].parse().unwrap();
            sign * (oh * 3600 + om * 60)
        };
        let days = days_from_civil(y, m, d);
        let local_ms = (days * 86_400 + hh * 3600 + mm * 60 + ss) * 1000 + ms;
        local_ms - offset_secs * 1000
    }

    #[test]
    fn proptest_parse_tz_offset_and_rfc3339_roundtrip() {
        use proptest::prelude::*;

        let mut runner = proptest::test_runner::TestRunner::new(
            proptest::test_runner::Config::with_cases(256),
        );

        // Arbitrary UTF-8 never panics and valid returns match canonical RFC 3339 forms.
        runner
            .run(&".*", |s| {
                if let Ok((secs, canonical, sign, is_utc)) = parse_tz_offset(&s) {
                    if is_utc {
                        prop_assert_eq!(secs, 0);
                        prop_assert_eq!(canonical, "UTC");
                        prop_assert_eq!(sign, 1);
                    } else {
                        prop_assert_eq!(canonical.len(), 6);
                        let bytes = canonical.as_bytes();
                        prop_assert!(bytes[0] == b'+' || bytes[0] == b'-');
                        prop_assert_eq!(bytes[3], b':');
                        prop_assert!(bytes[1].is_ascii_digit() && bytes[2].is_ascii_digit());
                        prop_assert!(bytes[4].is_ascii_digit() && bytes[5].is_ascii_digit());
                        prop_assert!(secs.abs() <= 23 * 3600 + 59 * 60);
                        let expected_sign = if bytes[0] == b'-' { -1 } else { 1 };
                        prop_assert_eq!(sign, expected_sign);
                    }
                }
                Ok(())
            })
            .unwrap();

        // Valid epochs and offsets format strictly per RFC 3339 and round-trip identically.
        let strat = (
            -62_167_219_200_000_i64..=253_402_300_799_999_i64,
            prop_oneof![Just(1_i8), Just(-1_i8)],
            0_i32..=23,
            0_i32..=59,
            any::<bool>(),
        );
        runner
            .run(&strat, |(epoch_ms, sign, hh, mm, is_utc)| {
                let offset_secs = if is_utc {
                    0
                } else {
                    i32::from(sign) * (hh * 3600 + mm * 60)
                };
                let eff_sign = if is_utc { 1 } else { sign };
                let res = format_rfc3339_with_sign(epoch_ms, offset_secs, eff_sign, is_utc);
                let shifted = epoch_ms + i64::from(offset_secs) * 1000;
                if (-62_167_219_200_000..=253_402_300_799_999).contains(&shifted) {
                    let s = res.expect("in-range timestamp should format");
                    prop_assert_eq!(parse_rfc3339_roundtrip_ms(&s), epoch_ms);
                    if is_utc {
                        prop_assert!(s.ends_with('Z'));
                    } else if eff_sign < 0 && offset_secs == 0 {
                        prop_assert!(s.ends_with("-00:00"), "got {s}");
                    }
                } else {
                    prop_assert!(res.is_err(), "out-of-range year must error: {res:?}");
                }
                Ok(())
            })
            .unwrap();
    }
}
