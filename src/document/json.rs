use super::document::Document;
use super::object_id::ObjectId;
use super::value::Value;

// NaN and infinity become null
pub fn to_json(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value);
    out
}

fn write_value(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(&b.to_string()),
        Value::Int(n) => out.push_str(&n.to_string()),
        Value::Float(n) => write_float(out, *n),
        Value::String(s) => write_string(out, s),
        Value::ObjectId(id) => {
            out.push_str("{\"$oid\":\"");
            out.push_str(&id.to_string());
            out.push_str("\"}");
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item);
            }
            out.push(']');
        }
        Value::Document(doc) => write_document(out, doc),
    }
}

fn write_float(out: &mut String, n: f64) {
    if !n.is_finite() {
        out.push_str("null");
        return;
    }
    let text = n.to_string();
    out.push_str(&text);
    if !text.contains(['.', 'e', 'E']) {
        out.push_str(".0");
    }
}

fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_document(out: &mut String, doc: &Document) {
    let mut names: Vec<&String> = doc.fields.keys().collect();
    names.sort();

    out.push('{');
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_string(out, name);
        out.push(':');
        write_value(out, &doc.fields[*name]);
    }
    out.push('}');
}

// Deeper than this and the parser's recursion could overflow the stack.
pub const MAX_DEPTH: usize = 100;

pub fn from_json(text: &str) -> Result<Value, String> {
    let mut parser = Parser { text, bytes: text.as_bytes(), pos: 0, depth: 0 };
    let value = parser.value()?;
    parser.skip_whitespace();
    if parser.pos != parser.bytes.len() {
        return Err(parser.error("unexpected text after the value"));
    }
    Ok(value)
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn error(&self, message: &str) -> String {
        format!("{} at byte {}", message, self.pos)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.error(&format!("expected '{}'", byte as char)))
        }
    }

    fn literal(&mut self, word: &str, value: Value) -> Result<Value, String> {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(value)
        } else {
            Err(self.error("invalid value"))
        }
    }

    fn value(&mut self) -> Result<Value, String> {
        self.skip_whitespace();
        match self.peek() {
            Some(b'n') => self.literal("null", Value::Null),
            Some(b't') => self.literal("true", Value::Bool(true)),
            Some(b'f') => self.literal("false", Value::Bool(false)),
            Some(b'"') => Ok(Value::String(self.string()?)),
            Some(b'[') => self.nested(Parser::array),
            Some(b'{') => self.nested(Parser::document),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.error("expected a value")),
        }
    }

    fn nested(&mut self, parse: fn(&mut Self) -> Result<Value, String>) -> Result<Value, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error("nested too deeply"));
        }
        let result = parse(self);
        self.depth -= 1;
        result
    }

    fn array(&mut self) -> Result<Value, String> {
        self.pos += 1;
        let mut items = Vec::new();

        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(items));
        }

        loop {
            items.push(self.value()?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => {
                    return Err(self.error("expected ',' or ']'"));
                }
            }
        }
    }

    fn document(&mut self) -> Result<Value, String> {
        self.pos += 1;
        let mut doc = Document::new();

        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Document(doc));
        }

        loop {
            self.skip_whitespace();
            let name = self.string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            let value = self.value()?;
            doc.fields.insert(name, value);

            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(object_id_or_document(doc));
                }
                _ => {
                    return Err(self.error("expected ',' or '}'"));
                }
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = Vec::new();

        loop {
            let byte = self.peek().ok_or_else(|| self.error("unterminated string"))?;
            self.pos += 1;
            match byte {
                b'"' => {
                    return String::from_utf8(out).map_err(|_| self.error("invalid utf-8"));
                }
                b'\\' => {
                    let c = self.escape()?;
                    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                }
                0..=0x1f => {
                    return Err(self.error("control character in string"));
                }
                _ => out.push(byte),
            }
        }
    }

    fn escape(&mut self) -> Result<char, String> {
        let byte = self.peek().ok_or_else(|| self.error("unterminated string"))?;
        self.pos += 1;
        match byte {
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'/' => Ok('/'),
            b'n' => Ok('\n'),
            b'r' => Ok('\r'),
            b't' => Ok('\t'),
            b'b' => Ok('\u{8}'),
            b'f' => Ok('\u{c}'),
            b'u' => {
                let first = self.hex4()?;
                let code = if (0xd800..0xdc00).contains(&first) {
                    if !self.bytes[self.pos..].starts_with(b"\\u") {
                        return Err(self.error("lone surrogate in string"));
                    }
                    self.pos += 2;
                    let second = self.hex4()?;
                    if !(0xdc00..0xe000).contains(&second) {
                        return Err(self.error("lone surrogate in string"));
                    }
                    0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                } else {
                    first
                };
                char::from_u32(code).ok_or_else(|| self.error("invalid unicode escape"))
            }
            _ => Err(self.error("invalid escape")),
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self.bytes.get(self.pos..self.pos + 4);
        let digits = digits.ok_or_else(|| self.error("short unicode escape"))?;
        if !digits.iter().all(|b| b.is_ascii_hexdigit()) {
            return Err(self.error("invalid unicode escape"));
        }
        let text = std::str::from_utf8(digits).map_err(|_| self.error("invalid unicode escape"))?;
        self.pos += 4;
        u32::from_str_radix(text, 16).map_err(|_| self.error("invalid unicode escape"))
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        while matches!(self.peek(), Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')) {
            self.pos += 1;
        }

        let text = &self.text[start..self.pos];
        if text.contains(['.', 'e', 'E']) {
            text.parse()
                .map(Value::Float)
                .map_err(|_| self.error("invalid number"))
        } else {
            text.parse()
                .map(Value::Int)
                .map_err(|_| self.error("invalid number"))
        }
    }
}

