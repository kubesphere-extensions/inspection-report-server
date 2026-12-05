//! Filters templates use to format values. `percent`, `fixed` and
//! `quantity` keep the units and rounding of the reports the console built.

use std::fmt::Write as _;

use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use minijinja::{
    Environment, Error, ErrorKind, State, Value,
    value::{Kwargs, ValueKind},
};

use super::format::{js_number, js_parse_number, js_to_fixed};

pub fn register(env: &mut Environment<'static>) {
    env.add_filter("percent", percent);
    env.add_filter("fixed", fixed);
    env.add_filter("quantity", quantity);
    env.add_filter("dash", dash);
    env.add_filter("num", num);
    env.add_filter("avg", avg);
    env.add_filter("bytes", bytes);
    env.add_filter("datetime", datetime);
    env.add_filter("duration", duration);
}

/// Text of a value as templates print it: numbers as JavaScript writes them.
pub fn display(value: &Value) -> String {
    match value.kind() {
        ValueKind::Undefined | ValueKind::None => String::new(),
        ValueKind::Number => number(value)
            .map(js_number)
            .unwrap_or_else(|| value.to_string()),
        ValueKind::Bool => if value.is_true() { "true" } else { "false" }.to_owned(),
        _ => value.to_string(),
    }
}

fn number(value: &Value) -> Option<f64> {
    if value.kind() == ValueKind::Number {
        return f64::try_from(value.clone()).ok();
    }
    None
}

/// A number, or text that reads as one.
pub fn to_number(value: &Value) -> Option<f64> {
    match value.kind() {
        ValueKind::Number => number(value),
        ValueKind::String => value
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .and_then(js_parse_number),
        ValueKind::Bool => Some(if value.is_true() { 1.0 } else { 0.0 }),
        _ => None,
    }
}

pub fn is_blank(value: &Value) -> bool {
    matches!(value.kind(), ValueKind::Undefined | ValueKind::None)
        || value.as_str().is_some_and(str::is_empty)
}

/// `-` for a missing value, the value otherwise.
fn dash(value: Value) -> Value {
    if is_blank(&value) {
        Value::from("-")
    } else {
        value
    }
}

/// The value as a number, or none.
fn num(value: Value) -> Value {
    to_number(&value)
        .map(Value::from)
        .unwrap_or(Value::from(()))
}

/// A ratio as a percentage: `0.5321 | percent` is `53.21%`. A missing
/// value is `-`; text that is not a number stays as it is.
fn percent(value: Value, digits: Option<usize>) -> Result<Value, Error> {
    let digits = precision(digits)?;
    if is_blank(&value) {
        return Ok(Value::from("-"));
    }
    Ok(match to_number(&value) {
        Some(ratio) => Value::from(format!("{}%", js_to_fixed(ratio * 100.0, digits))),
        None => value,
    })
}

/// Decimals of `percent` and `fixed`: 2 by default, at most 100 as
/// JavaScript's `toFixed` allows.
fn precision(digits: Option<usize>) -> Result<usize, Error> {
    match digits {
        None => Ok(2),
        Some(digits) if digits <= 100 => Ok(digits),
        Some(digits) => Err(Error::new(
            ErrorKind::InvalidOperation,
            format!("digits must be from 0 to 100, not {digits}"),
        )),
    }
}

/// A number scaled by `scale`, with `digits` decimals unless it is whole,
/// and a `suffix`: `0.0123 | fixed(2, 1000)` is `12.30`.
fn fixed(
    value: Value,
    digits: Option<usize>,
    scale: Option<f64>,
    suffix: Option<String>,
) -> Result<Value, Error> {
    let digits = precision(digits)?;
    if is_blank(&value) {
        return Ok(Value::from("-"));
    }
    let Some(amount) = to_number(&value) else {
        return Ok(value);
    };
    let scaled = amount * scale.unwrap_or(1.0);
    let suffix = suffix.unwrap_or_default();
    let text = if scaled.fract() == 0.0 {
        js_number(scaled)
    } else {
        js_to_fixed(scaled, digits)
    };
    Ok(Value::from(format!("{text}{suffix}")))
}

/// Three decimals at most, as `Number(x.toFixed(3))` in JavaScript.
fn round3(value: f64) -> f64 {
    js_to_fixed(value, 3).parse().unwrap_or(value)
}

