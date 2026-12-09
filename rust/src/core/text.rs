//! Native std string and float formatting helpers.

use crate::error::{Base, SmError};

/// Plane-16 range used for non-UTF-8 byte stand-ins (`0x10FD80..=0x10FDFF`).
pub const STAND_IN_BASE: u32 = 0x10_FD00;

/// Reject any plane-16 surrogate stand-in bytes with a `UnicodeEncodeError`, else return UTF-8 bytes.
pub fn check_utf8(s: &str) -> Result<Vec<u8>, SmError> {
    let chars: Vec<char> = s.chars().collect();
    let is_standin = |c: char| (STAND_IN_BASE + 0x80..=STAND_IN_BASE + 0xFF).contains(&(c as u32));
    if let Some(start) = chars.iter().position(|&c| is_standin(c)) {
        let mut end = start + 1;
        while end < chars.len() && is_standin(chars[end]) {
            end += 1;
        }
        let msg = if end == start + 1 {
            let b = (chars[start] as u32 - STAND_IN_BASE) as u8;
            format!(
                "'utf-8' codec can't encode character '\\udc{b:02x}' in position {start}: surrogates not allowed"
            )
        } else {
            format!(
                "'utf-8' codec can't encode characters in position {start}-{}: surrogates not allowed",
                end - 1
            )
        };
        return Err(SmError::new(Base::Value, "UnicodeEncodeError", msg));
    }
    Ok(s.as_bytes().to_vec())
}

/// Word character matching Rust std Unicode alphanumeric plus `_`.
pub fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Slice `s` by Unicode scalar indices `[start..end]`, supporting negative indices.
pub fn char_slice(s: &str, start: Option<isize>, end: Option<isize>) -> &str {
    let n = s.chars().count() as isize;
    let fix = |i: isize| if i < 0 { (i + n).max(0) } else { i.min(n) };
    let a = start.map_or(0, fix);
    let b = end.map_or(n, fix);
    if a >= b {
        return "";
    }
    let byte = |i: isize| s.char_indices().nth(i as usize).map_or(s.len(), |(p, _)| p);
    &s[byte(a)..byte(b)]
}

/// Split lines on `\r\n`, `\r`, or `\n` (and Unicode line breaks); a trailing break adds no empty line.
pub fn splitlines(s: &str, keepends: bool) -> Vec<&str> {
    let is_break = |c: char| {
        matches!(
            c,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    };
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if !is_break(c) {
            continue;
        }
        let mut end = i + c.len_utf8();
        if c == '\r' && it.peek().is_some_and(|&(_, n)| n == '\n') {
            it.next();
            end += 1;
        }
        out.push(if keepends {
            &s[start..end]
        } else {
            &s[start..i]
        });
        start = end;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn push_escaped_char(c: char, quote: char, out: &mut String) {
    // Preserve formatting of plane-16 surrogateescape stand-ins (0x10FD80..=0x10FDFF)
    // while cli/ still decodes argv with surrogateescape.
    let cp = c as u32;
    if (0x10_FD80..=0x10_FDFF).contains(&cp) {
        out.push_str(&format!("\\udc{:02x}", cp - 0x10_FD00));
        return;
    }
    match c {
        '\\' => out.push_str("\\\\"),
        '\t' => out.push_str("\\t"),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        c if c == quote => {
            out.push('\\');
            out.push(c);
        }
        c if cp < 0x20 || c == '\x7f' => out.push_str(&format!("\\x{cp:02x}")),
        c if c.is_ascii() || !c.is_control() => out.push(c),
        _ if cp < 0x100 => out.push_str(&format!("\\x{cp:02x}")),
        _ if cp < 0x10000 => out.push_str(&format!("\\u{cp:04x}")),
        _ => out.push_str(&format!("\\U{cp:08x}")),
    }
}

/// Single-quoted (or double-quoted if containing `'`) string representation for error messages.
pub fn quote_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        push_escaped_char(c, quote, &mut out);
    }
    out.push(quote);
    out
}

