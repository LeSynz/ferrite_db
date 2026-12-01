use std::cmp::Ordering;

use super::document::Document;
use super::object_id::ObjectId;

use crate::error::Error;

#[derive(Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    ObjectId(ObjectId),
    // milliseconds since 1970, in UTC
    Date(i64),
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
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::ObjectId(a), Value::ObjectId(b)) => Some(a.cmp(b)),
            (Value::Date(a), Value::Date(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }

    // see Document::check_names
    pub fn check_names(&self) -> Result<(), Error> {
        match self {
            Value::Document(doc) => doc.check_names(),
            Value::Array(items) => items.iter().try_for_each(|item| item.check_names()),
            _ => Ok(()),
        }
    }

    // Where a value goes when sorting. Unlike `compare` every pair has an answer:
    // null, numbers, strings, documents, arrays, ids, bools, dates, in that order, and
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
            (Value::Date(a), Value::Date(b)) => a.cmp(b),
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

    // What a sort on a field looks at, as MongoDB does it: an array stands for its smallest
    // element going up and its largest going down, and an empty one for nothing, which
    // comes before null. Anything else is itself. A nested array is an element like any other.
    pub fn sort_key(&self, descending: bool) -> Option<&Value> {
        let Value::Array(items) = self else {
            return Some(self);
        };
        if descending {
            items.iter().max_by(|a, b| a.sort_cmp(b))
        } else {
            items.iter().min_by(|a, b| a.sort_cmp(b))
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
            Value::Date(_) => 7,
        }
    }

    fn is_nan(&self) -> bool {
        matches!(self, Value::Float(n) if n.is_nan())
    }

    // unlike ==, Int(1) equals Float(1.0)
    // Goes into arrays and documents, so [1] equals [1.0] and {"a": 1} equals {"a": 1.0}.
    pub fn equals(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Array(a), Value::Array(b)) => {
                a.len() == b.len() &&
                    a
                        .iter()
                        .zip(b)
                        .all(|(x, y)| x.equals(y))
            }
            (Value::Document(a), Value::Document(b)) => {
                a.fields.len() == b.fields.len() &&
                    a.fields.iter().all(|(name, x)| b.fields.get(name).is_some_and(|y| x.equals(y)))
            }
            _ =>
                match self.compare(other) {
                    Some(order) => order == Ordering::Equal,
                    None => self == other,
                }
        }
    }

    // How many arrays and documents are inside each other here: 0 for a plain value,
    // 1 for an empty array, 2 for an array that has an array in it.
    pub fn depth(&self) -> usize {
        match self {
            Value::Array(items) => 1 + items.iter().map(Value::depth).max().unwrap_or(0),
            Value::Document(doc) => 1 + doc.fields.values().map(Value::depth).max().unwrap_or(0),
            _ => 0,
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
            Value::Date(i64::MIN),
            Value::Date(-1),
            Value::Date(0),
            Value::Date(1_700_000_000_000)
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

        assert_eq!(
            cmp(Value::Int(TWO_53 + 1), Value::Float(TWO_53 as f64)),
            Some(Ordering::Greater)
        );
        assert_eq!(cmp(Value::Float(TWO_53 as f64), Value::Int(TWO_53 + 1)), Some(Ordering::Less));
        assert_eq!(cmp(Value::Int(TWO_53), Value::Float(TWO_53 as f64)), Some(Ordering::Equal));
        assert_eq!(
            cmp(Value::Int(i64::MAX), Value::Float(9223372036854775808.0)),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp(Value::Int(i64::MIN), Value::Float(-9223372036854775808.0)),
            Some(Ordering::Equal)
        );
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
        assert_eq!(Value::Null.compare(&Value::Int(1)), None);
        assert_eq!(Value::Bool(true).compare(&Value::Int(1)), None);
        assert_eq!(Value::Array(vec![]).compare(&Value::Array(vec![])), None);
    }

    #[test]
    fn bools_and_ids_have_an_order_of_their_own() {
        assert_eq!(Value::Bool(true).compare(&Value::Bool(false)), Some(Ordering::Greater));
        assert_eq!(Value::Bool(false).compare(&Value::Bool(false)), Some(Ordering::Equal));
        let (a, b) = (ObjectId::new(), ObjectId::new());
        assert_eq!(Value::ObjectId(a).compare(&Value::ObjectId(b)), Some(Ordering::Less));
        assert_eq!(Value::ObjectId(b).compare(&Value::ObjectId(a)), Some(Ordering::Greater));
        assert!(Value::ObjectId(a).equals(&Value::ObjectId(a)));
    }

    #[test]
    fn equals_goes_into_arrays_and_documents() {
        let doc = |pairs: Vec<(&str, Value)>| Value::Document(Document::from_pairs(pairs));
        let list = |items: Vec<Value>| Value::Array(items);

        assert!(list(vec![Value::Int(1)]).equals(&list(vec![Value::Float(1.0)])));
        assert!(list(vec![Value::Int(1), s("a")]).equals(&list(vec![Value::Float(1.0), s("a")])));
        assert!(!list(vec![Value::Int(1)]).equals(&list(vec![Value::Float(1.5)])));
        assert!(!list(vec![Value::Int(1)]).equals(&list(vec![Value::Int(1), Value::Int(1)])));
        assert!(
            !list(vec![Value::Int(1), Value::Int(2)]).equals(
                &list(vec![Value::Int(2), Value::Int(1)])
            )
        );
        assert!(doc(vec![("a", Value::Int(1))]).equals(&doc(vec![("a", Value::Float(1.0))])));
        assert!(!doc(vec![("a", Value::Int(1))]).equals(&doc(vec![("b", Value::Int(1))])));
        assert!(
            !doc(vec![("a", Value::Int(1))]).equals(
                &doc(vec![("a", Value::Int(1)), ("b", Value::Null)])
            )
        );
        // as deep as it goes
        let deep = |n: Value| doc(vec![("x", list(vec![doc(vec![("y", n)])]))]);
        assert!(deep(Value::Int(2)).equals(&deep(Value::Float(2.0))));
        assert!(!deep(Value::Int(2)).equals(&deep(Value::Float(2.5))));
        // and the same two values are the same for sorting
        assert_eq!(deep(Value::Int(2)).sort_cmp(&deep(Value::Float(2.0))), Ordering::Equal);
        // not a number, so not equal to itself, as before
        assert!(!list(vec![Value::Float(f64::NAN)]).equals(&list(vec![Value::Float(f64::NAN)])));
    }

    fn has_nan(value: &Value) -> bool {
        match value {
            Value::Float(n) => n.is_nan(),
            Value::Array(items) => items.iter().any(has_nan),
            Value::Document(doc) => doc.fields.values().any(has_nan),
            _ => false,
        }
    }

    #[test]
    fn whatever_sorts_as_equal_is_equal() {
        let mut values = in_order();
        values.push(Value::Float(TWO_53 as f64));
        values.push(Value::Float(1.0));
        values.push(Value::Array(vec![Value::Float(1.0)]));
        values.push(Value::Array(vec![Value::Int(1)]));
        values.push(Value::Document(Document::from_pairs(vec![("a", Value::Float(1.0))])));
        values.push(Value::Document(Document::from_pairs(vec![("a", Value::Int(1))])));

        // NaN sorts as equal to NaN and is not equal to it, so those are left out
        let values: Vec<&Value> = values
            .iter()
            .filter(|v| !has_nan(v))
            .collect();
        for a in &values {
            for b in &values {
                if a.sort_cmp(b) == Ordering::Equal {
                    assert!(
                        a.equals(b),
                        "{} and {}",
                        crate::document::json::to_json(a),
                        crate::document::json::to_json(b)
                    );
                }
            }
        }
    }

    #[test]
    fn depth_counts_arrays_and_documents_inside_each_other() {
        let nest = |n: usize| (0..n).fold(Value::Int(1), |inner, _| Value::Array(vec![inner]));
        assert_eq!(Value::Int(1).depth(), 0);
        assert_eq!(s("a").depth(), 0);
        assert_eq!(Value::Array(vec![]).depth(), 1);
        assert_eq!(Value::Document(Document::new()).depth(), 1);
        assert_eq!(nest(1).depth(), 1);
        assert_eq!(nest(5).depth(), 5);
        let wide = Value::Array(vec![nest(3), nest(1), Value::Int(0)]);
        assert_eq!(wide.depth(), 4);
        let mixed = Value::Document(
            Document::from_pairs(vec![("a", Value::Array(vec![Value::Document(Document::new())]))])
        );
        assert_eq!(mixed.depth(), 3);
    }
}
