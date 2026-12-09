//! Native `serde_json` wrapper with lone-surrogate sanitization, spaced formatting, and
//! value helpers for importers and logs.

use std::borrow::Cow;
use std::io;

use serde::Serialize;
use serde_json::{Serializer, Value};

use crate::core::text::{format_float, quote_str};
use crate::error::{Base, SmError};

fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 || !bytes[..4].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let s = std::str::from_utf8(&bytes[..4]).ok()?;
    u16::from_str_radix(s, 16).ok()
}

/// Replace lone UTF-16 surrogate escapes (`\ud800`..`\udfff`) inside JSON strings with `\ufffd`
/// while preserving valid high+low surrogate pairs and escaped backslashes (`\\ud83d`).
pub fn sanitize_json_surrogates(input: &str) -> Cow<'_, str> {
    if !input.contains("\\u") && !input.contains("\\U") {
        return Cow::Borrowed(input);
    }
    let b = input.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;
    let mut in_str = false;

    while i < b.len() {
        if !in_str {
            if b[i] == b'"' {
                in_str = true;
            }
            i += 1;
            continue;
        }
        match b[i] {
            b'"' => {
                in_str = false;
                i += 1;
            }
            b'\\' => {
                if i + 1 >= b.len() {
                    i += 1;
                    continue;
                }
                if b[i + 1] == b'u'
                    && i + 6 <= b.len()
                    && let Some(code) = parse_hex4(&b[i + 2..i + 6])
                {
                    if (0xD800..=0xDBFF).contains(&code) {
                        // High surrogate: keep only if followed by a low surrogate `\uDC00..\uDFFF`.
                        if i + 12 <= b.len()
                            && b[i + 6] == b'\\'
                            && b[i + 7] == b'u'
                            && let Some(low) = parse_hex4(&b[i + 8..i + 12])
                            && (0xDC00..=0xDFFF).contains(&low)
                        {
                            i += 12;
                            continue;
                        }
                        let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
                        buf.push_str(&input[copied..i]);
                        buf.push_str("\\ufffd");
                        i += 6;
                        copied = i;
                        continue;
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
                        buf.push_str(&input[copied..i]);
                        buf.push_str("\\ufffd");
                        i += 6;
                        copied = i;
                        continue;
                    }
                    i += 6;
                    continue;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }

    match out {
        None => Cow::Borrowed(input),
        Some(mut buf) => {
            buf.push_str(&input[copied..]);
            Cow::Owned(buf)
        }
    }
}

fn is_json_delim(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}' | b':')
}

/// Replace bare non-standard `NaN`, `Infinity`, `-Infinity`, and overflowing numbers outside
/// JSON strings with `null` so `serde_json` parses Python-written JSON rows without aborting.
fn sanitize_nonstandard_tokens(input: &str) -> Cow<'_, str> {
    let b = input.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;
    let mut in_str = false;

    while i < b.len() {
        if in_str {
            if b[i] == b'\\' {
                i = (i + 2).min(b.len());
            } else {
                if b[i] == b'"' {
                    in_str = false;
                }
                i += 1;
            }
            continue;
        }
        if b[i] == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        let prev_ok = i == 0 || is_json_delim(b[i - 1]) || matches!(b[i - 1], b'[' | b'{');
        if prev_ok {
            let special = if input[i..].starts_with("NaN") {
                Some(3)
            } else if input[i..].starts_with("Infinity") {
                Some(8)
            } else if input[i..].starts_with("-Infinity") {
                Some(9)
            } else {
                None
            };
            if let Some(len) = special
                && (i + len == b.len() || is_json_delim(b[i + len]))
            {
                let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
                buf.push_str(&input[copied..i]);
                buf.push_str("null");
                i += len;
                copied = i;
                continue;
            }
            if b[i] == b'-' || b[i].is_ascii_digit() {
                let start = i;
                let mut j = i;
                while j < b.len() && !is_json_delim(b[j]) {
                    j += 1;
                }
                let tok = &input[start..j];
                // Only touch tokens that look like valid JSON numbers but overflow f64/u64/i64.
                if tok.len() >= 5
                    && tok.bytes().all(|c| {
                        c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E')
                    })
                    && serde_json::from_str::<serde_json::Number>(tok).is_err()
                {
                    let is_num_shape = {
                        let rest = tok.strip_prefix('-').unwrap_or(tok);
                        rest.bytes().next().is_some_and(|c| c.is_ascii_digit())
                            && (rest.bytes().all(|c| c.is_ascii_digit())
                                || rest.contains('e')
                                || rest.contains('E')
                                || rest.contains('.'))
                    };
                    if is_num_shape {
                        let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
                        buf.push_str(&input[copied..start]);
                        buf.push_str("null");
                        i = j;
                        copied = i;
                        continue;
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }

    match out {
        None => Cow::Borrowed(input),
        Some(mut buf) => {
            buf.push_str(&input[copied..]);
            Cow::Owned(buf)
        }
    }
}

/// Parse JSON with lone-surrogate sanitization (`\udXXX` -> U+FFFD) and lenient handling of
/// `NaN`, `Infinity`, `-Infinity`, and overflowing numbers.
pub fn loads_lenient(input: &str) -> Result<Value, SmError> {
    let s1 = sanitize_json_surrogates(input);
    match serde_json::from_str::<Value>(&s1) {
        Ok(v) => Ok(v),
        Err(first_err) => {
            let s2 = sanitize_nonstandard_tokens(&s1);
            if matches!(s2, Cow::Owned(_))
                && let Ok(v) = serde_json::from_str::<Value>(&s2)
            {
                return Ok(v);
            }
            Err(SmError::new(
                Base::Value,
                "JSONDecodeError",
                first_err.to_string(),
            ))
        }
    }
}

/// Parse strict RFC 8259 JSON via `serde_json` (rejects lone surrogates, `NaN`, `1e999`).
pub fn loads_strict(input: &str) -> Result<Value, SmError> {
    serde_json::from_str::<Value>(input)
        .map_err(|e| SmError::new(Base::Value, "JSONDecodeError", e.to_string()))
}

/// Encode a single JSON string literal (with optional ASCII escaping).
pub fn encode_json_str(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if !ensure_ascii || (' '..='~').contains(&c) => out.push(c),
            c => {
                let n = c as u32;
                if n < 0x10000 {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    let v = n - 0x10000;
                    out.push_str(&format!(
                        "\\u{:04x}\\u{:04x}",
                        0xd800 | (v >> 10),
                        0xdc00 | (v & 0x3ff)
                    ));
                }
            }
        }
    }
    out.push('"');
}

struct SpacedFormatter;

impl serde_json::ser::Formatter for SpacedFormatter {
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }
}

/// Serialize a `serde_json::Value` to one-line UTF-8 JSON with `", "` and `": "` separators.
pub fn dumps_spaced(v: &Value) -> String {
    let mut buf = Vec::new();
    let mut ser = Serializer::with_formatter(&mut buf, SpacedFormatter);
    v.serialize(&mut ser).expect("serde_json::Value serializes");
    String::from_utf8(buf).expect("serde_json emits valid UTF-8")
}

fn write_value_custom(v: &Value, ensure_ascii: bool, sort_keys: bool, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&format_float(f));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => encode_json_str(s, ensure_ascii, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value_custom(item, ensure_ascii, sort_keys, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            if sort_keys {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            for (i, (k, val)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                encode_json_str(k, ensure_ascii, out);
                out.push_str(": ");
                write_value_custom(val, ensure_ascii, sort_keys, out);
            }
            out.push('}');
        }
    }
}

/// Serialize a `serde_json::Value` to one-line ASCII-escaped JSON with `", "` and `": "`.
pub fn dumps_ascii(v: &Value) -> String {
    let mut out = String::new();
    write_value_custom(v, true, false, &mut out);
    out
}

/// Serialize a `serde_json::Value` to one-line ASCII-escaped JSON with sorted object keys.
pub fn dumps_sorted_ascii(v: &Value) -> String {
    let mut out = String::new();
    write_value_custom(v, true, true, &mut out);
    out
}

/// Python-style truthiness of a `serde_json::Value` (0, 0.0, "", [], {}, false, null are falsy).
pub fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn json_py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                format_float(f)
            } else {
                n.to_string()
            }
        }
        Value::String(s) => quote_str(s),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(json_py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, val)| format!("{}: {}", quote_str(k), json_py_repr(val)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Python-style `str(v)` of a `serde_json::Value` (so import bodies remain byte-identical).
pub fn json_py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => json_py_repr(other),
    }
}

