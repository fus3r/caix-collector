//! JSON for signed pilot snapshots and Claude's settings file.
use crate::{Result, invalid};
use std::collections::BTreeMap;
use std::fmt::Write;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Value>),
    Object(Object),
}

pub(crate) type Object = BTreeMap<String, Value>;

impl Value {
    pub(crate) fn object(&self) -> Option<&Object> {
        match self {
            Self::Object(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn float(value: f64) -> Self {
        Self::Number(format!("{value:e}"))
    }

    pub(crate) fn integer(value: usize) -> Self {
        Self::Number(value.to_string())
    }

    pub(crate) fn optional_string(value: Option<String>) -> Self {
        value.map_or(Self::Null, Self::String)
    }

    pub(crate) fn finite_number(&self) -> Option<f64> {
        let Self::Number(raw) = self else { return None };
        raw.parse::<f64>().ok().filter(|number| number.is_finite())
    }

    pub(crate) fn unsigned_integer(&self) -> Option<usize> {
        let Self::Number(raw) = self else { return None };
        if raw == "-0" { Some(0) } else { raw.parse().ok() }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

pub(crate) fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(fields.into_iter().map(|(name, value)| (name.to_owned(), value)).collect())
}

struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.rest.as_bytes().first().copied()
    }

    fn space(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\n', '\r', '\t']);
    }

    fn take(&mut self, prefix: &str) -> Option<()> {
        self.rest = self.rest.strip_prefix(prefix)?;
        Some(())
    }

    fn sequence<T>(
        &mut self,
        end: &str,
        mut item: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        self.space();
        let mut items = Vec::new();
        if self.take(end).is_some() {
            return Some(items);
        }
        loop {
            self.space();
            items.push(item(self)?);
            self.space();
            if self.take(end).is_some() {
                return Some(items);
            }
            self.take(",")?;
        }
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth == 128 {
            return None;
        }
        self.space();
        Some(match self.peek()? {
            b'n' => { self.take("null")?; Value::Null }
            b't' => { self.take("true")?; Value::Bool(true) }
            b'f' => { self.take("false")?; Value::Bool(false) }
            b'"' => Value::String(self.string()?),
            b'[' => {
                self.take("[")?;
                Value::Array(self.sequence("]", |parser| parser.value(depth + 1))?)
            }
            b'{' => {
                self.take("{")?;
                let pairs = self.sequence("}", |parser| {
                    let key = parser.string()?;
                    parser.space();
                    parser.take(":")?;
                    Some((key, parser.value(depth + 1)?))
                })?;
                let len = pairs.len();
                let object: Object = pairs.into_iter().collect();
                if object.len() != len {
                    return None;
                }
                Value::Object(object)
            }
            _ => Value::Number(self.number()?.to_owned()),
        })
    }

    fn quad(&mut self) -> Option<u32> {
        let digits = self.rest.get(..4)?;
        if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        self.rest = &self.rest[4..];
        u32::from_str_radix(digits, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        self.take("\"")?;
        let mut decoded = String::new();
        loop {
            let end = self.rest.bytes().position(|byte| matches!(byte, b'"' | b'\\' | 0..=31))?;
            decoded.push_str(&self.rest[..end]);
            self.rest = &self.rest[end..];
            if self.take("\"").is_some() {
                return Some(decoded);
            }
            self.take("\\")?;
            let escape = self.peek()?;
            self.rest = self.rest.get(1..)?;
            decoded.push(match escape {
                b'"' | b'\\' | b'/' => char::from(escape),
                b'b' => '\u{8}',
                b'f' => '\u{c}',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let mut code = self.quad()?;
                    if (0xd800..0xdc00).contains(&code) {
                        self.take("\\u")?;
                        let low = self.quad()?;
                        if !(0xdc00..0xe000).contains(&low) {
                            return None;
                        }
                        code = 0x10000 + (code - 0xd800) * 1024 + (low - 0xdc00);
                    }
                    char::from_u32(code)?
                }
                _ => return None,
            });
        }
    }

    fn digits(&mut self) -> Option<()> {
        let rest = self.rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.len() == self.rest.len() {
            return None;
        }
        self.rest = rest;
        Some(())
    }

    fn number(&mut self) -> Option<&str> {
        let start = self.rest;
        self.take("-");
        if self.take("0").is_none() {
            self.digits()?;
        }
        if self.take(".").is_some() {
            self.digits()?;
        }
        if self.take("e").or_else(|| self.take("E")).is_some() {
            self.take("-").or_else(|| self.take("+"));
            self.digits()?;
        }
        Some(&start[..start.len() - self.rest.len()])
    }
}

pub(crate) fn parse(raw: &[u8]) -> Option<Value> {
    let input = std::str::from_utf8(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw)).ok()?;
    let mut parser = Parser { rest: input };
    let value = parser.value(0)?;
    parser.space();
    parser.rest.is_empty().then_some(value)
}

// CPython prints the shortest round-tripping significand and uses the even
// last decimal digit in a tie. Rust can choose the odd neighbor in that case.
fn python_float(value: f64) -> String {
    if value == 0.0 {
        return if value.is_sign_negative() { "-0.0" } else { "0.0" }.to_owned();
    }
    let abs = value.abs();
    let shortest = format!("{abs:e}");
    let (coefficient, exponent) = shortest.split_once('e').unwrap();
    let mut exponent: i32 = exponent.parse().unwrap();
    let mut digits = coefficient.replace('.', "");
    let significand: u64 = digits.parse().unwrap();
    let power = exponent - digits.len() as i32 + 1;
    if significand % 2 != 0 {
        for even_neighbor in [significand - 1, significand + 1] {
            if bisects_decimal(abs, significand + even_neighbor, power)
                && format!("{even_neighbor}e{power}").parse::<f64>() == Ok(abs)
            {
                let neighbor = even_neighbor.to_string();
                exponent += neighbor.len() as i32 - digits.len() as i32;
                digits = neighbor.trim_end_matches('0').to_owned();
                break;
            }
        }
    }
    let mut out = String::new();
    if value.is_sign_negative() {
        out.push('-');
    }
    match exponent {
        -4..=-1 => {
            out.push_str("0.");
            out.extend(std::iter::repeat_n('0', (-exponent - 1) as usize));
            out.push_str(&digits);
        }
        0..=15 => {
            let point = exponent as usize + 1;
            if point < digits.len() {
                out.push_str(&digits[..point]);
                out.push('.');
                out.push_str(&digits[point..]);
            } else {
                out.push_str(&digits);
                out.extend(std::iter::repeat_n('0', point - digits.len()));
                out.push_str(".0");
            }
        }
        _ => {
            out.push_str(&digits[..1]);
            if digits.len() > 1 {
                out.push('.');
                out.push_str(&digits[1..]);
            }
            write!(out, "e{exponent:+03}").unwrap();
        }
    }
    out
}

fn bisects_decimal(value: f64, twice_significand: u64, decimal_power: i32) -> bool {
    // The midpoint is twice_significand * 10^decimal_power / 2.
    // Its numerator is odd. Strip powers of two from the binary mantissa
    // then compare odd factors exactly, with no floating-point arithmetic.
    let bits = value.to_bits();
    let biased = (bits >> 52) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let (mantissa, binary_power) = if biased == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1 << 52), biased - 1075)
    };
    let trailing = mantissa.trailing_zeros();
    if binary_power + trailing as i32 != decimal_power - 1 {
        return false;
    }
    let mantissa = mantissa >> trailing;
    let Some(factor) = 5u64.checked_pow(decimal_power.unsigned_abs()) else {
        return false;
    };
    if decimal_power < 0 {
        mantissa.checked_mul(factor) == Some(twice_significand)
    } else {
        twice_significand.checked_mul(factor) == Some(mantissa)
    }
}

