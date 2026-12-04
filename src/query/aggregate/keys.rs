use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{ AtomicBool, Ordering };

use crate::document::document::Document;
use crate::document::value::Value;
use crate::error::Error;

// what one stage that has to hold documents may hold, the same as MongoDB's 100 MB
pub const STAGE_MEMORY: usize = 100 << 20;

const MAX_VALUE: usize = 16 << 20;

pub fn check_size(size: usize) -> Result<(), Error> {
    if size > MAX_VALUE {
        return Err(Error::limit("a value would be bigger than 16 MiB"));
    }
    Ok(())
}

// below this a stage runs even when the server is at its memory limit
const SMALL: usize = 1 << 20;

pub struct Budget {
    used: usize,
    full: Arc<AtomicBool>,
}

impl Budget {
    pub fn new(full: Arc<AtomicBool>) -> Budget {
        Budget { used: 0, full }
    }

    pub fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.used = self.used.saturating_add(bytes);
        if self.used > STAGE_MEMORY {
            return Err(
                Error::limit(
                    format!(
                        "would hold more than {} MiB, match or limit earlier",
                        STAGE_MEMORY >> 20
                    )
                )
            );
        }
        if self.used > SMALL && self.full.load(Ordering::Relaxed) {
            return Err(Error::limit("the server is at its memory limit"));
        }
        Ok(())
    }
}

const ALLOCATION: usize = 16;

pub fn cost(value: &Value) -> usize {
    size_of::<Value>() +
        (match value {
            Value::String(text) => text.len() + ALLOCATION,
            Value::Array(items) => items.iter().map(cost).sum::<usize>() + ALLOCATION,
            Value::Document(doc) => document_cost(doc),
            Value::Regex(re) => re.pattern.len() + re.options.len() + 2 * ALLOCATION,
            _ => 0,
        })
}

pub fn document_cost(doc: &Document) -> usize {
    let fields: usize = doc.fields
        .iter()
        .map(|(_, value)| size_of::<Arc<str>>() + cost(value))
        .sum();
    size_of::<Document>() + ALLOCATION + fields
}

// two values that are equal (1 and 1.0, documents with the same fields in any order) give the same bytes
pub fn encode_key(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.push(0),
        Value::Bool(flag) => out.extend([1, *flag as u8]),
        Value::Int(n) => whole(*n, out),
        Value::Float(f) => {
            if f.fract() == 0.0 && *f >= -9223372036854775808.0 && *f < 9223372036854775808.0 {
                whole(*f as i64, out);
            } else {
                out.push(3);
                let f = if f.is_nan() { f64::NAN } else { *f };
                out.extend(f.to_bits().to_le_bytes());
            }
        }
        Value::String(text) => {
            out.push(4);
            out.extend((text.len() as u64).to_le_bytes());
            out.extend(text.as_bytes());
        }
        Value::ObjectId(id) => {
            out.push(5);
            out.extend(id.as_bytes());
        }
        Value::Date(ms) => {
            out.push(6);
            out.extend(ms.to_le_bytes());
        }
        Value::Regex(re) => {
            out.push(9);
            out.extend((re.pattern.len() as u64).to_le_bytes());
            out.extend(re.pattern.as_bytes());
            out.extend(re.options.as_bytes());
        }
        Value::Array(items) => {
            out.push(7);
            out.extend((items.len() as u64).to_le_bytes());
            for item in items {
                encode_key(item, out);
            }
        }
        Value::Document(doc) => {
            out.push(8);
            out.extend((doc.fields.len() as u64).to_le_bytes());
            let mut fields: Vec<_> = doc.fields.iter().collect();
            fields.sort_unstable_by(|a, b| a.0.cmp(b.0));
            for (name, value) in fields {
                out.extend((name.len() as u64).to_le_bytes());
                out.extend(name.as_bytes());
                encode_key(value, out);
            }
        }
    }
}

fn whole(n: i64, out: &mut Vec<u8>) {
    out.push(2);
    out.extend(n.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(value: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        encode_key(value, &mut out);
        out
    }

    fn doc(pairs: Vec<(&str, Value)>) -> Value {
        Value::Document(Document::from_pairs(pairs))
    }

    #[test]
    fn equal_numbers_have_the_same_key() {
        assert_eq!(key(&Value::Int(1)), key(&Value::Float(1.0)));
        assert_eq!(key(&Value::Int(0)), key(&Value::Float(-0.0)));
        assert_eq!(key(&Value::Int(1 << 60)), key(&Value::Float((1u64 << 60) as f64)));
        assert_ne!(key(&Value::Int(1)), key(&Value::Float(1.5)));
        assert_ne!(key(&Value::Int((1 << 53) + 1)), key(&Value::Float((1u64 << 53) as f64)));
        assert_eq!(key(&Value::Float(f64::NAN)), key(&Value::Float(-f64::NAN)));
    }

    #[test]
    fn different_types_have_different_keys() {
        let values = [
            Value::Null,
            Value::Bool(false),
            Value::Int(0),
            Value::String(String::new()),
            Value::Date(0),
            Value::Array(vec![]),
            doc(vec![]),
        ];
        for (i, a) in values.iter().enumerate() {
            for (j, b) in values.iter().enumerate() {
                assert_eq!(key(a) == key(b), i == j);
            }
        }
    }

    #[test]
    fn documents_do_not_depend_on_field_order_and_strings_do_not_run_together() {
        let a = doc(vec![("x", Value::Int(1)), ("y", Value::Int(2))]);
        let b = doc(vec![("y", Value::Int(2)), ("x", Value::Int(1))]);
        assert_eq!(key(&a), key(&b));

        let ab = Value::Array(vec![Value::String("a".into()), Value::String("b".into())]);
        let joined = Value::Array(vec![Value::String("ab".into())]);
        assert_ne!(key(&ab), key(&joined));
    }

    #[test]
    fn a_budget_refuses_past_its_limit_and_when_the_server_is_full() {
        let full = Arc::new(AtomicBool::new(false));
        let mut budget = Budget::new(full.clone());
        assert!(budget.charge(STAGE_MEMORY).is_ok());
        let error = budget.charge(1).unwrap_err();
        assert_eq!(error.code(), "limit");
        assert!(error.message().starts_with("would hold more than 100 MiB"));

        let mut small = Budget::new(full.clone());
        full.store(true, Ordering::Relaxed);
        assert!(small.charge(1000).is_ok());
        assert!(small.charge(SMALL).is_err());
    }
}
