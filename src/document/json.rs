use std::borrow::Cow;
use std::fmt::Write;
use std::sync::Arc;

use super::document::Document;
use super::fields::Name;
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
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Int(n) => {
            let _ = write!(out, "{}", n);
        }
        Value::Float(n) => write_float(out, *n),
        Value::String(s) => write_string(out, s),
        Value::ObjectId(id) => {
            let _ = write!(out, "{{\"$oid\":\"{}\"}}", id);
        }
        Value::Date(ms) => {
            let _ = write!(out, "{{\"$date\":{}}}", ms);
        }
        Value::Regex(re) => {
            out.push_str("{\"$regularExpression\":{\"pattern\":");
            write_string(out, &re.pattern);
            out.push_str(",\"options\":");
            write_string(out, &re.options);
            out.push_str("}}");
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

// {:?} keeps 1e300 short and always has a '.' or an 'e'
fn write_float(out: &mut String, n: f64) {
    if n.is_finite() {
        let _ = write!(out, "{:?}", n);
    } else {
        out.push_str("null");
    }
}

fn write_string(out: &mut String, text: &str) {
    out.push('"');
    let mut run = 0;
    for (i, byte) in text.bytes().enumerate() {
        if !matches!(byte, b'"' | b'\\' | 0..=0x1f) {
            continue;
        }
        out.push_str(&text[run..i]);
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            _ => {
                let _ = write!(out, "\\u{:04x}", byte);
            }
        }
        run = i + 1;
    }
    out.push_str(&text[run..]);
    out.push('"');
}

fn write_document(out: &mut String, doc: &Document) {
    out.push('{');
    let mut first = true;
    doc.fields.for_each_by_name(|name, value| {
        if !first {
            out.push(',');
        }
        first = false;
        write_string(out, name);
        out.push(':');
        write_value(out, value);
    });
    out.push('}');
}

// deeper than this could overflow the parser's stack
pub const MAX_DEPTH: usize = 100;

// a 16 MiB line of 1s is eight million values and passed a gigabyte once parsed, so the count is capped too
pub const MAX_VALUES: usize = 1_000_000;

// a stored document sits inside a log entry, so it gets one level less or it could not be read back
pub const MAX_DOC_DEPTH: usize = MAX_DEPTH - 1;

pub fn from_json(text: &str) -> Result<Value, Error> {
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        pos: 0,
        depth: 0,
        values: 0,
    };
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

impl<'a> Parser<'a> {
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
            Some(b'"') => Ok(Value::String(self.string()?.into_owned())),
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
            let name = self.name()?;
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

    fn string(&mut self) -> Result<Cow<'a, str>, Error> {
        self.expect(b'"')?;
        let text = self.text;
        let start = self.pos;
        let mut run = start;
        let mut out: Option<String> = None;

