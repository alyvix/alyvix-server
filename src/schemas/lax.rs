// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Lenient conversions of request values, as accepted by the previous versions: integers may be
//! sent as numeric strings or whole floats, booleans as `"true"`/`"1"`/`"yes"`...

use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, TimeZone, Utc};
use serde::de::{self, Deserializer};
use serde::Deserialize;
use serde_json::Value;

/// A field of an update body: absent, explicitly `null`, or set.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Patch<T> {
    #[default]
    Absent,
    Null,
    Value(T),
}

impl<T> Patch<T> {
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    /// The new value of a nullable column, `None` when the field was not sent.
    pub fn into_update(self) -> Option<Option<T>> {
        match self {
            Self::Absent => None,
            Self::Null => Some(None),
            Self::Value(value) => Some(Some(value)),
        }
    }

    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Absent | Self::Null => None,
        }
    }

    pub fn as_ref(&self) -> Patch<&T> {
        match self {
            Self::Absent => Patch::Absent,
            Self::Null => Patch::Null,
            Self::Value(value) => Patch::Value(value),
        }
    }
}

/// Separates the error type (as named by the previous version) from the message in the custom
/// errors raised here; the request extractors split them again.
pub const KIND_SEPARATOR: char = '\u{1f}';

fn invalid<E: de::Error>(kind: &str, message: &str) -> E {
    E::custom(format_args!("{kind}{KIND_SEPARATOR}{message}"))
}

fn to_int<E: de::Error>(value: &Value) -> Result<i64, E> {
    match value {
        Value::Bool(flag) => Ok(i64::from(*flag)),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                return Ok(int);
            }
            match number.as_f64() {
                Some(float) if float.fract() == 0.0 && float.abs() < 9.0e15 => Ok(float as i64),
                _ => Err(invalid(
                    "int_from_float",
                    "Input should be a valid integer, got a number with a fractional part",
                )),
            }
        }
        Value::String(text) => text.trim().parse::<i64>().map_err(|_| {
            invalid(
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
            )
        }),
        _ => Err(invalid("int_type", "Input should be a valid integer")),
    }
}

fn to_i32<E: de::Error>(value: &Value) -> Result<i32, E> {
    i32::try_from(to_int::<E>(value)?)
        .map_err(|_| invalid("value_error", "Input should be a valid 32-bit integer"))
}

fn to_bool<E: de::Error>(value: &Value) -> Result<bool, E> {
    let unparsable = || invalid("bool_parsing", "Input should be a valid boolean, unable to interpret input");
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Ok(false),
            Some(1.0) => Ok(true),
            _ => Err(unparsable()),
        },
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            _ => Err(unparsable()),
        },
        _ => Err(invalid("bool_type", "Input should be a valid boolean")),
    }
}

fn to_string<E: de::Error>(value: &Value) -> Result<String, E> {
    match value {
        Value::String(text) => Ok(text.clone()),
        _ => Err(invalid("string_type", "Input should be a valid string")),
    }
}

fn to_int_list<E: de::Error>(value: &Value) -> Result<Vec<i32>, E> {
    match value {
        Value::Array(items) => items.iter().map(to_i32).collect(),
        _ => Err(invalid("list_type", "Input should be a valid list")),
    }
}

fn optional<'de, D, T>(
    deserializer: D,
    convert: fn(&Value) -> Result<T, D::Error>,
) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(deserializer)? {
        Value::Null => Ok(None),
        value => convert(&value).map(Some),
    }
}

fn patch<'de, D, T>(
    deserializer: D,
    convert: fn(&Value) -> Result<T, D::Error>,
) -> Result<Patch<T>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match optional(deserializer, convert)? {
        Some(value) => Patch::Value(value),
        None => Patch::Null,
    })
}

pub fn int<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i32>, D::Error> {
    optional(deserializer, to_i32)
}

pub fn required_int<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    to_i32(&Value::deserialize(deserializer)?)
}

pub fn required_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    to_bool(&Value::deserialize(deserializer)?)
}

pub fn string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    optional(deserializer, to_string)
}

pub fn required_i64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    to_int(&Value::deserialize(deserializer)?)
}

/// ISO 8601 date-time (a naive one is in the local timezone) or Unix time in seconds, or in
/// milliseconds when larger than 2e10.
fn to_datetime<E: de::Error>(value: &Value) -> Result<DateTime<FixedOffset>, E> {
    let unparsable = || invalid("datetime_parsing", "Input should be a valid datetime");
    match value {
        Value::Number(number) => {
            let seconds = number.as_f64().ok_or_else(unparsable)?;
            let seconds = if seconds.abs() > 2e10 { seconds / 1000.0 } else { seconds };
            let nanos = (seconds * 1e9).round();
            if !nanos.is_finite() || nanos.abs() > 9.2e18 {
                return Err(unparsable());
            }
            Ok(Utc.timestamp_nanos(nanos as i64).with_timezone(&Local).fixed_offset())
        }
        Value::String(text) => {
            let text = text.trim();
            if let Ok(parsed) = DateTime::parse_from_rfc3339(&text.replacen(' ', "T", 1)) {
                return Ok(parsed);
            }
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d"]
                .iter()
                .find_map(|format| {
                    NaiveDateTime::parse_from_str(text, format)
                        .ok()
                        .or_else(|| {
                            chrono::NaiveDate::parse_from_str(text, format)
                                .ok()
                                .and_then(|date| date.and_hms_opt(0, 0, 0))
                        })
                })
                .and_then(|naive| Local.from_local_datetime(&naive).earliest())
                .map(|local| local.fixed_offset())
                .ok_or_else(unparsable)
        }
        _ => Err(invalid("datetime_type", "Input should be a valid datetime")),
    }
}

pub fn datetime<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<DateTime<FixedOffset>>, D::Error> {
    optional(deserializer, to_datetime)
}

pub fn required_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    to_string(&Value::deserialize(deserializer)?)
}

pub fn int_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<i32>>, D::Error> {
    optional(deserializer, to_int_list)
}

pub fn patch_int<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Patch<i32>, D::Error> {
    patch(deserializer, to_i32)
}

pub fn patch_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Patch<bool>, D::Error> {
    patch(deserializer, to_bool)
}

pub fn patch_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Patch<String>, D::Error> {
    patch(deserializer, to_string)
}

/// Any JSON value, `null` included: only the presence of the key matters.
pub fn patch_any<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Patch<Value>, D::Error> {
    patch(deserializer, |value| Ok(value.clone()))
}

pub fn patch_int_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Patch<Vec<i32>>, D::Error> {
    patch(deserializer, to_int_list)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    #[derive(Debug, Deserialize)]
    struct Body {
        #[serde(default, deserialize_with = "int")]
        width: Option<i32>,
        #[serde(default, deserialize_with = "patch_int")]
        height: Patch<i32>,
        #[serde(default, deserialize_with = "patch_bool")]
        flag: Patch<bool>,
    }

    #[test]
    fn lenient_values() {
        let body: Body = serde_json::from_value(json!({"width": "12", "height": null, "flag": "yes"})).unwrap();
        assert_eq!(body.width, Some(12));
        assert_eq!(body.height, Patch::Null);
        assert_eq!(body.flag, Patch::Value(true));

        let body: Body = serde_json::from_value(json!({"width": 3.0})).unwrap();
        assert_eq!(body.width, Some(3));
        assert_eq!(body.height, Patch::Absent);

        assert!(serde_json::from_value::<Body>(json!({"width": 3.5})).is_err());
        assert!(serde_json::from_value::<Body>(json!({"flag": "maybe"})).is_err());
    }
}