fn quoted(out: &mut String, value: &str) {
    out.push('"');
    for unit in value.encode_utf16() {
        match unit {
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            8 => out.push_str("\\b"),
            9 => out.push_str("\\t"),
            10 => out.push_str("\\n"),
            12 => out.push_str("\\f"),
            13 => out.push_str("\\r"),
            0x20..=0x7e => out.push(char::from(unit as u8)),
            _ => write!(out, "\\u{unit:04x}").unwrap(),
        }
    }
    out.push('"');
}

fn newline(out: &mut String, depth: usize) {
    out.push('\n');
    out.extend(std::iter::repeat_n(' ', depth * 2));
}

fn encode(out: &mut String, value: &Value, pretty: bool, depth: usize) -> Result<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Value::Number(raw) if pretty => out.push_str(raw),
        Value::Number(raw) if raw.contains(['.', 'e', 'E']) => {
            out.push_str(&python_float(value.finite_number().ok_or_else(|| invalid("Nonfinite JSON number"))?));
        }
        Value::Number(raw) if matches!(raw.as_str(), "NaN" | "inf" | "-inf") => {
            return Err(invalid("Nonfinite JSON number"));
        }
        Value::Number(raw) if raw == "-0" => out.push('0'),
        Value::Number(raw) => out.push_str(raw),
        Value::String(value) => quoted(out, value),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 { out.push(','); }
                if pretty { newline(out, depth + 1); }
                encode(out, item, pretty, depth + 1)?;
            }
            if pretty && !items.is_empty() { newline(out, depth); }
            out.push(']');
        }
        Value::Object(items) => {
            out.push('{');
            for (index, (key, item)) in items.iter().enumerate() {
                if index > 0 { out.push(','); }
                if pretty { newline(out, depth + 1); }
                quoted(out, key);
                out.push(':');
                if pretty { out.push(' '); }
                encode(out, item, pretty, depth + 1)?;
            }
            if pretty && !items.is_empty() { newline(out, depth); }
            out.push('}');
        }
    }
    Ok(())
}