/// Python-style type name for error messages on JSON values.
pub fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() && n.as_i64().is_none() && n.as_u64().is_none() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn surrogate_sanitizer_replaces_lone_surrogates_and_keeps_valid_pairs() {
        assert_eq!(
            loads_lenient(r#"{"prompt":"a\ud83dz"}"#).unwrap()["prompt"],
            "a\u{fffd}z"
        );
        assert_eq!(
            loads_lenient(r#"{"prompt":"a\udc80z"}"#).unwrap()["prompt"],
            "a\u{fffd}z"
        );
        // Valid UTF-16 surrogate pair for 🚀 (U+1F680) stays intact.
        assert_eq!(
            loads_lenient(r#"{"prompt":"a\ud83d\ude80z"}"#).unwrap()["prompt"],
            "a🚀z"
        );
        // Escaped backslash before u is literal text, not a surrogate escape.
        assert_eq!(
            loads_lenient(r#"{"prompt":"a\\ud83dz"}"#).unwrap()["prompt"],
            r"a\ud83dz"
        );
        // Strict loader rejects lone surrogates.
        assert_eq!(
            loads_strict(r#"{"prompt":"a\udc80z"}"#).unwrap_err().class,
            "JSONDecodeError"
        );
    }

    #[test]
    fn lenient_loader_handles_nan_infinity_and_overflowing_numbers() {
        let v =
            loads_lenient(r#"{"a": NaN, "b": Infinity, "c": -Infinity, "d": 1e999, "ok": "x"}"#)
                .unwrap();
        assert_eq!(
            v,
            json!({"a": null, "b": null, "c": null, "d": null, "ok": "x"})
        );
        let big = format!(r#"{{"until": 1{}}}"#, "0".repeat(400));
        assert_eq!(loads_lenient(&big).unwrap(), json!({"until": null}));
    }

    #[test]
    fn spaced_and_ascii_formatters() {
        let v = json!({"b": "café", "a": [1, true, null]});
        assert_eq!(dumps_spaced(&v), r#"{"b": "café", "a": [1, true, null]}"#);
        assert_eq!(
            dumps_ascii(&v),
            r#"{"b": "caf\u00e9", "a": [1, true, null]}"#
        );
        assert_eq!(
            dumps_sorted_ascii(&v),
            r#"{"a": [1, true, null], "b": "caf\u00e9"}"#
        );
    }
}
