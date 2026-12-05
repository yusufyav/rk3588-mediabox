//! The Python semantics the worker's contract was written in.
//!
//! The worker replaces a Python service, and what it answers was defined by
//! Python's own conversions: `str.strip()`, `int()`, `float()`, `Fraction`,
//! truthiness, `format(x, "g")`, `json.dumps`, `urllib.parse`. Each one is
//! reproduced here once, so the modules above read like the code they replace
//! and nothing guesses at a conversion on its own.

use serde_json::Value;
use serde_json::ser::Formatter;
use std::io;
use unicode_normalization::UnicodeNormalization;

/// `str.isspace()` for one character. Python counts the four information
/// separators (U+001C..U+001F) as whitespace; Rust does not.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.strip()` with no argument.
pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `bool(value)` for a JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// `str(x)` of an optional value, as an f-string prints it: `None` when absent.
pub fn show<T: std::fmt::Display>(value: Option<T>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "None".to_string(),
    }
}

/// `\d+(_\d+)*` over ASCII digits.
fn is_digit_part(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('_')
        && !text.ends_with('_')
        && !text.contains("__")
        && text.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

fn split_sign(text: &str) -> (&str, &str) {
    match text.as_bytes().first() {
        Some(b'+') | Some(b'-') => text.split_at(1),
        _ => ("", text),
    }
}

/// `int(text)`: surrounding whitespace, an optional sign, decimal digits with
/// single underscores between them. A value outside `i64` is `None`.
pub fn parse_int(text: &str) -> Option<i64> {
    let (sign, digits) = split_sign(strip(text));
    if !is_digit_part(digits) {
        return None;
    }
    format!("{sign}{}", digits.replace('_', "")).parse().ok()
}

/// `float(text)`: decimal, exponent and the `inf`/`infinity`/`nan` spellings,
/// with Python's underscore rule.
pub fn parse_float(text: &str) -> Option<f64> {
    let stripped = strip(text);
    let (sign, body) = split_sign(stripped);
    let lowered = body.to_ascii_lowercase();
    if lowered == "nan" {
        return Some(f64::NAN);
    }
    if lowered == "inf" || lowered == "infinity" {
        return Some(if sign == "-" {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    if let Some(exponent) = exponent {
        let (_, digits) = split_sign(exponent);
        if !is_digit_part(digits) {
            return None;
        }
    }
    let (whole, fraction) = match mantissa.find('.') {
        Some(at) => (&mantissa[..at], Some(&mantissa[at + 1..])),
        None => (mantissa, None),
    };
    let whole_ok = whole.is_empty() || is_digit_part(whole);
    let fraction_ok = match fraction {
        Some(fraction) => fraction.is_empty() || is_digit_part(fraction),
        None => true,
    };
    let has_digits = !whole.is_empty() || fraction.is_some_and(|f| !f.is_empty());
    if !whole_ok || !fraction_ok || !has_digits {
        return None;
    }
    format!("{sign}{}", body.replace('_', "")).parse().ok()
}

/// `float(Fraction(text))`, or `None` where Python raises `ValueError` or
/// `ZeroDivisionError`. A value too large for a float is `None` as well (the
/// reference raises `OverflowError` there).
pub fn parse_fraction(text: &str) -> Option<f64> {
    let stripped = strip(text);
    let (sign, rest) = split_sign(stripped);
    // The lookahead `(?=\d|\.\d)`.
    let bytes = rest.as_bytes();
    let starts_well = match bytes.first() {
        Some(b) if b.is_ascii_digit() => true,
        Some(b'.') => bytes.get(1).is_some_and(|b| b.is_ascii_digit()),
        _ => false,
    };
    if !starts_well {
        return None;
    }
    let numerator_end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '_'))
        .unwrap_or(rest.len());
    let numerator = &rest[..numerator_end];
    if !numerator.is_empty() && !is_digit_part(numerator) {
        return None;
    }
    let tail = &rest[numerator_end..];

    // `\s*/\s*denominator`
    let after_space = tail.trim_start_matches(is_space);
    if let Some(denominator) = after_space.strip_prefix('/') {
        let denominator = denominator.trim_start_matches(is_space);
        if numerator.is_empty() || !is_digit_part(denominator) {
            return None;
        }
        let numerator = numerator.replace('_', "");
        let denominator = denominator.replace('_', "");
        if denominator.bytes().all(|b| b == b'0') {
            return None;
        }
        let value = divide(&numerator, &denominator)?;
        return finite(if sign == "-" { -value } else { value });
    }

    // `(\.decimal)?(E exponent)?`
    let mut remaining = tail;
    let mut decimal = "";
    if let Some(after_dot) = remaining.strip_prefix('.') {
        let end = after_dot
            .find(|c: char| !(c.is_ascii_digit() || c == '_'))
            .unwrap_or(after_dot.len());
        decimal = &after_dot[..end];
        if !decimal.is_empty() && !is_digit_part(decimal) {
            return None;
        }
        remaining = &after_dot[end..];
    }
    let mut exponent = "0".to_string();
    if let Some(after_e) = remaining.strip_prefix(['e', 'E']) {
        let (exponent_sign, digits) = split_sign(after_e);
        if !is_digit_part(digits) {
            return None;
        }
        exponent = format!("{exponent_sign}{}", digits.replace('_', ""));
        remaining = "";
    }
    if !remaining.is_empty() {
        return None;
    }
    let literal = format!(
        "{sign}{}.{}e{exponent}",
        if numerator.is_empty() {
            "0".to_string()
        } else {
            numerator.replace('_', "")
        },
        if decimal.is_empty() {
            "0".to_string()
        } else {
            decimal.replace('_', "")
        },
    );
    finite(literal.parse().ok()?)
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

/// `int(a) / int(b)` for two non-negative decimal strings. Exact operands give
/// the correctly rounded quotient Python gives; operands past 2^53 are
/// rounded first, which is the one place this can differ in the last bit.
fn divide(numerator: &str, denominator: &str) -> Option<f64> {
    let exact = |digits: &str| -> Option<f64> {
        let value: u64 = digits.parse().ok()?;
        (value <= 1 << 53).then_some(value as f64)
    };
    match (exact(numerator), exact(denominator)) {
        (Some(a), Some(b)) => Some(a / b),
        _ => Some(numerator.parse::<f64>().ok()? / denominator.parse::<f64>().ok()?),
    }
}

/// The sign, shortest round-trip digits and decimal exponent of a finite,
/// non-zero float: `d.ddd × 10^exponent`.
fn shortest_digits(value: f64) -> (bool, String, i32) {
    let formatted = format!("{:e}", value.abs());
    let (mantissa, exponent) = formatted.split_once('e').unwrap_or((&formatted, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    (
        value.is_sign_negative(),
        digits,
        exponent.parse().unwrap_or(0),
    )
}

/// `repr(x)` of a float, as `json.dumps` writes it.
pub fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    let (negative, digits, exponent) = shortest_digits(value);
    let sign = if negative { "-" } else { "" };
    if (-4..16).contains(&exponent) {
        if exponent >= 0 {
            let split = (exponent + 1) as usize;
            let (whole, fraction) = if digits.len() > split {
                (digits[..split].to_string(), digits[split..].to_string())
            } else {
                (
                    format!("{digits}{}", "0".repeat(split - digits.len())),
                    "0".to_string(),
                )
            };
            format!("{sign}{whole}.{fraction}")
        } else {
            format!("{sign}0.{}{digits}", "0".repeat((-exponent - 1) as usize))
        }
    } else {
        let mantissa = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits.clone()
        };
        let exponent_sign = if exponent < 0 { "-" } else { "+" };
        format!("{sign}{mantissa}e{exponent_sign}{:02}", exponent.abs())
    }
}

/// `format(x, "g")`: six significant digits, trailing zeros dropped.
pub fn format_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }
    let scientific = format!("{value:.5e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trim = |text: &str| -> String {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            text.to_string()
        }
    };
    if (-4..6).contains(&exponent) {
        trim(&format!("{value:.*}", (5 - exponent) as usize))
    } else {
        let exponent_sign = if exponent < 0 { "-" } else { "+" };
        format!("{}e{exponent_sign}{:02}", trim(mantissa), exponent.abs())
    }
}