pub(crate) fn canonical(value: &Value) -> Result<String> {
    let mut out = String::new();
    encode(&mut out, value, false, 0)?;
    Ok(out)
}

pub(crate) fn settings(value: Object) -> Result<String> {
    let mut out = String::new();
    encode(&mut out, &Value::Object(value), true, 0)?;
    out.push('\n');
    Ok(out)
}

/// Read the header of an old or damaged snapshot without materializing its windows.
pub fn has_export_header(raw: &[u8], install_id: &str) -> bool {
    fn header(input: &str, install_id: &str) -> Option<bool> {
        let mut parser = Parser { rest: input };
        parser.space();
        parser.take("{")?;
        let (mut schema, mut id) = (None, None);
        parser.sequence("}", |parser| {
            let member = parser.string()?;
            parser.space();
            parser.take(":")?;
            parser.space();
            match member.as_str() {
                "schema_version" if schema.is_none() => schema = Some(parser.string()?),
                "install_id" if id.is_none() => id = Some(parser.string()?),
                "schema_version" | "install_id" => return None,
                _ => parser.skip_value()?,
            }
            Some(())
        })?;
        parser.space();
        Some(parser.rest.is_empty() && id.as_deref() == Some(install_id)
            && schema.is_some_and(|schema| schema.starts_with("allowance-export.")))
    }
    std::str::from_utf8(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw)).ok()
        .and_then(|input| header(input, install_id)).unwrap_or(false)
}

impl Parser<'_> {
    fn skip_value(&mut self) -> Option<()> {
        let first = self.peek()?;
        if !matches!(first, b'{' | b'[') {
            return self.value(0).map(|_| ());
        }
        // Match the Python header projection's balanced-skipping behavior.
        let mut delimiters = Vec::new();
        while let Some(index) = self.rest.bytes().position(|byte| matches!(byte, b'{' | b'}' | b'[' | b']' | b'"')) {
            self.rest = &self.rest[index..];
            match self.peek()? {
                b'"' => {
                    let mut escaped = false;
                    let end = self.rest[1..].bytes().position(|byte| {
                        let closing = byte == b'"' && !escaped;
                        escaped = byte == b'\\' && !escaped;
                        closing
                    })?;
                    self.rest = &self.rest[end + 2..];
                    continue;
                }
                b'{' => delimiters.push(b'}'),
                b'[' => delimiters.push(b']'),
                close if delimiters.pop() == Some(close) => (),
                _ => return None,
            }
            self.rest = &self.rest[1..];
            if delimiters.is_empty() {
                return Some(());
            }
        }
        None
    }
}
