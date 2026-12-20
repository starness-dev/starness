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
    let (offset_secs, canonical_tz, is_utc) = parse_tz_offset(tz)?;

    let clock = exec.clock();
    let epoch_ms = clock
        .wall_epoch_ms()
        .unwrap_or_else(|| clock.now_ms().round() as i64);
    let rfc3339 = format_rfc3339(epoch_ms, offset_secs, is_utc)?;

    Ok(json!({
        "epoch_ms": epoch_ms,
        "rfc3339": rfc3339,
        "tz": canonical_tz,
    }))
}

/// Parses `"UTC"`, `"Z"`, or a fixed RFC 3339 numeric offset (`+HH:MM`, `-HH:MM`, `+HHMM`, `-HHMM`).
pub fn parse_tz_offset(tz: &str) -> anyhow::Result<(i32, String, bool)> {
    if tz.eq_ignore_ascii_case("UTC") || tz.eq_ignore_ascii_case("Z") {
        return Ok((0, "UTC".to_owned(), true));
    }

    let bytes = tz.as_bytes();
    let sign = match bytes.first() {
        Some(b'+') => 1_i32,
        Some(b'-') => -1_i32,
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

    if hh_str.len() != 2 || mm_str.len() != 2 {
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

    let total_secs = sign * (hours * 3600 + minutes * 60);
    let sign_char = if sign >= 0 { '+' } else { '-' };
    let canonical = format!("{sign_char}{hours:02}:{minutes:02}");
    Ok((total_secs, canonical, false))
}

/// Formats `epoch_ms` as an RFC 3339 timestamp with millisecond precision.
pub fn format_rfc3339(epoch_ms: i64, offset_secs: i32, is_utc: bool) -> anyhow::Result<String> {
    let shifted_ms = epoch_ms
        .checked_add(i64::from(offset_secs) * 1000)
        .context("timestamp overflows i64 when applying timezone offset")?;
    let total_secs = shifted_ms.div_euclid(1000);
    let millis = shifted_ms.rem_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);

    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    if is_utc {
        Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
        ))
    } else {
        let sign = if offset_secs >= 0 { '+' } else { '-' };
        let abs_secs = offset_secs.unsigned_abs();
        let oh = abs_secs / 3600;
        let om = (abs_secs % 3600) / 60;
        Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}{sign}{oh:02}:{om:02}"
        ))
    }
}

/// Converts days since 1970-01-01 to proleptic Gregorian `(year, month, day)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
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
    }
}
