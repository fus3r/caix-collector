//! Borrowed JSON projection. Unknown members are skipped without decoding keys or values.
use std::fmt::Write;

#[derive(Clone, Copy, Default)]
pub(crate) struct Value<'a>(&'a [u8]);

struct Cursor<'a> {
    raw: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.raw.get(self.pos).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn string(&mut self) -> Option<()> {
        if !self.take(b'"') {
            return None;
        }
        while let Some(byte) = self.peek() {
            self.pos += 1;
            match byte {
                b'"' => return Some(()),
                b'\\' => {
                    let escaped = self.peek()?;
                    self.pos += 1;
                    match escaped {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => (),
                        b'u' => {
                            let digits = self.raw.get(self.pos..self.pos + 4)?;
                            if !digits.iter().all(u8::is_ascii_hexdigit) {
                                return None;
                            }
                            self.pos += 4;
                        }
                        _ => return None,
                    }
                }
                0..=31 => return None,
                _ => (),
            }
        }
        None
    }

    fn digits(&mut self) -> bool {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn number(&mut self) -> Option<()> {
        self.take(b'-');
        if !self.take(b'0') && !self.digits() {
            return None;
        }
        if self.take(b'.') && !self.digits() {
            return None;
        }
        if self.take(b'e') || self.take(b'E') {
            if !self.take(b'-') {
                self.take(b'+');
            }
            if !self.digits() {
                return None;
            }
        }
        Some(())
    }

    fn skip(&mut self, depth: u8) -> Option<()> {
        if depth == 128 {
            return None;
        }
        self.space();
        let next = self.peek()?;
        match next {
            b'"' => self.string(),
            b'{' | b'[' => {
                let object = next == b'{';
                let end = if object { b'}' } else { b']' };
                self.pos += 1;
                self.space();
                if self.take(end) {
                    return Some(());
                }
                loop {
                    self.space();
                    if object {
                        self.string()?;
                        self.space();
                        if !self.take(b':') {
                            return None;
                        }
                    }
                    self.skip(depth + 1)?;
                    self.space();
                    if self.take(end) {
                        return Some(());
                    }
                    if !self.take(b',') {
                        return None;
                    }
                }
            }
            b'-' | b'0'..=b'9' => self.number(),
            b't' | b'f' | b'n' => {
                let literal: &[u8] = match next {
                    b't' => b"true",
                    b'f' => b"false",
                    _ => b"null",
                };
                if !self.raw[self.pos..].starts_with(literal) {
                    return None;
                }
                self.pos += literal.len();
                Some(())
            }
            _ => None,
        }
    }
}

impl<'a> Value<'a> {
    pub fn parse(raw: &'a [u8]) -> Option<Self> {
        let raw = raw.trim_ascii();
        let mut cursor = Cursor { raw, pos: 0 };
        cursor.skip(0)?;
        (cursor.pos == raw.len()).then_some(Self(raw))
    }