/// `json.dumps(value, ensure_ascii=False)`: `", "` and `": "` separators,
/// floats as Python prints them.
pub fn json_dumps(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, PythonFormatter);
    serde::Serialize::serialize(value, &mut serializer).expect("a JSON value always serializes");
    out
}

struct PythonFormatter;

impl Formatter for PythonFormatter {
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

    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(float_repr(value).as_bytes())
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        writer.write_all(float_repr(f64::from(value)).as_bytes())
    }
}

/// `urllib.parse.unquote(text)`: `%XX` decoded, the bytes read as UTF-8 with
/// U+FFFD for what is not, anything else kept as it is.
pub fn unquote(text: &str) -> String {
    if !text.contains('%') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut pending: Vec<u8> = Vec::new();
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && at + 2 < bytes.len()
            && bytes[at + 1].is_ascii_hexdigit()
            && bytes[at + 2].is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[at + 1..at + 3]).unwrap_or("00");
            pending.push(u8::from_str_radix(hex, 16).unwrap_or(0));
            at += 3;
            continue;
        }
        if !pending.is_empty() {
            out.push_str(&String::from_utf8_lossy(&pending));
            pending.clear();
        }
        let character = text[at..].chars().next().unwrap_or('\u{fffd}');
        out.push(character);
        at += character.len_utf8();
    }
    if !pending.is_empty() {
        out.push_str(&String::from_utf8_lossy(&pending));
    }
    out
}

