// SPDX-License-Identifier: GPL-2.0
//! The bits of Python's text handling the generator's output depends on.
//!
//! The tools were first written in Python, and what they accept is defined by
//! what Python's `str` methods and `re` classes accept. These helpers pin
//! that down in one place, so the parsers read like their specification.

use super::json::Json;

/// `str.isspace()` for one character. Rust's `char::is_whitespace` leaves
/// out the four ASCII separator controls that Python counts.
pub fn is_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

/// `\w` in a Python `str` pattern.
pub fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// `str.split()` with no argument.
pub fn split(text: &str) -> impl Iterator<Item = &str> {
    text.split(is_space).filter(|word| !word.is_empty())
}

/// `str.strip()` with no argument.
pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `str.splitlines()`.
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let is_break = matches!(
            ch,
            '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&text[start..at]);
        start = at + ch.len_utf8();
        if ch == '\r' {
            if let Some(&(_, '\n')) = chars.peek() {
                chars.next();
                start += 1;
            }
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// The length of the `[A-Za-z_][A-Za-z0-9_]*` prefix of `chars`, 0 if none.
pub fn identifier_len(chars: &[char]) -> usize {
    match chars.first() {
        Some(first) if first.is_ascii_alphabetic() || *first == '_' => {}
        _ => return 0,
    }
    chars.iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').count()
}

/// Whether all of `text` is `[A-Za-z_][A-Za-z0-9_]*`.
pub fn is_identifier(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    !chars.is_empty() && identifier_len(&chars) == chars.len()
}

/// Whether all of `text` is `[0-9]+`.
pub fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `repr()` of a string, as Python shows it in an error message.
pub fn repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            ' '..='~' => out.push(ch),
            // Approximates str.isprintable() without Unicode tables: controls
            // and the non-ASCII spaces are escaped, everything else is shown.
            c if c.is_control() || c.is_whitespace() || (c as u32) < 0x20 => {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            _ => out.push(ch),
        }
    }
    out.push(quote);
    out
}

/// `repr()` of a float: the shortest digits that round-trip, in fixed
/// notation for exponents from -4 up to 15 and scientific otherwise.
pub fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-inf".into() } else { "inf".into() };
    }
    // Rust's {:e} gives the same shortest digits, as d[.ddd]e<exp>.
    let formatted = format!("{:e}", value.abs());
    let (mantissa, exponent) = formatted.split_once('e').expect("{:e} always has an exponent");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let exponent: i32 = exponent.parse().expect("{:e} exponent is an integer");
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let body = if (-4..16).contains(&exponent) {
        if exponent >= 0 {
            let point = exponent as usize + 1;
            let mut whole: String = digits.chars().take(point).collect();
            while whole.len() < point {
                whole.push('0');
            }
            let fraction: String = digits.chars().skip(point).collect();
            format!("{whole}.{}", if fraction.is_empty() { "0" } else { &fraction })
        } else {
            format!("0.{}{digits}", "0".repeat((-exponent - 1) as usize))
        }
    } else {
        let (first, rest) = digits.split_at(1);
        let point = if rest.is_empty() { String::new() } else { format!(".{rest}") };
        let exp_sign = if exponent < 0 { '-' } else { '+' };
        format!("{first}{point}e{exp_sign}{:02}", exponent.abs())
    };
    format!("{sign}{body}")
}

/// `repr()` of a JSON value as Python holds it after `json.load`.
pub fn value_repr(value: &Json) -> String {
    match value {
        Json::Str(text) => repr(text),
        Json::Array(items) => {
            let items: Vec<String> = items.iter().map(value_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Json::Object(pairs) => {
            let pairs: Vec<String> = pairs.iter().map(|(k, v)| format!("{}: {}", repr(k), value_repr(v))).collect();
            format!("{{{}}}", pairs.join(", "))
        }
        other => to_str(other),
    }
}

/// `str()` of a JSON value: what an f-string or `str(value)` produces.
pub fn to_str(value: &Json) -> String {
    match value {
        Json::Null => "None".into(),
        Json::Bool(true) => "True".into(),
        Json::Bool(false) => "False".into(),
        Json::Int(number) => number.to_string(),
        Json::Float(number) => float_repr(*number),
        Json::Str(text) => text.clone(),
        Json::Array(_) | Json::Object(_) => value_repr(value),
    }
}

/// Python's truth value of a JSON value.
pub fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Int(number) => *number != 0,
        Json::Float(number) => *number != 0.0,
        Json::Str(text) => !text.is_empty(),
        Json::Array(items) => !items.is_empty(),
        Json::Object(pairs) => !pairs.is_empty(),
    }
}

/// `int(value)` for a JSON value: numbers as they are, strings parsed.
pub fn to_int(value: &Json) -> Result<i64, String> {
    let bad = || format!("invalid literal for an integer: {}", value_repr(value));
    match value {
        Json::Int(number) => i64::try_from(*number).map_err(|_| bad()),
        Json::Bool(flag) => Ok(*flag as i64),
        Json::Float(number) if number.is_finite() => Ok(number.trunc() as i64),
        Json::Str(text) => strip(text).parse::<i64>().map_err(|_| bad()),
        _ => Err(bad()),
    }
}

/// `int(text, 8)`: octal digits, with or without Python's `0o` prefix.
pub fn octal(text: &str) -> Result<u32, String> {
    let stripped = strip(text);
    let digits = stripped
        .strip_prefix("0o")
        .or_else(|| stripped.strip_prefix("0O"))
        .unwrap_or(stripped);
    u32::from_str_radix(digits, 8)
        .ok()
        .filter(|_| is_digits(digits))
        .ok_or_else(|| format!("invalid octal number: {}", repr(text)))
}