        loop {
            let Some(&byte) = self.bytes.get(self.pos) else {
                return Err(self.error("unterminated string"));
            };
            match byte {
                b'"' => {
                    let end = self.pos;
                    self.pos += 1;
                    return Ok(match out {
                        Some(mut done) => {
                            done.push_str(&text[run..end]);
                            Cow::Owned(done)
                        }
                        None => Cow::Borrowed(&text[start..end]),
                    });
                }
                b'\\' => {
                    let out = out.get_or_insert_with(String::new);
                    out.push_str(&text[run..self.pos]);
                    self.pos += 1;
                    out.push(self.escape()?);
                    run = self.pos;
                }
                0..=0x1f => {
                    self.pos += 1;
                    return Err(self.error("control character in string"));
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
    }

    fn name(&mut self) -> Result<Name, Error> {
        Ok(Arc::from(&*self.string()?))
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

// {"$oid": "..."} is an id and {"$date": milliseconds} a date, as to_json writes them.
// {"$regularExpression": {"pattern": "...", "options": "i"}} is a regex, MongoDB's own spelling,
// since {"$regex": ...} is also the filter operator and can't be told apart from it
pub fn object_id_or_document(doc: Document) -> Value {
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
        if let Some(Value::Document(inner)) = doc.fields.get("$regularExpression") {
            if let Some(regex) = regex_value(inner) {
                return regex;
            }
        }
    }
    Value::Document(doc)
}

// anything but i, m, s and x in the options leaves it a plain document
fn regex_value(inner: &Document) -> Option<Value> {
    let Some(Value::String(pattern)) = inner.fields.get("pattern") else {
        return None;
    };
    let options = match inner.fields.get("options") {
        None => "",
        Some(Value::String(options)) => options,
        Some(_) => return None,
    };
    if inner.fields.keys().any(|key| key != "pattern" && key != "options") {
        return None;
    }
    Value::regex(pattern, options)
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
    fn floats_are_short_and_read_back_the_same() {
        for (n, text) in [
            (1e300, "1e300"),
            (5e-324, "5e-324"),
            (1e16, "1e16"),
            (1e21, "1e21"),
            (1.5e-7, "1.5e-7"),
            (123456.0, "123456.0"),
            (0.1, "0.1"),
            (-0.0, "-0.0"),
            (f64::MAX, "1.7976931348623157e308"),
            (f64::MIN_POSITIVE, "2.2250738585072014e-308"),
        ] {
            assert_eq!(to_json(&Value::Float(n)), text);
            let Ok(Value::Float(back)) = from_json(text) else { panic!("{} is not a float", text) };
            assert_eq!(back.to_bits(), n.to_bits(), "{}", text);
        }
        for n in [1.0, 2.0, 1e15, 9007199254740993.0, 1e100, -1e-100, 0.30000000000000004] {
            assert!(
                matches!(round_trip(&Value::Float(n)), Value::Float(back) if back == n),
                "{}",
                n
            );
        }
        assert!(to_json(&Value::Float(-f64::MAX)).len() < 30);
    }

    #[test]
    fn writes_strings_with_runs_of_plain_text_between_escapes() {
        assert_eq!(to_json(&s("")), r#""""#);
        assert_eq!(to_json(&s("plain é 日本")), "\"plain é 日本\"");
        assert_eq!(to_json(&s("\"")), r#""\"""#);
        assert_eq!(to_json(&s("a\u{1}b\u{1f}")), r#""a\u0001b\u001f""#);
        assert_eq!(to_json(&s("\\\\x\n")), r#""\\\\x\n""#);
        assert_eq!(to_json(&s("é\té")), "\"é\\té\"");
        let text = "a\"b\\c\nd\re\tf\u{0}g é 😀 \u{7f}";
        assert!(round_trip(&s(text)).equals(&s(text)));
    }

    #[test]
    fn parses_strings_with_escapes_anywhere() {
        for (json, want) in [
            (r#""""#, ""),
            (r#""\n""#, "\n"),
            (r#""a\n""#, "a\n"),
            (r#""\na""#, "\na"),
            (r#""a\\\"b""#, "a\\\"b"),
            (r#""ééé""#, "ééé"),
            (r#""😀x""#, "😀x"),
            (r#""plain 日本""#, "plain 日本"),
        ] {
            let Ok(Value::String(text)) = from_json(json) else { panic!("{}", json) };
            assert_eq!(text, want, "{}", json);
        }
        let Ok(Value::Document(doc)) = from_json(r#"{"a\tb":1,"plain":2,"A":3}"#) else {
            panic!("not a document")
        };
        assert!(doc.fields.contains_key("a\tb") && doc.fields.contains_key("A"));
        assert!(doc.fields.contains_key("plain"));
        assert!(from_json("\"abc").is_err());
        assert!(from_json("\"abc\\").is_err());
        assert!(from_json("\"a\\n").is_err());
        assert!(from_json("\"a\u{1}\"").is_err());
        assert!(from_json("\"a\\n\u{1}\"").is_err());
    }

    #[test]
    fn a_repeated_name_keeps_the_last_value_in_the_first_place() {
        let Ok(Value::Document(doc)) = from_json(r#"{"a":1,"b":2,"a":3}"#) else { panic!() };
        assert_eq!(doc.fields.len(), 2);
        assert!(doc.fields.get("a") == Some(&Value::Int(3)));
        assert_eq!(doc.fields.keys().collect::<Vec<_>>(), ["a", "b"]);
    }

    #[test]
    fn fields_are_written_in_order_of_name_in_lists_and_maps() {
        for size in [5usize, 24, 25, 60] {
            let pairs: Vec<(String, Value)> = (0..size)
                .rev()
                .map(|i| (format!("k{:02}", i), Value::Int(i as i64)))
                .collect();
            let doc = Document::from_pairs(
                pairs
                    .iter()
                    .map(|(n, v)| (n.as_str(), v.clone()))
                    .collect()
            );
            let want: Vec<String> = (0..size).map(|i| format!("\"k{:02}\":{}", i, i)).collect();
            assert_eq!(to_json(&Value::Document(doc)), format!("{{{}}}", want.join(",")));
        }
    }

    #[test]
    fn ids_and_dates_are_written_in_place() {
        let id = ObjectId::from_hex("0123456789abcdef01234567").unwrap();
        assert_eq!(to_json(&Value::ObjectId(id)), r#"{"$oid":"0123456789abcdef01234567"}"#);
        assert_eq!(to_json(&Value::Date(-5)), r#"{"$date":-5}"#);
        assert_eq!(to_json(&Value::Bool(false)), "false");
        assert_eq!(to_json(&Value::Int(i64::MIN)), "-9223372036854775808");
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
        assert!(matches!(from_json("1e-400"), Ok(Value::Float(n)) if n == 0.0));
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
        assert!(from_json(&many(MAX_VALUES - 1)).is_ok());
        let error = from_json(&many(MAX_VALUES)).err().unwrap();
        assert!(matches!(error, Error::Limit(_)));
        assert!(from_json(&many(MAX_VALUES + 1000)).is_err());

        let fields: Vec<String> = (0..MAX_VALUES).map(|i| format!("\"k{}\":1", i)).collect();
        assert!(from_json(&format!("{{{}}}", fields.join(","))).is_err());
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
    fn a_regex_round_trips_with_sorted_options() {
        let text = r#"{"$regularExpression":{"pattern":"^a\\d","options":"mi"}}"#;
        let re = from_json(text).unwrap();
        assert!(re == Value::regex("^a\\d", "im").unwrap());
        assert_eq!(to_json(&re), r#"{"$regularExpression":{"pattern":"^a\\d","options":"im"}}"#);
        assert!(round_trip(&re) == re);

        let bare = from_json(r#"{"$regularExpression":{"pattern":"x"}}"#).unwrap();
        assert!(bare == Value::regex("x", "").unwrap());
        let text = r#"[{"$regularExpression":{"pattern":"x","options":"ii"}}]"#;
        let twice = from_json(text).unwrap();
        assert_eq!(to_json(&twice), text.replace("ii", "i"));
    }

    #[test]
    fn something_that_only_looks_like_a_regex_stays_a_document() {
        for text in [
            r#"{"$regularExpression":{"pattern":"x","options":"g"}}"#,
            r#"{"$regularExpression":{"pattern":"x","options":1}}"#,
            r#"{"$regularExpression":{"options":"i"}}"#,
            r#"{"$regularExpression":{"pattern":"x","other":1}}"#,
            r#"{"$regularExpression":"x"}"#,
            r#"{"$regularExpression":{"pattern":"x"},"y":1}"#,
            r#"{"$regex":"x","$options":"i"}"#,
        ] {
            assert!(matches!(from_json(text), Ok(Value::Document(_))), "{}", text);
        }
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

    #[test]
    #[ignore]
    fn document_bench() {
        use std::hint::black_box;
        use std::time::Instant;

        fn time(name: &str, runs: u32, mut work: impl FnMut()) {
            let start = Instant::now();
            for _ in 0..runs {
                work();
            }
            let per = (start.elapsed().as_nanos() as f64) / (runs as f64);
            println!("{:<34} {:>9.0} ns", name, per);
        }

        let person = |n: i64| {
            Document::from_pairs(
                vec![
                    ("_id", Value::ObjectId(ObjectId::new())),
                    ("n", Value::Int(n)),
                    ("name", Value::String(format!("user{}", n))),
                    ("score", Value::Float((n as f64) * 1.5)),
                    ("active", Value::Bool(n % 2 == 0)),
                    ("tags", Value::Array(vec![s("a"), s("b"), s("c")]))
                ]
            )
        };
        let docs: Vec<Value> = (0..100).map(|n| Value::Document(person(n))).collect();
        let list = Value::Array(docs);
        let json = to_json(&list);
        time("write 100 documents", 5_000, || {
            black_box(to_json(black_box(&list)));
        });
        time("parse 100 documents", 5_000, || {
            black_box(from_json(black_box(&json)).unwrap());
        });

        let long = s(&"some plain text ".repeat(64));
        let long_json = to_json(&long);
        time("write a 1 KiB string", 200_000, || {
            black_box(to_json(black_box(&long)));
        });
        time("parse a 1 KiB string", 200_000, || {
            black_box(from_json(black_box(&long_json)).unwrap());
        });
        let escaped = s(&"line\n\"quoted\" tab\t ".repeat(40));
        let escaped_json = to_json(&escaped);
        time("write a string with escapes", 200_000, || {
            black_box(to_json(black_box(&escaped)));
        });
        time("parse a string with escapes", 200_000, || {
            black_box(from_json(black_box(&escaped_json)).unwrap());
        });

        let ids = Value::Array((0..100).map(|_| Value::ObjectId(ObjectId::new())).collect());
        time("write 100 ids", 20_000, || {
            black_box(to_json(black_box(&ids)));
        });
        let numbers = Value::Array((0..1000).map(|n| Value::Float((n as f64) * 0.37)).collect());
        time("write 1000 floats", 5_000, || {
            black_box(to_json(black_box(&numbers)));
        });
        let ints = format!(
            "[{}]",
            (0..1000)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        time("parse 1000 ints", 20_000, || {
            black_box(from_json(black_box(&ints)).unwrap());
        });
        let rows = format!("[{}]", vec!["[1,2,3,4,5]"; 100].join(","));
        time("parse 100 small arrays", 20_000, || {
            black_box(from_json(black_box(&rows)).unwrap());
        });

        let a = person(1);
        let b = person(2);
        let (a, b) = (Value::Document(a), Value::Document(b));
        time("sort_cmp of two documents", 500_000, || {
            black_box(black_box(&a).sort_cmp(black_box(&b)));
        });

        let same = a.clone();
        time("sort_cmp of equal documents", 500_000, || {
            black_box(black_box(&a).sort_cmp(black_box(&same)));
        });

        let Value::Document(doc) = &a else { unreachable!() };
        time("with_values, path in a document", 5_000_000, || {
            doc.with_values(black_box("name"), |v| {
                black_box(v.len());
            });
        });
        time("with_values, through a scalar", 2_000_000, || {
            doc.with_values(black_box("name.x.y"), |v| {
                black_box(v.len());
            });
        });
        time("with_values, array of documents", 2_000_000, || {
            doc.with_values(black_box("tags.x"), |v| {
                black_box(v.len());
            });
        });
        let mut target = doc.clone();
        time("set_path, int", 2_000_000, || {
            target.set_path(black_box("n"), Value::Int(3)).unwrap();
        });
        let big = Value::Array(vec![Value::Int(1); 2000]);
        time("depth of array of 2000", 200_000, || {
            black_box(black_box(&big).depth());
        });
        time("clone array of 2000", 200_000, || {
            black_box(black_box(&big).clone());
        });
        time("set_path, array of 2000", 200_000, || {
            target.set_path(black_box("tags"), black_box(big.clone())).unwrap();
        });
        time("ObjectId::new", 5_000_000, || {
            black_box(ObjectId::new());
        });
    }
}