/// `quote_str` over raw OS bytes, formatting non-UTF-8 bytes as `\udcXX`.
pub fn quote_bytes(bytes: &[u8]) -> String {
    let has_single = bytes.contains(&b'\'');
    let has_double = bytes.contains(&b'"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push(quote);
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(tail) => {
                for c in tail.chars() {
                    push_escaped_char(c, quote, &mut out);
                }
                break;
            }
            Err(e) => {
                let (good, bad) = rest.split_at(e.valid_up_to());
                for c in std::str::from_utf8(good)
                    .expect("valid utf-8 prefix")
                    .chars()
                {
                    push_escaped_char(c, quote, &mut out);
                }
                let n = e.error_len().unwrap_or(bad.len());
                for &b in &bad[..n] {
                    out.push_str(&format!("\\udc{b:02x}"));
                }
                rest = &bad[n..];
            }
        }
    }
    out.push(quote);
    out
}

/// Round a finite float half-to-even to `n` decimal places (`n >= 0`).
pub fn round_ndigits(x: f64, n: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.n$}").parse().unwrap_or(x)
}

fn float_digits(spec: &str) -> (String, i32) {
    let (mant, exp) = spec.split_once('e').expect("scientific format");
    let mant = mant.trim_start_matches('-');
    let mut d: String = mant.chars().filter(|&c| c != '.').collect();
    while d.len() > 1 && d.ends_with('0') {
        d.pop();
    }
    let exp: i32 = exp.parse().expect("exponent");
    (d, exp + 1)
}

fn float_exp_form(d: &str, decpt: i32) -> String {
    let e = decpt - 1;
    let mut s = d[..1].to_string();
    if d.len() > 1 {
        s.push('.');
        s.push_str(&d[1..]);
    }
    let sign = if e < 0 { '-' } else { '+' };
    s.push_str(&format!("e{sign}{:02}", e.abs()));
    s
}

/// Shortest round-trip float string (`1.0`, `1e+16`, `nan`, `inf`, `-inf`).
pub fn format_float(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x == f64::INFINITY {
        return "inf".into();
    }
    if x == f64::NEG_INFINITY {
        return "-inf".into();
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{sign}0.0");
    }
    let raw = format!("{:e}", x.abs());
    let n = raw
        .split_once('e')
        .map_or(0, |(m, _)| m.chars().filter(char::is_ascii_digit).count());
    let even = format!("{:.prec$e}", x.abs(), prec = n.saturating_sub(1));
    let best = if even.parse::<f64>() == Ok(x.abs()) {
        even
    } else {
        raw
    };
    let (d, decpt) = float_digits(&best);
    let body = if decpt <= -4 || decpt > 16 {
        float_exp_form(&d, decpt)
    } else if decpt <= 0 {
        format!("0.{}{d}", "0".repeat((-decpt) as usize))
    } else if decpt as usize >= d.len() {
        format!("{d}{}.0", "0".repeat(decpt as usize - d.len()))
    } else {
        format!("{}.{}", &d[..decpt as usize], &d[decpt as usize..])
    };
    format!("{sign}{body}")
}

/// Format float with 6 significant digits, dropping trailing zeros (`1.0` -> `"1"`).
pub fn format_g(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x == f64::INFINITY {
        return "inf".into();
    }
    if x == f64::NEG_INFINITY {
        return "-inf".into();
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{sign}0");
    }
    let (d, decpt) = float_digits(&format!("{:.5e}", x.abs()));
    let body = if decpt <= -4 || decpt > 6 {
        float_exp_form(&d, decpt)
    } else if decpt <= 0 {
        format!("0.{}{d}", "0".repeat((-decpt) as usize))
    } else if decpt as usize >= d.len() {
        format!("{d}{}", "0".repeat(decpt as usize - d.len()))
    } else {
        format!("{}.{}", &d[..decpt as usize], &d[decpt as usize..])
    };
    format!("{sign}{body}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_slice_handles_positive_negative_and_utf8() {
        assert_eq!(char_slice("héllo", None, Some(2)), "hé");
        assert_eq!(char_slice("héllo", Some(-2), None), "lo");
        assert_eq!(char_slice("héllo", Some(3), Some(2)), "");
        assert_eq!(char_slice("héllo", Some(0), Some(99)), "héllo");
    }

    #[test]
    fn quote_str_and_bytes() {
        assert_eq!(quote_str("abc"), "'abc'");
        assert_eq!(quote_str("a'b"), "\"a'b\"");
        assert_eq!(quote_str("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(quote_bytes(b"/tmp/\xff/q"), "'/tmp/\\udcff/q'");
    }

    #[test]
    fn round_ndigits_half_to_even() {
        assert_eq!(round_ndigits(1.23456, 4), 1.2346);
        assert_eq!(round_ndigits(2.5, 0), 2.0);
        assert!(round_ndigits(f64::NAN, 2).is_nan());
    }
}