    pub fn members(self, mut visit: impl FnMut(&'a [u8], Self) -> Option<()>) -> Option<()> {
        if !self.0.starts_with(b"{") {
            return None;
        }
        let mut cursor = Cursor { raw: self.0, pos: 1 };
        cursor.space();
        if cursor.take(b'}') {
            return Some(());
        }
        loop {
            let key_start = cursor.pos + 1;
            cursor.string()?;
            let key = &self.0[key_start..cursor.pos - 1];
            cursor.space();
            if !cursor.take(b':') {
                return None;
            }
            cursor.space();
            let start = cursor.pos;
            cursor.skip(0)?;
            visit(key, Self(&self.0[start..cursor.pos]))?;
            cursor.space();
            if cursor.take(b'}') {
                return Some(());
            }
            if !cursor.take(b',') {
                return None;
            }
            cursor.space();
        }
    }

    pub fn fields<const N: usize>(self, selected: [&[u8]; N]) -> Option<[Self; N]> {
        let mut found = [Self::default(); N];
        if !self.is_object() {
            return Some(found);
        }
        self.members(|key, value| {
            if let Some(index) = selected.iter().position(|name| *name == key) {
                if !found[index].0.is_empty() {
                    return None;
                }
                found[index] = value;
            }
            Some(())
        })?;
        Some(found)
    }

    pub fn items(self) -> impl Iterator<Item = Self> {
        let array = self.0.starts_with(b"[");
        let mut cursor = Cursor { raw: self.0, pos: usize::from(array) };
        std::iter::from_fn(move || {
            if !array {
                return None;
            }
            cursor.space();
            if cursor.peek() == Some(b']') {
                return None;
            }
            let start = cursor.pos;
            cursor.skip(0)?;
            let end = cursor.pos;
            cursor.space();
            cursor.take(b',');
            Some(Self(&self.0[start..end]))
        })
    }

    pub fn tuple<const N: usize>(self) -> Option<[Self; N]> {
        let mut iter = self.items();
        let mut values = [Self::default(); N];
        for value in &mut values {
            *value = iter.next()?;
        }
        iter.next().is_none().then_some(values)
    }

    pub fn bytes(self) -> Option<&'a [u8]> {
        self.0.strip_prefix(b"\"")?.strip_suffix(b"\"")
    }

    pub fn is_array(self) -> bool {
        self.0.starts_with(b"[")
    }

    fn numeric_bytes(self) -> Option<&'a str> {
        if !matches!(self.0.first(), Some(b'-' | b'0'..=b'9')) {
            return None;
        }
        std::str::from_utf8(self.0).ok()
    }

    pub fn number(self) -> Option<f64> {
        let val = self.numeric_bytes()?.parse::<f64>().ok()?;
        val.is_finite().then_some(if val == 0.0 { 0.0 } else { val })
    }

    pub fn unsigned(self) -> Option<u64> {
        self.numeric_bytes()?.parse().ok()
    }

    pub fn signed(self) -> Option<i64> {
        self.numeric_bytes()?.parse().ok()
    }

    pub fn tokens(self) -> u64 {
        self.unsigned().or_else(|| self.number().map(|n| n as u64)).unwrap_or(0)
    }

    pub fn boolean(self) -> Option<bool> {
        match self.0 {
            b"true" => Some(true),
            b"false" => Some(false),
            _ => None,
        }
    }

    pub fn absent(self) -> bool {
        self.0.is_empty() || self.0 == b"null"
    }

    pub fn is_object(self) -> bool {
        self.0.starts_with(b"{")
    }

    pub fn nonempty_object(self) -> bool {
        self.is_object() && self.0[1..].trim_ascii() != b"}"
    }
}

pub(crate) fn string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x00'..='\x1f' => write!(out, "\\u{:04x}", c as u32).unwrap(),
            _ => out.push(c),
        }
    }
    out.push('"');
}

pub(crate) trait Encode {
    fn encode(&self, out: &mut String);
}

pub(crate) fn array<T: Encode>(out: &mut String, values: &[T]) {
    out.push('[');
    for (index, value) in values.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        value.encode(out);
    }
    out.push(']');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_bytes_and_skips_nested_values_and_path_keys() {
        let data = br#"{"content":[{"x":"a\\\" \\u0031 } ]"}],"projects":{"/private/email@host":7,"C:\\secret":[100]},"used":12}"#;
        let [used, projects] = Value::parse(data).unwrap().fields([b"used", b"projects"]).unwrap();
        assert_eq!(used.number(), Some(12.0));
        let mut points = 0.0;
        projects.members(|_, val| {
            points += val.number().unwrap_or_default();
            Some(())
        }).unwrap();
        assert_eq!(points, 7.0);
        assert!(Value::parse(br#"{"ignored":[{"key":"unclosed}]}"#).is_none());
        assert!(Value::parse(br#"{"ignored":[{"key":1},]}"#).is_none());
        assert!(Value::parse(br#"{"ignored":"\u000q"}"#).is_none());
        assert!(Value::parse(b"{} trailing").is_none());
        assert!(Value::parse(br#"{"used":1,"used":2}"#).unwrap().fields([b"used"]).is_none());
    }
}
