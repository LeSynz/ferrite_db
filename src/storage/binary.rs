use crate::document::document::Document;
use crate::document::fields::Fields;
use crate::document::json::{ object_id_or_document, MAX_DEPTH, MAX_VALUES };
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::error::Error;

const NULL: u8 = 0;
const FALSE: u8 = 1;
const TRUE: u8 = 2;
const INT: u8 = 3;
const FLOAT: u8 = 4;
const STRING: u8 = 5;
const ID: u8 = 6;
const ARRAY: u8 = 7;
const DOCUMENT: u8 = 8;
const DATE: u8 = 9;
const REGEX: u8 = 10;

const PREALLOCATE: usize = 1024;

// little endian. a string is a u32 length and its bytes, an array or document a u32 count and the items
pub fn put_u32(out: &mut Vec<u8>, n: u32) {
    out.extend_from_slice(&n.to_le_bytes());
}

pub fn put_string(out: &mut Vec<u8>, text: &str) {
    put_u32(out, text.len() as u32);
    out.extend_from_slice(text.as_bytes());
}

pub fn put_id(out: &mut Vec<u8>, id: &ObjectId) {
    out.extend_from_slice(id.as_bytes());
}

// the log keeps the order fields were added in, the wire writes them by name like JSON does
pub fn put_document(out: &mut Vec<u8>, doc: &Document, by_name: bool) {
    put_u32(out, doc.fields.len() as u32);
    if by_name {
        doc.fields.for_each_by_name(|name, value| {
            put_string(out, name);
            put_value(out, value, true);
        });
    } else {
        for (name, value) in &doc.fields {
            put_string(out, name);
            put_value(out, value, false);
        }
    }
}