fn object_id_or_document(doc: Document) -> Value {
    if let (1, Some(Value::String(hex))) = (doc.fields.len(), doc.fields.get("$oid")) {
        if let Some(id) = ObjectId::from_hex(hex) {
            return Value::ObjectId(id);
        }
    }
    Value::Document(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn round_trip(value: &Value) -> Value {
        from_json(&to_json(value)).unwrap()
    }

    #[test]
    fn writes_every_type() {
        let doc = Document::from_pairs(
            vec![
                ("b", Value::Bool(true)),
                ("a", Value::Array(vec![Value::Null, Value::Int(-3), Value::Float(2.5)])),
                ("s", s("hi"))
            ]
        );
        let text = to_json(&Value::Document(doc));
        assert_eq!(text, r#"{"a":[null,-3,2.5],"b":true,"s":"hi"}"#);
    }

    #[test]
    fn floats_keep_their_type() {
        assert_eq!(to_json(&Value::Float(1.0)), "1.0");
        assert_eq!(to_json(&Value::Float(-0.0)), "-0.0");
        assert!(matches!(round_trip(&Value::Float(1.0)), Value::Float(n) if n == 1.0));
        assert!(matches!(round_trip(&Value::Int(1)), Value::Int(1)));
        assert!(matches!(round_trip(&Value::Float(1e300)), Value::Float(n) if n == 1e300));
    }

    #[test]
    fn non_finite_floats_become_null() {
        assert_eq!(to_json(&Value::Float(f64::NAN)), "null");
        assert_eq!(to_json(&Value::Float(f64::INFINITY)), "null");
    }

    #[test]
    fn strings_round_trip() {
        let text = "quote \" slash \\ newline \n tab \t bell \u{7} é 日本 😀";
        assert!(round_trip(&s(text)).equals(&s(text)));
    }

    #[test]
    fn object_id_round_trips() {
        let id = ObjectId::new();
        let text = to_json(&Value::ObjectId(id));
        assert_eq!(text, format!(r#"{{"$oid":"{}"}}"#, id));
        assert!(matches!(from_json(&text), Ok(Value::ObjectId(parsed)) if parsed == id));
    }

    #[test]
    fn bad_object_id_stays_a_document() {
        let parsed = from_json(r#"{"$oid":"nope"}"#).unwrap();
        assert!(matches!(parsed, Value::Document(_)));
    }

    #[test]
    fn nested_values_round_trip() {
        let inner = Document::from_pairs(vec![("city", s("Leeds"))]);
        let doc = Document::from_pairs(
            vec![
                ("_id", Value::ObjectId(ObjectId::new())),
                ("address", Value::Document(inner)),
                ("scores", Value::Array(vec![Value::Int(1), Value::Float(2.5), Value::Null]))
            ]
        );
        let value = Value::Document(doc);
        assert!(round_trip(&value) == value);
    }

    #[test]
    fn parses_whitespace_and_escapes() {
        let parsed = from_json(
            " { \"a\" : [ 1 , 2 ] ,\n \"b\" : \"\\u00e9\\ud83d\\ude00\\/\" } "
        ).unwrap();
        let Value::Document(doc) = parsed else { panic!("not a document") };
        assert!(doc.fields["b"].equals(&s("é😀/")));
        assert!(matches!(&doc.fields["a"], Value::Array(items) if items.len() == 2));
    }

    #[test]
    fn parses_numbers() {
        assert!(matches!(from_json("42"), Ok(Value::Int(42))));
        assert!(matches!(from_json("-7"), Ok(Value::Int(-7))));
        assert!(matches!(from_json("1.5e2"), Ok(Value::Float(n)) if n == 150.0));
        assert!(from_json("99999999999999999999").is_err());
        assert!(from_json("-").is_err());
        assert!(from_json("1.2.3").is_err());
    }

    #[test]
    fn rejects_bad_json() {
        for text in [
            "",
            "nul",
            "[1,",
            "[1,]",
            "[1 2]",
            "{\"a\"}",
            "{\"a\":1,}",
            "{a:1}",
            "\"open",
            "\"bad \\q escape\"",
            "\"\\ud83d\"",
            "\"\\ude00\"",
            "\"\\u12\"",
            "\"line\nbreak\"",
            "1 2",
            "[] x",
            "tru",
        ] {
            assert!(from_json(text).is_err(), "should reject {:?}", text);
        }
    }

    #[test]
    fn nesting_has_a_limit() {
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert!(from_json(&nested(MAX_DEPTH)).is_ok());
        assert!(from_json(&nested(MAX_DEPTH + 1)).is_err());

        let docs = |depth: usize| format!("{}1{}", "{\"a\":".repeat(depth), "}".repeat(depth));
        assert!(from_json(&docs(MAX_DEPTH)).is_ok());
        assert!(from_json(&docs(MAX_DEPTH + 1)).is_err());

        // would overflow the stack without a limit
        assert!(from_json(&"[".repeat(1_000_000)).is_err());
        assert!(from_json(&"{\"a\":".repeat(1_000_000)).is_err());
    }

    #[test]
    fn siblings_do_not_count_as_depth() {
        let wide = format!("[{}]", vec!["[1]"; 1000].join(","));
        assert!(from_json(&wide).is_ok());
    }
}
