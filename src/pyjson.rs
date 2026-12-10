// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Text forms of JSON values identical to the ones of the previous (Python) versions.
//!
//! Hashes stored in the database and messages read by other tools depend on them, so they must
//! match `json.dumps` and `str()` character by character.

use std::fmt::Write as _;

use serde_json::{Number, Value};

/// Options of `json.dumps`.
#[derive(Debug, Clone, Copy)]
pub struct DumpStyle {
    /// `separators=(",", ":")` instead of the default `(", ", ": ")`.
    pub compact: bool,
    pub ensure_ascii: bool,
}

impl DumpStyle {
    /// `json.dumps(value, separators=(",", ":"))`.
    pub const COMPACT: Self = Self {
        compact: true,
        ensure_ascii: true,
    };
}

/// `json.dumps`. Object keys are always sorted (`sort_keys=True`), because JSON objects do not
/// keep the insertion order here.
pub fn dumps(value: &Value, style: DumpStyle) -> String {
    let mut out = String::new();
    write_value(&mut out, value, style);
    out
}

/// `str(value)` of the value decoded by Python's `json` module.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number_repr(number),
        Value::String(text) => text.clone(),
        other => dumps(
            other,
            DumpStyle {
                compact: false,
                ensure_ascii: false,
            },
        ),
    }
}

/// Python truthiness of a decoded JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|float| float != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn number_repr(number: &Number) -> String {
    if let Some(int) = number.as_i64() {
        return int.to_string();
    }
    if let Some(int) = number.as_u64() {
        return int.to_string();
    }
    number.as_f64().map_or_else(|| number.to_string(), float_repr)
}

/// `repr(float)`: shortest round-trip digits, positional for exponents in `-4..16`.
pub fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0.0" } else { "0.0" }.to_owned();
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let sign = if mantissa.starts_with('-') { "-" } else { "" };
    let digits: String = mantissa
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    let count = i32::try_from(digits.len()).unwrap_or(i32::MAX);

    if (-4..16).contains(&exponent) {
        if exponent < 0 {
            let zeros = "0".repeat(usize::try_from(-exponent - 1).unwrap_or(0));
            return format!("{sign}0.{zeros}{digits}");
        }
        let integer_len = exponent + 1;
        if count <= integer_len {
            let zeros = "0".repeat(usize::try_from(integer_len - count).unwrap_or(0));
            return format!("{sign}{digits}{zeros}.0");
        }
        let split = usize::try_from(integer_len).unwrap_or(0);
        return format!("{sign}{}.{}", &digits[..split], &digits[split..]);
    }
    let mantissa = if digits.len() == 1 {
        digits
    } else {
        format!("{}.{}", &digits[..1], &digits[1..])
    };
    let exponent_sign = if exponent < 0 { '-' } else { '+' };
    format!("{sign}{mantissa}e{exponent_sign}{:02}", exponent.abs())
}

fn write_value(out: &mut String, value: &Value, style: DumpStyle) {
    let (item_separator, key_separator) = if style.compact {
        (",", ":")
    } else {
        (", ", ": ")
    };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number_repr(number)),
        Value::String(text) => write_string(out, text, style.ensure_ascii),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(item_separator);
                }
                write_value(out, item, style);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push_str(item_separator);
                }
                write_string(out, key, style.ensure_ascii);
                out.push_str(key_separator);
                write_value(out, item, style);
            }
            out.push('}');
        }
    }
}

fn write_string(out: &mut String, text: &str, ensure_ascii: bool) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ' '..='~' => out.push(ch),
            _ if !ensure_ascii && u32::from(ch) >= 0x20 => out.push(ch),
            _ => {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn float_repr_matches_python() {
        let cases = [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (123.456, "123.456"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (1e15, "1000000000000000.0"),
            (0.0001, "0.0001"),
            (1e-5, "1e-05"),
            (-2.5e-7, "-2.5e-07"),
            (-0.0, "-0.0"),
        ];
        for (value, expected) in cases {
            assert_eq!(float_repr(value), expected, "{value}");
        }
    }

    #[test]
    fn dumps_matches_python() {
        let value = json!({"b": [1, 2.5, null, true], "a": "caffè \"x\"\n", "c": {"z": "😀"}});
        // json.dumps(value, sort_keys=True)
        assert_eq!(
            dumps(
                &value,
                DumpStyle {
                    compact: false,
                    ensure_ascii: true,
                },
            ),
            r#"{"a": "caff\u00e8 \"x\"\n", "b": [1, 2.5, null, true], "c": {"z": "\ud83d\ude00"}}"#
        );
        // json.dumps(value, sort_keys=True, separators=(",", ":"))
        assert_eq!(
            dumps(&value, DumpStyle::COMPACT),
            r#"{"a":"caff\u00e8 \"x\"\n","b":[1,2.5,null,true],"c":{"z":"\ud83d\ude00"}}"#
        );
    }

    #[test]
    fn py_str_matches_python() {
        assert_eq!(py_str(&json!(null)), "None");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str(&json!(12)), "12");
        assert_eq!(py_str(&json!(12.0)), "12.0");
        assert_eq!(py_str(&json!("x y")), "x y");
    }
}
