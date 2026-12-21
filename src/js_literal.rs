//! Small, tolerant parser for the JavaScript object literals embedded in
//! Miruro's server-rendered pages (unquoted keys, single/double-quoted strings,
//! and a few client-side variables such as `skipTimes:b`). It is not a JS
//! evaluator: unknown bare identifiers are represented as null, and nothing is
//! executed. Only the literal at the start of the supplied slice is consumed.

use serde_json::{Map, Number, Value};

const MAX_DEPTH: usize = 96;

pub fn parse_prefix(input: &str) -> Result<Value, String> {
    Parser {
        input,
        bytes: input.as_bytes(),
        pos: 0,
    }
    .value(0)
}

struct Parser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn whitespace(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err("literal nesting is too deep".into());
        }
        self.whitespace();
        match self.peek() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') | Some(b'\'') | Some(b'`') => self.string().map(Value::String),
            Some(b'-') | Some(b'0'..=b'9') => self.number(),
            Some(_) => self.identifier(),
            None => Err("unexpected end of literal".into()),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, String> {
        self.pos += 1;
        let mut map = Map::new();
        loop {
            self.whitespace();
            match self.peek() {
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                None => return Err("unterminated object".into()),
                _ => {}
            }
            let key = match self.peek() {
                Some(b'"') | Some(b'\'') | Some(b'`') => self.string()?,
                _ => self.key_identifier()?,
            };
            self.whitespace();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' after key at byte {}", self.pos));
            }
            self.pos += 1;
            let value = self.value(depth + 1)?;
            map.insert(key, value);
            self.whitespace();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.pos)),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, String> {
        self.pos += 1;
        let mut values = Vec::new();
        loop {
            self.whitespace();
            match self.peek() {
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(values));
                }
                None => return Err("unterminated array".into()),
                _ => {}
            }
            values.push(self.value(depth + 1)?);
            self.whitespace();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(values));
                }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.pos)),
            }
        }
    }

    fn key_identifier(&mut self) -> Result<String, String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(format!("expected object key at byte {start}"));
        }
        Ok(self.input[start..self.pos].to_owned())
    }

    fn identifier(&mut self) -> Result<Value, String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(format!("unexpected character at byte {start}"));
        }
        Ok(match &self.input[start..self.pos] {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            // `undefined`, NaN, client-side variables and similar opaque
            // values are irrelevant to the fields we consume.
            _ => Value::Null,
        })
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        let mut float = false;
        if self.peek() == Some(b'.') {
            float = true;
            self.pos += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let raw = &self.input[start..self.pos];
        if !float {
            if let Ok(value) = raw.parse::<i64>() {
                return Ok(Value::Number(Number::from(value)));
            }
        }
        raw.parse::<f64>()
            .ok()
            .and_then(Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| format!("invalid number {raw}"))
    }

    fn string(&mut self) -> Result<String, String> {
        let quote = self.peek().ok_or_else(|| "expected string".to_owned())?;
        self.pos += 1;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            if b == quote {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let escaped = self
                    .peek()
                    .ok_or_else(|| "unterminated escape".to_owned())?;
                self.pos += 1;
                match escaped {
                    b'b' => out.push('\u{8}'),
                    b'f' => out.push('\u{c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'v' => out.push('\u{b}'),
                    b'0' => out.push('\0'),
                    b'\\' => out.push('\\'),
                    b'"' => out.push('"'),
                    b'\'' => out.push('\''),
                    b'`' => out.push('`'),
                    b'/' => out.push('/'),
                    b'\n' => {}
                    b'\r' => {
                        if self.peek() == Some(b'\n') {
                            self.pos += 1;
                        }
                    }
                    b'u' => {
                        let first = self.hex4()?;
                        let code = if (0xD800..=0xDBFF).contains(&first) {
                            if self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u") {
                                self.pos += 2;
                                let second = self.hex4()?;
                                if (0xDC00..=0xDFFF).contains(&second) {
                                    0x10000
                                        + ((u32::from(first) - 0xD800) << 10)
                                        + (u32::from(second) - 0xDC00)
                                } else {
                                    0xFFFD
                                }
                            } else {
                                0xFFFD
                            }
                        } else {
                            u32::from(first)
                        };
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    }
                    b'x' => {
                        let code = self.hex_digits(2)?;
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    }
                    other => {
                        // JavaScript treats an unknown escaped character as
                        // that character itself.
                        if other < 0x80 {
                            out.push(char::from(other));
                        }
                    }
                }
                continue;
            }
            if b < 0x80 {
                out.push(char::from(b));
                self.pos += 1;
            } else {
                let ch = self.input[self.pos..]
                    .chars()
                    .next()
                    .ok_or_else(|| "invalid UTF-8 in string".to_owned())?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated string".into())
    }

    fn hex4(&mut self) -> Result<u16, String> {
        self.hex_digits(4)
            .and_then(|v| u16::try_from(v).map_err(|_| "invalid unicode escape".into()))
    }

    fn hex_digits(&mut self, count: usize) -> Result<u32, String> {
        let end = self.pos + count;
        if end > self.bytes.len() {
            return Err("truncated hex escape".into());
        }
        let value = std::str::from_utf8(&self.bytes[self.pos..end])
            .ok()
            .and_then(|s| u32::from_str_radix(s, 16).ok())
            .ok_or_else(|| "invalid hex escape".to_owned())?;
        self.pos = end;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_unquoted_nested_literals_and_escapes() {
        let input = r#"items:[{id:"abc",ok:true,n:12,score:87.5,nothing:null,skipTimes:b,title:{english:"A \"quoted\" title",native:"葬送のフリーレン"},tags:["a","b"]}],entityItems:{}}"#;
        let value = parse_prefix(&input["items:".len()..]).unwrap();
        assert_eq!(
            value,
            json!([{
                "id":"abc","ok":true,"n":12,"score":87.5,"nothing":null,"skipTimes":null,
                "title":{"english":"A \"quoted\" title","native":"葬送のフリーレン"},"tags":["a","b"]
            }])
        );
    }

    #[test]
    fn parses_single_quotes_unicode_and_malformed_input_errors() {
        let value = parse_prefix("{a:'it\\'s fine',b:'\\uD83D\\uDE00',c:-4e2}").unwrap();
        assert_eq!(value, json!({"a":"it's fine","b":"😀","c":-400.0}));
        assert!(parse_prefix("[{id:\"broken]").is_err());
        assert!(parse_prefix("").is_err());
        assert_eq!(parse_prefix("undefined").unwrap(), Value::Null);
    }
}
