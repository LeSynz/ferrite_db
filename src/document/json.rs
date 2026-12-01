use super::document::Document;
use super::object_id::ObjectId;
use super::value::Value;

use crate::error::Error;

// NaN and infinity become null
#[cfg(test)]
pub fn to_json(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value);
    out
}

pub fn document_to_json(doc: &Document) -> String {
    let mut out = String::new();
    write_document(&mut out, doc);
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
        Value::Date(ms) => {
            out.push_str("{\"$date\":");
            out.push_str(&ms.to_string());
            out.push('}');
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
    let mut names: Vec<&str> = doc.fields.keys().collect();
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

// Every value takes memory, a 16 MiB line of [1,1,1,...] is eight million of them and
// grew to over a gigabyte once parsed, copied for the log and written out. So the
// count is limited as well as the length.
pub const MAX_VALUES: usize = 1_000_000;

// A stored document sits inside a log entry ({"doc": ...}), so it can be one level less
// than the parser allows. A document that is deeper than this could be written to the
// log and then not be read back.
pub const MAX_DOC_DEPTH: usize = MAX_DEPTH - 1;

pub fn from_json(text: &str) -> Result<Value, Error> {
    let mut parser = Parser { text, bytes: text.as_bytes(), pos: 0, depth: 0, values: 0 };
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
    values: usize,
}

impl Parser<'_> {
    fn error(&self, message: &str) -> Error {
        Error::bad_request(format!("{} at byte {}", message, self.pos))
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), Error> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.error(&format!("expected '{}'", byte as char)))
        }
    }

    fn literal(&mut self, word: &str, value: Value) -> Result<Value, Error> {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(value)
        } else {
            Err(self.error("invalid value"))
        }
    }

    fn value(&mut self) -> Result<Value, Error> {
        self.values += 1;
        if self.values > MAX_VALUES {
            return Err(Error::limit(format!("more than {} values", MAX_VALUES)));
        }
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

    fn nested(&mut self, parse: fn(&mut Self) -> Result<Value, Error>) -> Result<Value, Error> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Error::limit(format!("nested too deeply at byte {}", self.pos)));
        }
        let result = parse(self);
        self.depth -= 1;
        result
    }

    fn array(&mut self) -> Result<Value, Error> {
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

    fn document(&mut self) -> Result<Value, Error> {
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
                    doc.fields.shrink_to_fit();
                    return Ok(object_id_or_document(doc));
                }
                _ => {
                    return Err(self.error("expected ',' or '}'"));
                }
            }
        }
    }

    fn string(&mut self) -> Result<String, Error> {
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

    fn escape(&mut self) -> Result<char, Error> {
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

    fn hex4(&mut self) -> Result<u32, Error> {
        let digits = self.bytes.get(self.pos..self.pos + 4);
        let digits = digits.ok_or_else(|| self.error("short unicode escape"))?;
        if !digits.iter().all(|b| b.is_ascii_hexdigit()) {
            return Err(self.error("invalid unicode escape"));
        }
        let text = std::str::from_utf8(digits).map_err(|_| self.error("invalid unicode escape"))?;
        self.pos += 4;
        u32::from_str_radix(text, 16).map_err(|_| self.error("invalid unicode escape"))
    }

    // -?(0|[1-9][0-9]*)(.[0-9]+)?([eE][+-]?[0-9]+)?, as JSON has it
    fn number(&mut self) -> Result<Value, Error> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => self.digits(),
            _ => {
                return Err(self.error("invalid number"));
            }
        }

        let mut float = false;
        if self.peek() == Some(b'.') {
            self.pos += 1;
            self.some_digits()?;
            float = true;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            self.some_digits()?;
            float = true;
        }

        let text = &self.text[start..self.pos];
        if float {
            match text.parse::<f64>() {
                // 1e400 is infinity to Rust, and infinity can't be written down again
                Ok(n) if n.is_finite() => Ok(Value::Float(n)),
                _ => Err(self.error("number out of range")),
            }
        } else {
            text.parse()
                .map(Value::Int)
                .map_err(|_| self.error("number out of range"))
        }
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
    }

    fn some_digits(&mut self) -> Result<(), Error> {
        if !matches!(self.peek(), Some(b'0'..=b'9')) {
            return Err(self.error("invalid number"));
        }
        self.digits();
        Ok(())
    }
}