/// What `urllib.parse.urlsplit` returns.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SplitUrl {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

/// Where `urlsplit` raises `ValueError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UrlError {
    #[error("Invalid IPv6 URL")]
    InvalidIpv6,
    #[error("IPvFuture address is invalid")]
    InvalidIpvFuture,
    #[error("An IPv4 address cannot be in brackets")]
    BracketedIpv4,
    #[error("'{0}' does not appear to be an IPv4 or IPv6 address")]
    BracketedNotAnAddress(String),
    #[error("netloc '{0}' contains invalid characters under NFKC normalization")]
    NfkcNetloc(String),
}

const SCHEME_CHARS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+-.";

/// `urllib.parse.urlsplit(url)` (Python 3.13): leading C0 controls and spaces
/// stripped, tab/CR/LF removed, bracketed hosts and the NFKC form of a
/// non-ASCII netloc checked.
pub fn urlsplit(url: &str) -> Result<SplitUrl, UrlError> {
    let cleaned: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = cleaned.as_str();
    let mut result = SplitUrl::default();
    if let Some(colon) = rest.find(':')
        && colon > 0
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest[..colon].chars().all(|c| SCHEME_CHARS.contains(c))
    {
        result.scheme = rest[..colon].to_ascii_lowercase();
        rest = &rest[colon + 1..];
    }
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        result.netloc = after[..end].to_string();
        rest = &after[end..];
        let netloc = &result.netloc;
        if netloc.contains('[') != netloc.contains(']') {
            return Err(UrlError::InvalidIpv6);
        }
        if netloc.contains('[') {
            let bracketed = netloc.split_once('[').map(|(_, b)| b).unwrap_or("");
            let host = bracketed
                .split_once(']')
                .map(|(h, _)| h)
                .unwrap_or(bracketed);
            check_bracketed_host(host)?;
        }
        check_netloc(netloc)?;
    }
    if let Some((before, fragment)) = rest.split_once('#') {
        result.fragment = fragment.to_string();
        rest = before;
    }
    if let Some((before, query)) = rest.split_once('?') {
        result.query = query.to_string();
        rest = before;
    }
    result.path = rest.to_string();
    Ok(result)
}

/// `_checknetloc`: a netloc that is not ASCII must not gain `/`, `?`, `#`, `@`
/// or `:` under NFKC, as IDNA would read it. The separators already
/// written in ASCII are taken out first, so only new ones count; the netloc
/// itself is never rewritten.
fn check_netloc(netloc: &str) -> Result<(), UrlError> {
    if netloc.is_ascii() {
        return Ok(());
    }
    let stripped: String = netloc
        .chars()
        .filter(|c| !matches!(c, '@' | ':' | '#' | '?'))
        .collect();
    let normalized: String = stripped.nfkc().collect();
    if normalized != stripped && normalized.contains(['/', '?', '#', '@', ':']) {
        return Err(UrlError::NfkcNetloc(netloc.to_string()));
    }
    Ok(())
}