/// A resource quantity in display units: CPU cores (`2.5 Core`), memory and
/// disk bytes in Gi (`7.632 Gi`), other resources as they are.
fn quantity(value: Value, resource: &str) -> Value {
    if is_blank(&value) {
        return Value::from("-");
    }
    let Some(amount) = to_number(&value) else {
        return value;
    };
    if amount == 0.0 {
        return Value::from("0");
    }
    let text = match resource {
        "cpu" => format!("{} Core", js_number(round3(amount))),
        "memory" | "disk" => format!("{} Gi", js_number(round3(amount / 1024f64.powi(3)))),
        _ => js_number(amount),
    };
    Value::from(text)
}

/// Mean of the numbers in a list, or of an attribute of its items.
fn avg(values: Value, attribute: Option<String>) -> Result<Value, Error> {
    let mut total = 0.0;
    let mut count = 0usize;
    if matches!(values.kind(), ValueKind::Undefined | ValueKind::None) {
        return Ok(Value::from(()));
    }
    for item in values.try_iter()? {
        let item = match &attribute {
            Some(path) => path
                .split('.')
                .try_fold(item, |value, key| value.get_attr(key))
                .unwrap_or_default(),
            None => item,
        };
        if let Some(number) = to_number(&item) {
            total += number;
            count += 1;
        }
    }
    Ok(if count == 0 {
        Value::from(())
    } else {
        Value::from(total / count as f64)
    })
}

/// Bytes in binary units: `1536 | bytes` is `1.5 KiB`.
fn bytes(value: Value) -> Value {
    let Some(mut amount) = to_number(&value) else {
        return if is_blank(&value) {
            Value::from("-")
        } else {
            value
        };
    };
    let units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut unit = 0;
    while amount.abs() >= 1024.0 && unit < units.len() - 1 {
        amount /= 1024.0;
        unit += 1;
    }
    Value::from(format!("{} {}", js_number(round2(amount)), units[unit]))
}

fn round2(value: f64) -> f64 {
    js_to_fixed(value, 2).parse().unwrap_or(value)
}

/// A time in the report's time zone (`timezone` in the data context, such
/// as `+08:00`): `task.startTime | datetime('%Y-%m-%d')`. It reads RFC 3339
/// text or Unix seconds.
fn datetime(
    state: &State,
    value: Value,
    format: Option<String>,
    kwargs: Kwargs,
) -> Result<Value, Error> {
    if is_blank(&value) {
        return Ok(Value::from("-"));
    }
    let zone: Option<String> = kwargs.get("tz")?;
    kwargs.assert_all_used()?;
    let zone = zone
        .or_else(|| {
            state
                .lookup("timezone")
                .and_then(|tz| tz.as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "+00:00".to_owned());
    let offset = parse_offset(&zone).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidOperation,
            format!("unknown time zone {zone}"),
        )
    })?;
    let time: DateTime<Utc> = match value.as_str() {
        Some(text) => DateTime::parse_from_rfc3339(text.trim())
            .map(|time| time.with_timezone(&Utc))
            .or_else(|_| {
                js_parse_number(text).and_then(unix_time).ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidOperation,
                        format!("cannot read {text} as a time"),
                    )
                })
            })?,
        None => to_number(&value).and_then(unix_time).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidOperation,
                "cannot read the value as a time",
            )
        })?,
    };
    let format = format.unwrap_or_else(|| "%Y-%m-%d %H:%M:%S".to_owned());
    // `to_string` would panic on a format chrono does not know.
    let mut text = String::new();
    write!(text, "{}", time.with_timezone(&offset).format(&format)).map_err(|_| {
        Error::new(
            ErrorKind::InvalidOperation,
            format!("{format} is not a time format"),
        )
    })?;
    Ok(Value::from(text))
}

fn unix_time(seconds: f64) -> Option<DateTime<Utc>> {
    let whole = seconds.trunc() as i64;
    let nanos = ((seconds - seconds.trunc()) * 1e9).round() as u32;
    Utc.timestamp_opt(whole, nanos).single()
}