// {"$oid": "..."} is an id and {"$date": milliseconds} a date, as written by to_json
fn object_id_or_document(doc: Document) -> Value {
    if doc.fields.len() == 1 {
        match (doc.fields.get("$oid"), doc.fields.get("$date")) {
            (Some(Value::String(hex)), _) => {
                if let Some(id) = ObjectId::from_hex(hex) {
                    return Value::ObjectId(id);
                }
            }
            (_, Some(Value::Int(ms))) => {
                return Value::Date(*ms);
            }
            _ => {}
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

    #[test]
    fn numbers_follow_the_json_grammar() {
        for good in [
            "0",
            "-0",
            "7",
            "-7",
            "10",
            "0.5",
            "-0.5",
            "1.25",
            "1e5",
            "1E5",
            "1e+5",
            "1e-5",
            "-1.5e-3",
            "0e0",
            "123456789012",
        ] {
            assert!(from_json(good).is_ok(), "{}", good);
        }
        for bad in [
            "01",
            "-01",
            "00",
            "1.",
            "-.5",
            ".5",
            "+1",
            "1e",
            "1e+",
            "1e-",
            "1.e5",
            "-",
            "--1",
            "1-",
            "0x10",
            "1_000",
            "1.5.2",
            "e5",
            "- 1",
        ] {
            assert!(from_json(bad).is_err(), "{}", bad);
        }
        assert!(matches!(from_json("-0"), Ok(Value::Int(0))));
        assert!(matches!(from_json("0e0"), Ok(Value::Float(n)) if n == 0.0));
    }

    #[test]
    fn numbers_that_would_be_infinite_are_refused() {
        for bad in [
            "1e400",
            "-1e400",
            "1e999",
            "1.7976931348623159e308",
            "9223372036854775808",
            "-9223372036854775809",
        ] {
            assert!(from_json(bad).is_err(), "{}", bad);
        }
        assert!(from_json("1.7976931348623157e308").is_ok());
        assert!(matches!(from_json("9223372036854775807"), Ok(Value::Int(i64::MAX))));
        assert!(matches!(from_json("-9223372036854775808"), Ok(Value::Int(i64::MIN))));
        // 1e-400 is zero, which is a number
        assert!(matches!(from_json("1e-400"), Ok(Value::Float(n)) if n == 0.0));
        // and inside a document, an array
        assert!(from_json(r#"{"x":1e400}"#).is_err());
        assert!(from_json("[1, 2, 1e400]").is_err());
    }

    #[test]
    fn a_stored_document_depth_is_one_less_than_the_parser_allows() {
        let nest = |n: usize| format!("{}1{}", "[".repeat(n), "]".repeat(n));
        let entry = |doc: &str| format!(r#"{{"doc":{}}}"#, doc);
        assert!(from_json(&entry(&nest(MAX_DOC_DEPTH))).is_ok());
        assert!(from_json(&entry(&nest(MAX_DOC_DEPTH + 1))).is_err());
    }

    #[test]
    fn a_request_can_only_hold_so_many_values() {
        let many = |n: usize| format!("[{}]", vec!["1"; n].join(","));
        // the array is a value too
        assert!(from_json(&many(MAX_VALUES - 1)).is_ok());
        let error = from_json(&many(MAX_VALUES)).err().unwrap();
        assert!(matches!(error, Error::Limit(_)));
        assert!(from_json(&many(MAX_VALUES + 1000)).is_err());

        // documents count their values, and the keys come with them
        let fields: Vec<String> = (0..MAX_VALUES).map(|i| format!("\"k{}\":1", i)).collect();
        assert!(from_json(&format!("{{{}}}", fields.join(","))).is_err());
        // nested ones count together
        let half = vec!["1"; MAX_VALUES / 2].join(",");
        assert!(from_json(&format!("[[{}],[{}],[{}]]", half, half, half)).is_err());
    }

    #[test]
    fn a_date_round_trips_as_milliseconds() {
        for ms in [0, 1_700_000_000_123, -1, -62_135_596_800_000, i64::MAX, i64::MIN] {
            let text = to_json(&Value::Date(ms));
            assert_eq!(text, format!(r#"{{"$date":{}}}"#, ms));
            assert!(matches!(from_json(&text), Ok(Value::Date(parsed)) if parsed == ms));
        }
        let doc = from_json(r#"{"made":{"$date":5},"list":[{"$date":6}]}"#).unwrap();
        assert_eq!(to_json(&doc), r#"{"list":[{"$date":6}],"made":{"$date":5}}"#);
    }

    #[test]
    fn something_that_only_looks_like_a_date_stays_a_document() {
        for text in [
            r#"{"$date":"2020-01-01"}"#,
            r#"{"$date":1.5}"#,
            r#"{"$date":1,"x":1}"#,
            r#"{"$date":null}"#,
        ] {
            assert!(matches!(from_json(text), Ok(Value::Document(_))), "{}", text);
        }
    }
}