fn check_bracketed_host(host: &str) -> Result<(), UrlError> {
    if let Some(future) = host.strip_prefix('v') {
        let valid = future.split_once('.').is_some_and(|(version, rest)| {
            !version.is_empty()
                && version.bytes().all(|b| b.is_ascii_hexdigit())
                && !rest.is_empty()
        });
        return if valid {
            Ok(())
        } else {
            Err(UrlError::InvalidIpvFuture)
        };
    }
    match crate::security::parse_ip(host) {
        Some(crate::security::IpLiteral::V6 { .. }) => Ok(()),
        Some(crate::security::IpLiteral::V4(_)) => Err(UrlError::BracketedIpv4),
        None => Err(UrlError::BracketedNotAnAddress(host.to_string())),
    }
}

impl SplitUrl {
    /// `SplitResult.hostname`: no userinfo, no port, no brackets, lower case
    /// up to an IPv6 zone.
    pub fn hostname(&self) -> Option<String> {
        let hostinfo = self
            .netloc
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(&self.netloc);
        let hostname = match hostinfo.split_once('[') {
            Some((_, bracketed)) => bracketed
                .split_once(']')
                .map(|(h, _)| h)
                .unwrap_or(bracketed),
            None => hostinfo.split_once(':').map(|(h, _)| h).unwrap_or(hostinfo),
        };
        if hostname.is_empty() {
            return None;
        }
        Some(match hostname.split_once('%') {
            Some((host, zone)) => format!("{}%{zone}", host.to_lowercase()),
            None => hostname.to_lowercase(),
        })
    }

    /// `urlunsplit((scheme, netloc, "", "", ""))` for a URL that has a
    /// network location, which is the only way the worker asks for it.
    pub fn origin(&self) -> String {
        let url = if self.netloc.is_empty() {
            String::new()
        } else {
            format!("//{}", self.netloc)
        };
        if self.scheme.is_empty() {
            url
        } else {
            format!("{}:{url}", self.scheme)
        }
    }
}

/// `urllib.parse.quote(text, safe=safe)`: UTF-8, letters, digits and `_.-~`
/// kept, and whatever `safe` names.
pub fn quote(text: &str, safe: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        let character = byte as char;
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'_' | b'.' | b'-' | b'~')
            || (byte.is_ascii() && safe.contains(character))
        {
            out.push(character);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `urllib.parse.quote_plus(text, safe="")`: as [`quote`], a space as `+`.
pub fn quote_plus(text: &str) -> String {
    text.split(' ')
        .map(|part| quote(part, ""))
        .collect::<Vec<_>>()
        .join("+")
}

/// `urllib.parse.urlencode(pairs)` for string pairs.
pub fn urlencode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{}={}", quote_plus(name), quote_plus(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// `urllib.parse.parse_qs(query, keep_blank_values=True)`: names in the
/// order they first appear, each with every value it was given.
pub fn parse_qs(query: &str) -> Vec<(String, Vec<String>)> {
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    for field in query.split('&') {
        if field.is_empty() {
            continue;
        }
        let (name, value) = field.split_once('=').unwrap_or((field, ""));
        let name = unquote(&name.replace('+', " "));
        let value = unquote(&value.replace('+', " "));
        match found.iter_mut().find(|(known, _)| *known == name) {
            Some((_, values)) => values.push(value),
            None => found.push((name, vec![value])),
        }
    }
    found
}

/// `json.dumps(value)` with its defaults: `ensure_ascii=True`, so every
/// character past ASCII is a `\uXXXX` escape.
pub fn json_dumps_ascii(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let mut serializer =
        serde_json::Serializer::with_formatter(&mut out, AsciiFormatter { compact: false });
    serde::Serialize::serialize(value, &mut serializer).expect("a JSON value always serializes");
    out
}

/// `json.dump(value, separators=(",", ":"))`: ASCII, no spaces.
pub fn json_dumps_compact_ascii(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let mut serializer =
        serde_json::Serializer::with_formatter(&mut out, AsciiFormatter { compact: true });
    serde::Serialize::serialize(value, &mut serializer).expect("a JSON value always serializes");
    out
}

struct AsciiFormatter {
    compact: bool,
}

impl Formatter for AsciiFormatter {
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        match (first, self.compact) {
            (true, _) => Ok(()),
            (false, true) => writer.write_all(b","),
            (false, false) => writer.write_all(b", "),
        }
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        match (first, self.compact) {
            (true, _) => Ok(()),
            (false, true) => writer.write_all(b","),
            (false, false) => writer.write_all(b", "),
        }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(if self.compact { b":" } else { b": " })
    }

    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(float_repr(value).as_bytes())
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        writer.write_all(float_repr(f64::from(value)).as_bytes())
    }

    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        for character in fragment.chars() {
            if character.is_ascii() {
                writer.write_all(&[character as u8])?;
            } else {
                let mut units = [0u16; 2];
                for unit in character.encode_utf16(&mut units) {
                    write!(writer, "\\u{unit:04x}")?;
                }
            }
        }
        Ok(())
    }
}