pub fn put_value(out: &mut Vec<u8>, value: &Value, by_name: bool) {
    match value {
        Value::Null => out.push(NULL),
        Value::Bool(false) => out.push(FALSE),
        Value::Bool(true) => out.push(TRUE),
        Value::Int(n) => {
            out.push(INT);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::Float(n) => {
            out.push(FLOAT);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::String(text) => {
            out.push(STRING);
            put_string(out, text);
        }
        Value::ObjectId(id) => {
            out.push(ID);
            put_id(out, id);
        }
        Value::Date(ms) => {
            out.push(DATE);
            out.extend_from_slice(&ms.to_le_bytes());
        }
        Value::Regex(re) => {
            out.push(REGEX);
            put_string(out, &re.pattern);
            put_string(out, &re.options);
        }
        Value::Array(items) => {
            out.push(ARRAY);
            put_u32(out, items.len() as u32);
            for item in items {
                put_value(out, item, by_name);
            }
        }
        Value::Document(doc) => {
            out.push(DOCUMENT);
            put_document(out, doc, by_name);
        }
    }
}

pub struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    budget: usize,
    wire: bool,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Reader<'a> {
        Reader { bytes, pos: 0, budget: usize::MAX, wire: false }
    }

    // for bytes from a client: the limits JSON has, at most MAX_VALUES values and no NaN or infinity
    pub fn for_wire(bytes: &'a [u8]) -> Reader<'a> {
        Reader { bytes, pos: 0, budget: MAX_VALUES, wire: true }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.saturating_add(n);
        if end > self.bytes.len() {
            return Err(Error::storage("the entry ends too soon"));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], Error> {
        self.take(n)
    }

    pub fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    pub fn u32(&mut self) -> Result<u32, Error> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    // checks a count read from the file against what is left, so a bad one can't make a huge list
    pub fn count(&mut self, least: usize) -> Result<usize, Error> {
        let count = self.u32()? as usize;
        if count > (self.bytes.len() - self.pos) / least {
            return Err(Error::storage("a count is bigger than the entry"));
        }
        Ok(count)
    }

    pub fn string(&mut self) -> Result<String, Error> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        match std::str::from_utf8(bytes) {
            Ok(text) => Ok(text.to_string()),
            Err(_) => Err(Error::storage("a string is not valid UTF-8")),
        }
    }

    pub fn id(&mut self) -> Result<ObjectId, Error> {
        let bytes = self.take(12)?;
        let mut id = [0u8; 12];
        id.copy_from_slice(bytes);
        Ok(ObjectId::from_bytes(id))
    }

    pub fn document(&mut self) -> Result<Document, Error> {
        self.document_at(1)
    }

    fn document_at(&mut self, depth: usize) -> Result<Document, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::limit("values are nested too deep"));
        }
        // a name is 4 bytes of length and a value is at least 1
        let count = self.count(5)?;
        let mut fields = Fields::with_capacity(count.min(PREALLOCATE));
        for _ in 0..count {
            let name = self.string()?;
            fields.insert(name, self.value_at(depth)?);
        }
        Ok(Document { fields })
    }

    fn value_at(&mut self, depth: usize) -> Result<Value, Error> {
        if self.budget == 0 {
            return Err(Error::limit(format!("more than {} values", MAX_VALUES)));
        }
        self.budget -= 1;
        match self.byte()? {
            NULL => Ok(Value::Null),
            FALSE => Ok(Value::Bool(false)),
            TRUE => Ok(Value::Bool(true)),
            INT => {
                let bytes = self.take(8)?;
                Ok(Value::Int(i64::from_le_bytes(bytes.try_into().unwrap())))
            }
            FLOAT => {
                let bytes = self.take(8)?;
                let n = f64::from_le_bytes(bytes.try_into().unwrap());
                if self.wire && !n.is_finite() {
                    return Err(Error::bad_request("a number can't be NaN or infinity"));
                }
                Ok(Value::Float(n))
            }
            STRING => Ok(Value::String(self.string()?)),
            ID => Ok(Value::ObjectId(self.id()?)),
            DATE => {
                let bytes = self.take(8)?;
                Ok(Value::Date(i64::from_le_bytes(bytes.try_into().unwrap())))
            }
            REGEX => {
                let pattern = self.string()?;
                let options = self.string()?;
                match Value::regex(&pattern, &options) {
                    Some(regex) => Ok(regex),
                    None => Err(Error::storage("a regex has options besides i, m, s and x")),
                }
            }
            ARRAY => {
                if depth + 1 > MAX_DEPTH {
                    return Err(Error::limit("values are nested too deep"));
                }
                let count = self.count(1)?;
                let mut items = Vec::with_capacity(count.min(PREALLOCATE));
                for _ in 0..count {
                    items.push(self.value_at(depth + 1)?);
                }
                Ok(Value::Array(items))
            }
            DOCUMENT => {
                let doc = self.document_at(depth + 1)?;
                if self.wire {
                    return Ok(object_id_or_document(doc));
                }
                Ok(Value::Document(doc))
            }
            tag => Err(Error::storage(format!("unknown value type {}", tag))),
        }
    }

    pub fn finish(&self) -> Result<(), Error> {
        if self.pos != self.bytes.len() {
            return Err(Error::storage("there are bytes after the end of the entry"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(pairs: Vec<(&str, Value)>) -> Document {
        Document::from_pairs(pairs)
    }

    fn write(doc: &Document) -> Vec<u8> {
        let mut out = Vec::new();
        put_document(&mut out, doc, false);
        out
    }

    fn read(bytes: &[u8]) -> Result<Document, Error> {
        let mut reader = Reader::new(bytes);
        let doc = reader.document()?;
        reader.finish()?;
        Ok(doc)
    }

    fn nested(levels: usize) -> Document {
        let mut doc = doc(vec![("end", Value::Int(1))]);
        for _ in 1..levels {
            doc = doc_with("in", Value::Document(doc));
        }
        doc
    }

    fn doc_with(name: &str, value: Value) -> Document {
        doc(vec![(name, value)])
    }

    #[test]
    fn every_kind_of_value_reads_back_the_same() {
        let id = ObjectId::new();
        let original = doc(
            vec![
                ("null", Value::Null),
                ("yes", Value::Bool(true)),
                ("no", Value::Bool(false)),
                ("small", Value::Int(-7)),
                ("min", Value::Int(i64::MIN)),
                ("max", Value::Int(i64::MAX)),
                ("half", Value::Float(2.5)),
                ("one", Value::Float(1.0)),
                ("text", Value::String(String::from("héllo 日本 😀 \"q\" \t \n \0"))),
                ("empty", Value::String(String::new())),
                ("id", Value::ObjectId(id)),
                ("when", Value::Date(1_700_000_000_123)),
                ("before", Value::Date(-62_135_596_800_000)),
                ("re", Value::regex("^a.*\\d$", "mi").unwrap()),
                (
                    "list",
                    Value::Array(
                        vec![
                            Value::Int(1),
                            Value::Array(vec![]),
                            Value::Document(doc(vec![("a", Value::Null)]))
                        ]
                    ),
                ),
                ("inner", Value::Document(doc(vec![("b", Value::Document(Document::new()))])))
            ]
        );
        assert!(read(&write(&original)).unwrap() == original);
    }

    #[test]
    fn a_log_without_regexes_reads_as_before_and_a_bad_regex_is_refused() {
        // an entry as an older version wrote it: a date, no regex tag anywhere
        let mut old = vec![1, 0, 0, 0, 1, 0, 0, 0, b'd', DATE];
        old.extend_from_slice(&5i64.to_le_bytes());
        assert!(read(&old).unwrap() == doc(vec![("d", Value::Date(5))]));

        let mut bytes = vec![1, 0, 0, 0, 1, 0, 0, 0, b'r', REGEX];
        put_string(&mut bytes, "x");
        put_string(&mut bytes, "gi");
        assert!(read(&bytes).is_err());
        let mut bytes = vec![1, 0, 0, 0, 1, 0, 0, 0, b'r', REGEX];
        put_string(&mut bytes, "x");
        put_string(&mut bytes, "im");
        assert!(read(&bytes).unwrap() == doc(vec![("r", Value::regex("x", "im").unwrap())]));
    }

    #[test]
    fn floats_keep_their_exact_bits_including_nan_and_infinity() {
        let numbers = [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -0.0,
            0.0,
            f64::MIN_POSITIVE,
            1e308,
        ];
        for n in numbers {
            let back = read(&write(&doc_with("n", Value::Float(n)))).unwrap();
            let Some(Value::Float(m)) = back.fields.get("n") else { panic!("not a float") };
            assert_eq!(m.to_bits(), n.to_bits());
        }
    }

    #[test]
    fn an_int_and_a_float_stay_apart() {
        let back = read(
            &write(&doc(vec![("i", Value::Int(1)), ("f", Value::Float(1.0))]))
        ).unwrap();
        assert!(matches!(back.fields.get("i"), Some(Value::Int(1))));
        assert!(matches!(back.fields.get("f"), Some(Value::Float(_))));
    }

    #[test]
    fn a_document_cut_at_any_byte_is_an_error_and_not_a_panic() {
        let whole = write(
            &doc(
                vec![
                    ("a", Value::String(String::from("日本語"))),
                    ("b", Value::Array(vec![Value::Int(1), Value::Float(2.0), Value::Null])),
                    ("c", Value::Document(doc(vec![("d", Value::ObjectId(ObjectId::new()))])))
                ]
            )
        );
        assert!(read(&whole).is_ok());
        for cut in 0..whole.len() {
            assert!(read(&whole[..cut]).is_err(), "cut at {}", cut);
        }
    }

    #[test]
    fn bytes_left_over_are_refused() {
        let mut bytes = write(&doc_with("a", Value::Int(1)));
        bytes.push(0);
        assert!(read(&bytes).is_err());
    }

    #[test]
    fn a_count_that_is_bigger_than_the_entry_is_refused_without_making_the_list() {
        let mut bytes = Vec::new();
        put_u32(&mut bytes, 1);
        put_string(&mut bytes, "a");
        bytes.push(ARRAY);
        put_u32(&mut bytes, u32::MAX);
        assert!(read(&bytes).is_err());

        let mut bytes = Vec::new();
        put_u32(&mut bytes, u32::MAX);
        assert!(read(&bytes).is_err());
    }

    #[test]
    fn lists_and_documents_longer_than_the_first_reservation_read_back_whole() {
        let items: Vec<Value> = (0..(PREALLOCATE as i64) * 3 + 1).map(Value::Int).collect();
        let mut doc = Document::new();
        for n in 0..PREALLOCATE * 3 + 1 {
            doc.fields.insert(format!("f{}", n), Value::Int(n as i64));
        }
        let original = doc_with("a", Value::Array(items.clone()));
        let back = read(&write(&original)).unwrap();
        assert!(matches!(back.fields.get("a"), Some(Value::Array(found)) if *found == items));
        assert!(read(&write(&doc)).unwrap() == doc);

        let mut bytes = Vec::new();
        put_u32(&mut bytes, 1);
        put_string(&mut bytes, "a");
        bytes.push(ARRAY);
        put_u32(&mut bytes, 100_000);
        bytes.extend_from_slice(&[NULL; 100_000]);
        let Some(Value::Array(nulls)) = read(&bytes).unwrap().fields.remove("a") else {
            panic!("not an array");
        };
        assert_eq!(nulls.len(), 100_000);
    }

    #[test]
    fn a_bad_tag_or_bad_text_is_refused() {
        let mut bytes = Vec::new();
        put_u32(&mut bytes, 1);
        put_string(&mut bytes, "a");
        bytes.push(99);
        assert!(read(&bytes).is_err());

        let mut bytes = Vec::new();
        put_u32(&mut bytes, 1);
        put_u32(&mut bytes, 2);
        bytes.extend_from_slice(&[0xff, 0xfe]);
        bytes.push(NULL);
        assert!(read(&bytes).is_err());
    }

    #[test]
    fn nesting_is_limited_so_that_a_bad_file_can_not_overflow_the_stack() {
        assert!(read(&write(&nested(MAX_DEPTH))).is_ok());
        assert!(read(&write(&nested(MAX_DEPTH + 1))).is_err());

        let mut deep = Value::Int(1);
        for _ in 0..MAX_DEPTH + 1 {
            deep = Value::Array(vec![deep]);
        }
        assert!(read(&write(&doc_with("a", deep))).is_err());
        let mut bytes = vec![1, 0, 0, 0, 1, 0, 0, 0, b'a'];
        bytes.extend([ARRAY, 1, 0, 0, 0].repeat(100_000));
        assert!(read(&bytes).is_err());
    }

    #[test]
    fn noise_never_panics() {
        let mut seed = 12345u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as u8
        };
        for _ in 0..20_000 {
            let len = (next() % 40) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| next()).collect();
            let _ = read(&bytes);
        }
    }
}
