use std::cmp::Ordering;

use super::document::Document;
use super::object_id::ObjectId;

#[derive(Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    ObjectId(ObjectId),
    Array(Vec<Value>),
    Document(Document),
}

impl Value {
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Float(b)) => int_float(*a, *b),
            (Value::Float(a), Value::Int(b)) => int_float(*b, *a).map(Ordering::reverse),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }

    // see Document::check_names
    pub fn check_names(&self) -> Result<(), String> {
        match self {
            Value::Document(doc) => doc.check_names(),
            Value::Array(items) => items.iter().try_for_each(|item| item.check_names()),
            _ => Ok(()),
        }
    }

    // Where a value goes when sorting. Unlike `compare` every pair has an answer:
    // null, numbers, strings, documents, arrays, ids, bools, in that order, and
    // NaN before every other number.
    pub fn sort_cmp(&self, other: &Value) -> Ordering {
        let (a, b) = (self.sort_rank(), other.sort_rank());
        if a != b {
            return a.cmp(&b);
        }

        match (self, other) {
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            (Value::String(a), Value::String(b)) => a.cmp(b),
            (Value::ObjectId(a), Value::ObjectId(b)) => a.cmp(b),
            (Value::Array(a), Value::Array(b)) => {
                for (x, y) in a.iter().zip(b) {
                    let order = x.sort_cmp(y);
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                a.len().cmp(&b.len())
            }
            (Value::Document(a), Value::Document(b)) => {
                // fields have no order of their own, so go through them by name
                let (mut a, mut b): (Vec<_>, Vec<_>) = (
                    a.fields.iter().collect(),
                    b.fields.iter().collect(),
                );
                a.sort_by(|x, y| x.0.cmp(y.0));
                b.sort_by(|x, y| x.0.cmp(y.0));
                for (x, y) in a.iter().zip(&b) {
                    let order = x.0.cmp(y.0).then_with(|| x.1.sort_cmp(y.1));
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                a.len().cmp(&b.len())
            }
            (a, b) if a.sort_rank() == 1 => {
                match a.compare(b) {
                    Some(order) => order,
                    None => a.is_nan().cmp(&b.is_nan()).reverse(),
                }
            }
            _ => Ordering::Equal,
        }
    }

    fn sort_rank(&self) -> u8 {
        match self {
            Value::Null => 0,
            Value::Int(_) | Value::Float(_) => 1,
            Value::String(_) => 2,
            Value::Document(_) => 3,
            Value::Array(_) => 4,
            Value::ObjectId(_) => 5,
            Value::Bool(_) => 6,
        }
    }

    fn is_nan(&self) -> bool {
        matches!(self, Value::Float(n) if n.is_nan())
    }

    // unlike ==, Int(1) equals Float(1.0)
    pub fn equals(&self, other: &Value) -> bool {
        match self.compare(other) {
            Some(order) => order == Ordering::Equal,
            None => self == other,
        }
    }
}

// The exact answer, not the one from turning the integer into an f64, which
// rounds above 2^53 and would make Int(2^53 + 1) equal Float(2^53).
fn int_float(i: i64, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    // 2^63 is exact in an f64
    if f >= 9223372036854775808.0 {
        return Some(Ordering::Less);
    }
    if f < -9223372036854775808.0 {
        return Some(Ordering::Greater);
    }

    let whole = f.trunc();
    match i.cmp(&(whole as i64)) {
        Ordering::Equal => (f - whole).partial_cmp(&0.0).map(Ordering::reverse),
        order => Some(order),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_53: i64 = 9007199254740992;

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    // every kind of value, a few of each, in the order sort_cmp should give
    fn in_order() -> Vec<Value> {
        let doc = |pairs: Vec<(&str, Value)>| Value::Document(Document::from_pairs(pairs));
        vec![
            Value::Null,
            Value::Float(f64::NAN),
            Value::Float(f64::NEG_INFINITY),
            Value::Int(i64::MIN),
            Value::Float(-1.5),
            Value::Int(-1),
            Value::Int(0),
            Value::Float(0.5),
            Value::Int(1),
            Value::Int(TWO_53),
            Value::Int(TWO_53 + 1),
            Value::Float(9223372036854775808.0),
            Value::Float(f64::INFINITY),
            s(""),
            s("a"),
            s("ab"),
            s("b"),
            doc(vec![]),
            doc(vec![("a", Value::Int(1))]),
            doc(vec![("a", Value::Int(2))]),
            doc(vec![("a", Value::Int(2)), ("b", Value::Int(0))]),
            doc(vec![("b", Value::Int(0))]),
            Value::Array(vec![]),
            Value::Array(vec![Value::Int(1)]),
            Value::Array(vec![Value::Int(1), Value::Int(2)]),
            Value::Array(vec![Value::Int(2)]),
            Value::ObjectId(ObjectId::new()),
            Value::Bool(false),
            Value::Bool(true),
        ]
    }

    #[test]
    fn sort_cmp_puts_types_and_values_in_order() {
        let values = in_order();
        for (i, a) in values.iter().enumerate() {
            for (j, b) in values.iter().enumerate() {
                assert_eq!(a.sort_cmp(b), i.cmp(&j), "{} against {}", i, j);
            }
        }
    }

    #[test]
    fn sort_cmp_is_a_total_order() {
        // sorting with a comparison that is not one can panic
        let mut values = in_order();
        values.push(Value::Float(TWO_53 as f64));
        values.push(Value::Int(1));
        values.push(Value::Float(1.0));
        values.push(Value::Float(-0.0));
        values.push(Value::Float(f64::NAN));

        for a in &values {
            assert_eq!(a.sort_cmp(a), Ordering::Equal);
            for b in &values {
                assert_eq!(a.sort_cmp(b), b.sort_cmp(a).reverse());
                for c in &values {
                    if a.sort_cmp(b) != Ordering::Greater && b.sort_cmp(c) != Ordering::Greater {
                        assert_ne!(a.sort_cmp(c), Ordering::Greater);
                    }
                }
            }
        }
    }

    #[test]
    fn numbers_are_compared_exactly() {
        let cmp = |a: Value, b: Value| a.compare(&b);

        assert_eq!(cmp(Value::Int(TWO_53 + 1), Value::Float(TWO_53 as f64)), Some(Ordering::Greater));
        assert_eq!(cmp(Value::Float(TWO_53 as f64), Value::Int(TWO_53 + 1)), Some(Ordering::Less));
        assert_eq!(cmp(Value::Int(TWO_53), Value::Float(TWO_53 as f64)), Some(Ordering::Equal));
        assert_eq!(cmp(Value::Int(i64::MAX), Value::Float(9223372036854775808.0)), Some(Ordering::Less));
        assert_eq!(cmp(Value::Int(i64::MIN), Value::Float(-9223372036854775808.0)), Some(Ordering::Equal));
        assert_eq!(cmp(Value::Int(i64::MIN), Value::Float(-1e30)), Some(Ordering::Greater));
        assert_eq!(cmp(Value::Int(5), Value::Float(5.5)), Some(Ordering::Less));
        assert_eq!(cmp(Value::Int(6), Value::Float(5.5)), Some(Ordering::Greater));
        assert_eq!(cmp(Value::Int(-5), Value::Float(-5.5)), Some(Ordering::Greater));
        assert_eq!(cmp(Value::Int(-6), Value::Float(-5.5)), Some(Ordering::Less));
        assert_eq!(cmp(Value::Int(0), Value::Float(-0.0)), Some(Ordering::Equal));
        assert_eq!(cmp(Value::Int(1), Value::Float(f64::INFINITY)), Some(Ordering::Less));
        assert_eq!(cmp(Value::Int(1), Value::Float(f64::NEG_INFINITY)), Some(Ordering::Greater));
        assert_eq!(cmp(Value::Int(1), Value::Float(f64::NAN)), None);
        assert_eq!(cmp(Value::Float(f64::NAN), Value::Int(1)), None);
    }

    #[test]
    fn equals_is_exact_too() {
        assert!(Value::Int(1).equals(&Value::Float(1.0)));
        assert!(!Value::Int(TWO_53 + 1).equals(&Value::Float(TWO_53 as f64)));
        assert!(!Value::Float(f64::NAN).equals(&Value::Float(f64::NAN)));
    }

    #[test]
    fn values_that_are_not_alike_have_no_compare() {
        assert_eq!(s("1").compare(&Value::Int(1)), None);
        assert_eq!(Value::Null.compare(&Value::Null), None);
        assert_eq!(Value::Bool(true).compare(&Value::Bool(false)), None);
    }
}