/// `str(value)` for a JSON number: an integer as written, a float as
/// `repr`.
pub fn number_text(number: &serde_json::Number) -> String {
    match number.as_f64() {
        Some(value) if !(number.is_i64() || number.is_u64()) => float_repr(value),
        _ => number.to_string(),
    }
}

/// `int(value)` for what a JSON document holds, `None` where Python raises
/// (`TypeError` or `ValueError`): a bool is 0 or 1, a float is truncated, a
/// string is parsed.
pub fn int_of(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().map(|big| big.min(i64::MAX as u64) as i64))
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }),
        Value::String(text) => parse_int(text),
        _ => None,
    }
}

/// `float(value)` for what a JSON document holds, `None` where Python raises.
pub fn float_of(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => parse_float(text),
        _ => None,
    }
}

/// `str(value)` for a JSON value: a string as it is, a number as Python
/// prints it, `True`/`False`/`None`. A list or an object is written as JSON
/// (Python wrote its own repr there; no record carries one).
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number_text(number),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => String::from_utf8_lossy(&json_dumps(other)).into_owned(),
    }
}

/// `repr(text)` for a string.
pub fn repr_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strip_follows_python_whitespace() {
        assert_eq!(strip(" \t x \u{1f}\u{a0}"), "x");
        assert_eq!(
            strip("\u{200b}x"),
            "\u{200b}x",
            "a zero-width space is not whitespace in Python"
        );
    }

    #[test]
    fn int_follows_python() {
        assert_eq!(parse_int(" 12 "), Some(12));
        assert_eq!(parse_int("+007"), Some(7));
        assert_eq!(parse_int("-1_000"), Some(-1000));
        for bad in ["", "1__0", "_1", "1_", "1.0", "x", "0x10", "1 2"] {
            assert_eq!(parse_int(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn float_follows_python() {
        assert_eq!(parse_float("6343.520000"), Some(6343.52));
        assert_eq!(parse_float(" 1e3 "), Some(1000.0));
        assert_eq!(parse_float("1."), Some(1.0));
        assert_eq!(parse_float(".5"), Some(0.5));
        assert_eq!(parse_float("1_0.2_5"), Some(10.25));
        assert_eq!(parse_float("-Infinity"), Some(f64::NEG_INFINITY));
        assert!(parse_float("NaN").is_some_and(f64::is_nan));
        for bad in [
            "",
            ".",
            "e5",
            "1e",
            "not-a-number",
            "1__0",
            "0x1p3",
            "1.5.2",
        ] {
            assert_eq!(parse_float(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn fraction_follows_python() {
        assert_eq!(parse_fraction("24000/1001"), Some(24000.0 / 1001.0));
        assert_eq!(parse_fraction("35400/50000"), Some(0.708));
        assert_eq!(parse_fraction("50/10000"), Some(0.005));
        assert_eq!(parse_fraction("3 / 4"), Some(0.75));
        assert_eq!(parse_fraction("-1/2"), Some(-0.5));
        assert_eq!(parse_fraction("23.976"), Some(23.976));
        assert_eq!(parse_fraction("1e3"), Some(1000.0));
        assert_eq!(parse_fraction(".5"), Some(0.5));
        for bad in [
            "1/0", "0/0", "/2", "1.5/2", "inf", "nan", "x", "1/", "1/-2", "",
        ] {
            assert_eq!(parse_fraction(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn floats_print_as_python_repr() {
        let cases = [
            (1000.0, "1000.0"),
            (0.005, "0.005"),
            (6343.52, "6343.52"),
            (0.0001, "0.0001"),
            (1e-5, "1e-05"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (123456789012345.6, "123456789012345.6"),
            (-2.5, "-2.5"),
            (0.1, "0.1"),
        ];
        for (value, expected) in cases {
            assert_eq!(float_repr(value), expected);
        }
        assert_eq!(float_repr(24000.0 / 1001.0), "23.976023976023978");
    }

    #[test]
    fn g_format_follows_python() {
        for (value, expected) in [
            (25.0, "25"),
            (0.5, "0.5"),
            (60.0, "60"),
            (1.0, "1"),
            (123456.0, "123456"),
            (1234567.0, "1.23457e+06"),
            (0.00001, "1e-05"),
            (2.5000001, "2.5"),
        ] {
            assert_eq!(format_g(value), expected);
        }
    }

    #[test]
    fn json_is_written_with_pythons_separators() {
        let value = json!({"b": [1, 2.0, "ş"], "a": {"x": null}});
        assert_eq!(
            String::from_utf8(json_dumps(&value)).unwrap(),
            r#"{"b": [1, 2.0, "ş"], "a": {"x": null}}"#
        );
    }

    #[test]
    fn unquote_follows_python() {
        assert_eq!(unquote("ntld-1968"), "ntld-1968");
        assert_eq!(unquote("a%20b"), "a b");
        assert_eq!(unquote("%C5%9F"), "ş");
        assert_eq!(unquote("%zz%2"), "%zz%2");
        assert_eq!(unquote("%ff"), "\u{fffd}");
        assert_eq!(unquote("ş%41"), "şA");
    }

    #[test]
    fn urlsplit_follows_python() {
        let split = urlsplit("HTTPS://User@Example.COM:8080/a b?c=d#e").unwrap();
        assert_eq!(split.scheme, "https");
        assert_eq!(split.netloc, "User@Example.COM:8080");
        assert_eq!(split.path, "/a b");
        assert_eq!(split.query, "c=d");
        assert_eq!(split.fragment, "e");
        assert_eq!(split.hostname().as_deref(), Some("example.com"));
        assert_eq!(split.origin(), "https://User@Example.COM:8080");

        assert_eq!(urlsplit("  \x00http://h/x").unwrap().scheme, "http");
        assert_eq!(urlsplit("ht\ttp://h/x").unwrap().scheme, "http");
        assert_eq!(
            urlsplit("magnet:?xt=urn:btih:abc").unwrap().scheme,
            "magnet"
        );
        assert_eq!(urlsplit("file:///opt/a.mkv").unwrap().path, "/opt/a.mkv");
        assert_eq!(urlsplit("/media/status?").unwrap().path, "/media/status");
        assert_eq!(urlsplit("//x/media/status").unwrap().path, "/media/status");
        assert_eq!(
            urlsplit("http://[::1]:80/").unwrap().hostname().as_deref(),
            Some("::1")
        );
        assert_eq!(
            urlsplit("http://[FE80::1%Eth0]/")
                .unwrap()
                .hostname()
                .as_deref(),
            Some("fe80::1%Eth0")
        );
        assert_eq!(urlsplit("http://[::1/").unwrap_err(), UrlError::InvalidIpv6);
        assert_eq!(
            urlsplit("http://[127.0.0.1]/").unwrap_err(),
            UrlError::BracketedIpv4
        );
        assert!(urlsplit("http://[nothost]/").is_err());
        assert!(urlsplit("http://[v1.x]/").is_ok());
        assert_eq!(urlsplit("1http://h").unwrap().scheme, "");
    }

    #[test]
    fn truthiness_follows_python() {
        for (value, expected) in [
            (json!(0), false),
            (json!(1), true),
            (json!(0.0), false),
            (json!(""), false),
            (json!("0"), true),
            (json!([]), false),
            (json!({}), false),
            (json!(null), false),
        ] {
            assert_eq!(truthy(&value), expected, "{value}");
        }
    }
}