/// `+08:00`, `-05:30`, `UTC` or `Z`.
pub fn parse_offset(zone: &str) -> Option<FixedOffset> {
    let zone = zone.trim();
    if zone.eq_ignore_ascii_case("utc") || zone == "Z" {
        return FixedOffset::east_opt(0);
    }
    let (sign, rest) = match zone.as_bytes().first()? {
        b'+' => (1, &zone[1..]),
        b'-' => (-1, &zone[1..]),
        _ => return None,
    };
    let (hours, minutes) = rest.split_once(':').unwrap_or((rest, "0"));
    let seconds = hours.parse::<i32>().ok()? * 3600 + minutes.parse::<i32>().ok()? * 60;
    FixedOffset::east_opt(sign * seconds)
}

/// Seconds as `1h 2m 3s`.
fn duration(value: Value) -> Value {
    let Some(seconds) = to_number(&value) else {
        return if is_blank(&value) {
            Value::from("-")
        } else {
            value
        };
    };
    let total = seconds.max(0.0).round() as u64;
    let (hours, minutes, seconds) = (total / 3600, total % 3600 / 60, total % 60);
    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{seconds}s"));
    }
    Value::from(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use minijinja::context;

    use super::*;

    fn render(source: &str, ctx: Value) -> String {
        let mut env = Environment::new();
        register(&mut env);
        env.render_str(source, ctx).unwrap()
    }

    #[test]
    fn formats_as_the_console_did() {
        let ctx = context! { ratio => 0.53214, none => (), text => "n/a", whole => 2.0, latency => 0.0123 };
        assert_eq!(render("{{ ratio | percent }}", ctx.clone()), "53.21%");
        assert_eq!(render("{{ none | percent }}", ctx.clone()), "-");
        assert_eq!(render("{{ text | percent }}", ctx.clone()), "n/a");
        assert_eq!(render("{{ whole | fixed }}", ctx.clone()), "2");
        assert_eq!(
            render("{{ latency | fixed(2, 1000) }}", ctx.clone()),
            "12.30"
        );
        assert_eq!(render("{{ ratio | fixed(2, 100, '%') }}", ctx), "53.21%");
    }

    #[test]
    fn formats_quantities() {
        let ctx = context! { cores => 3.98765, bytes => 8_193_200_128.0, zero => 0, pods => 110.0 };
        assert_eq!(
            render("{{ cores | quantity('cpu') }}", ctx.clone()),
            "3.988 Core"
        );
        assert_eq!(
            render("{{ bytes | quantity('memory') }}", ctx.clone()),
            "7.631 Gi"
        );
        assert_eq!(render("{{ zero | quantity('cpu') }}", ctx.clone()), "0");
        assert_eq!(render("{{ pods | quantity('pod') }}", ctx), "110");
    }

    #[test]
    fn formats_times_and_sizes() {
        let ctx = context! { time => "2026-11-30T20:30:00Z", timezone => "+08:00", size => 1536, secs => 3723 };
        assert_eq!(
            render("{{ time | datetime('%Y-%m-%d') }}", ctx.clone()),
            "2026-12-01"
        );
        assert_eq!(
            render("{{ time | datetime('%H:%M', tz='UTC') }}", ctx.clone()),
            "20:30"
        );
        assert_eq!(render("{{ size | bytes }}", ctx.clone()), "1.5 KiB");
        assert_eq!(render("{{ secs | duration }}", ctx), "1h 2m 3s");
    }

    #[test]
    fn rejects_bad_arguments_as_template_errors() {
        let mut env = Environment::new();
        register(&mut env);
        let ctx = context! { time => "2026-11-30T20:30:00Z", ratio => 0.5 };
        for source in [
            "{{ time | datetime('%Q') }}",
            "{{ ratio | percent(101) }}",
            "{{ ratio | fixed(1000000000) }}",
        ] {
            let error = env.render_str(source, ctx.clone()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidOperation, "{source}");
        }
        // `50.` and 100 decimals and `%`.
        assert_eq!(render("{{ ratio | percent(100) }}", ctx).len(), 104);
    }

    #[test]
    fn averages() {
        let ctx = context! { items => vec![context! { v => 1 }, context! { v => "3" }, context! { v => () }] };
        assert_eq!(render("{{ items | avg('v') }}", ctx), "2.0");
    }
}
