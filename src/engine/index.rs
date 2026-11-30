use std::borrow::Borrow;
use std::collections::{ BTreeMap, HashMap, HashSet };
use std::ops::Bound;

use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;

// Values that are equal get the same key, so Int(1) and Float(1.0) share one.
// Arrays and documents have no key and are never indexed.
#[derive(PartialEq, Eq, Hash)]
enum Key {
    Null,
    Bool(bool),
    Number(u64),
    String(String),
    ObjectId(ObjectId),
}

fn key(value: &Value) -> Option<Key> {
    match value {
        Value::Null => Some(Key::Null),
        Value::Bool(b) => Some(Key::Bool(*b)),
        Value::Int(n) => Some(number(*n as f64)),
        Value::Float(n) => Some(number(*n)),
        Value::String(s) => Some(Key::String(s.clone())),
        Value::ObjectId(id) => Some(Key::ObjectId(*id)),
        Value::Array(_) | Value::Document(_) => None,
    }
}

fn number(n: f64) -> Key {
    // -0.0 equals 0.0 but has different bits
    Key::Number(if n == 0.0 { 0 } else { n.to_bits() })
}

// Numbers sorted so that comparing the u64s compares the numbers
fn order(n: f64) -> u64 {
    let n = if n == 0.0 { 0.0 } else { n };
    let bits = n.to_bits();
    if (bits >> 63) == 1 {
        !bits
    } else {
        bits | (1 << 63)
    }
}

fn number_order(value: &Value) -> Option<u64> {
    match value {
        Value::Int(n) => Some(order(*n as f64)),
        Value::Float(n) if !n.is_nan() => Some(order(*n)),
        _ => None,
    }
}

pub struct Index {
    field: String,
    entries: HashMap<Key, HashSet<ObjectId>>,
    numbers: BTreeMap<u64, HashSet<ObjectId>>,
    strings: BTreeMap<String, HashSet<ObjectId>>,
}

impl Index {
    pub fn new(field: &str) -> Index {
        Index {
            field: field.to_string(),
            entries: HashMap::new(),
            numbers: BTreeMap::new(),
            strings: BTreeMap::new(),
        }
    }

    pub fn add(&mut self, id: ObjectId, doc: &Document) {
        let Some(value) = doc.get_path(&self.field) else {
            return;
        };

        if let Some(key) = key(value) {
            self.entries.entry(key).or_default().insert(id);
        }
        if let Some(n) = number_order(value) {
            self.numbers.entry(n).or_default().insert(id);
        } else if let Value::String(s) = value {
            self.strings.entry(s.clone()).or_default().insert(id);
        }
    }

    pub fn remove(&mut self, id: &ObjectId, doc: &Document) {
        let Some(value) = doc.get_path(&self.field) else {
            return;
        };

        if let Some(key) = key(value) {
            if let Some(ids) = self.entries.get_mut(&key) {
                ids.remove(id);
                if ids.is_empty() {
                    self.entries.remove(&key);
                }
            }
        }
        if let Some(n) = number_order(value) {
            forget(&mut self.numbers, &n, id);
        } else if let Value::String(s) = value {
            forget(&mut self.strings, s, id);
        }
    }

    // None if the value can't be looked up, then the caller has to scan.
    pub fn lookup(&self, value: &Value) -> Option<Vec<ObjectId>> {
        let key = key(value)?;
        Some(self.entries.get(&key).map_or_else(Vec::new, |ids| ids.iter().copied().collect()))
    }

    // Takes the operators of a filter like {"$gt": 5, "$lte": 10}. None if
    // there is no range operator in it.
    //
    // The bounds are inclusive even for $gt and $lt, which can return a few
    // too many ids but never too few: Int(2^53 + 1) and Int(2^53) are the same
    // f64, so they have the same key. The caller checks every document again.
    pub fn range(&self, ops: &Document) -> Option<Vec<ObjectId>> {
        let (mut lower, mut upper) = (None, None);
        for (op, arg) in &ops.fields {
            match op.as_str() {
                "$gt" | "$gte" => {
                    lower = lower.or(Some(arg));
                }
                "$lt" | "$lte" => {
                    upper = upper.or(Some(arg));
                }
                _ => {}
            }
        }

        // only the type of the first bound is used, a number can't be above a string
        match lower.or(upper)? {
            Value::Int(_) | Value::Float(_) => {
                // NaN is not above or below anything
                if lower.or(upper).and_then(number_order).is_none() {
                    return Some(Vec::new());
                }
                Some(
                    collect(
                        &self.numbers,
                        lower.and_then(number_order),
                        upper.and_then(number_order)
                    )
                )
            }
            Value::String(_) => {
                let (lo, hi) = (text(lower), text(upper));
                if lo.zip(hi).is_some_and(|(lo, hi)| lo > hi) {
                    return Some(Vec::new());
                }
                let from = lo.map_or(Bound::Unbounded, Bound::Included);
                let to = hi.map_or(Bound::Unbounded, Bound::Included);
                Some(ids_in(self.strings.range::<str, _>((from, to))))
            }
            // nothing is above or below these
            _ => Some(Vec::new()),
        }
    }
}

fn text(bound: Option<&Value>) -> Option<&str> {
    match bound {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn forget<K: Ord + Borrow<Q>, Q: Ord + ?Sized>(
    map: &mut BTreeMap<K, HashSet<ObjectId>>,
    key: &Q,
    id: &ObjectId
) {
    if let Some(ids) = map.get_mut(key) {
        ids.remove(id);
        if ids.is_empty() {
            map.remove(key);
        }
    }
}

fn collect(
    map: &BTreeMap<u64, HashSet<ObjectId>>,
    lo: Option<u64>,
    hi: Option<u64>
) -> Vec<ObjectId> {
    if lo.zip(hi).is_some_and(|(lo, hi)| lo > hi) {
        return Vec::new();
    }
    let from = lo.map_or(Bound::Unbounded, Bound::Included);
    let to = hi.map_or(Bound::Unbounded, Bound::Included);
    ids_in(map.range((from, to)))
}

fn ids_in<'a, K: 'a>(
    entries: impl Iterator<Item = (&'a K, &'a HashSet<ObjectId>)>
) -> Vec<ObjectId> {
    entries.flat_map(|(_, ids)| ids.iter().copied()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(value: Value) -> Document {
        Document::from_pairs(vec![("x", value)])
    }

    #[test]
    fn equal_numbers_share_a_key() {
        let mut index = Index::new("x");
        let id = ObjectId::new();
        index.add(id, &doc(Value::Int(1)));

        assert_eq!(index.lookup(&Value::Float(1.0)).unwrap().len(), 1);
        assert_eq!(index.lookup(&Value::Int(2)).unwrap().len(), 0);
    }

    #[test]
    fn zero_and_negative_zero_share_a_key() {
        let mut index = Index::new("x");
        index.add(ObjectId::new(), &doc(Value::Float(-0.0)));
        assert_eq!(index.lookup(&Value::Int(0)).unwrap().len(), 1);
    }

    #[test]
    fn different_types_do_not_collide() {
        let mut index = Index::new("x");
        index.add(ObjectId::new(), &doc(Value::String(String::from("1"))));
        index.add(ObjectId::new(), &doc(Value::Bool(true)));
        assert_eq!(index.lookup(&Value::Int(1)).unwrap().len(), 0);
        assert_eq!(index.lookup(&Value::Null).unwrap().len(), 0);
    }

    #[test]
    fn remove_forgets_the_document() {
        let mut index = Index::new("x");
        let (a, b) = (ObjectId::new(), ObjectId::new());
        let d = doc(Value::Int(1));
        index.add(a, &d);
        index.add(b, &d);

        index.remove(&a, &d);
        assert!(index.lookup(&Value::Int(1)).unwrap() == vec![b]);
        index.remove(&b, &d);
        assert!(index.lookup(&Value::Int(1)).unwrap().is_empty());
    }

    #[test]
    fn arrays_and_documents_are_not_indexed() {
        let mut index = Index::new("x");
        index.add(ObjectId::new(), &doc(Value::Array(vec![])));
        assert!(index.lookup(&Value::Array(vec![])).is_none());
        assert!(index.lookup(&Value::Document(Document::new())).is_none());
    }

    #[test]
    fn missing_field_is_not_indexed() {
        let mut index = Index::new("x");
        index.add(ObjectId::new(), &Document::new());
        assert!(index.lookup(&Value::Null).unwrap().is_empty());
    }

    fn range_of(index: &Index, ops: Vec<(&str, Value)>) -> usize {
        index.range(&Document::from_pairs(ops)).unwrap().len()
    }

    fn numbers_index() -> Index {
        let mut index = Index::new("x");
        for n in [1, 2, 3, 4, 5] {
            index.add(ObjectId::new(), &doc(Value::Int(n)));
        }
        index.add(ObjectId::new(), &doc(Value::Float(2.5)));
        index.add(ObjectId::new(), &doc(Value::String(String::from("2"))));
        index
    }

    #[test]
    fn number_ranges() {
        let index = numbers_index();
        assert_eq!(range_of(&index, vec![("$gte", Value::Int(3))]), 3);
        assert_eq!(range_of(&index, vec![("$lte", Value::Float(2.5))]), 3);
        assert_eq!(range_of(&index, vec![("$gte", Value::Int(2)), ("$lte", Value::Int(4))]), 4);
        assert_eq!(range_of(&index, vec![("$gt", Value::Int(100))]), 0);
        assert_eq!(range_of(&index, vec![("$lt", Value::Int(-100))]), 0);
        assert_eq!(range_of(&index, vec![("$lt", Value::Float(f64::INFINITY))]), 6);
    }

    #[test]
    fn string_ranges_leave_numbers_alone() {
        let index = numbers_index();
        assert_eq!(range_of(&index, vec![("$gte", Value::String(String::from("0")))]), 1);
        assert_eq!(range_of(&index, vec![("$lt", Value::String(String::from("1")))]), 0);
    }

    #[test]
    fn impossible_or_unorderable_ranges_are_empty() {
        let index = numbers_index();
        assert_eq!(range_of(&index, vec![("$gt", Value::Int(4)), ("$lt", Value::Int(2))]), 0);
        assert_eq!(range_of(&index, vec![("$gt", Value::Float(f64::NAN))]), 0);
        assert_eq!(range_of(&index, vec![("$gt", Value::Bool(false))]), 0);
        assert_eq!(range_of(&index, vec![("$gt", Value::Null)]), 0);

        let (a, b) = (Value::String(String::from("a")), Value::String(String::from("b")));
        assert_eq!(range_of(&index, vec![("$gt", b), ("$lt", a)]), 0);
    }

    #[test]
    fn no_range_operator_is_none() {
        let index = numbers_index();
        assert!(index.range(&Document::from_pairs(vec![("$ne", Value::Int(1))])).is_none());
        assert!(index.range(&Document::new()).is_none());
    }

    #[test]
    fn removed_documents_leave_the_ranges() {
        let mut index = Index::new("x");
        let id = ObjectId::new();
        let d = doc(Value::Int(5));
        index.add(id, &d);
        index.add(ObjectId::new(), &doc(Value::String(String::from("a"))));
        assert_eq!(range_of(&index, vec![("$gte", Value::Int(0))]), 1);

        index.remove(&id, &d);
        assert_eq!(range_of(&index, vec![("$gte", Value::Int(0))]), 0);
        assert_eq!(range_of(&index, vec![("$gte", Value::String(String::new()))]), 1);
    }

    #[test]
    fn negative_numbers_and_zero_sort_correctly() {
        let mut index = Index::new("x");
        for n in [-5.0, -0.5, -0.0, 0.0, 0.5, 5.0] {
            index.add(ObjectId::new(), &doc(Value::Float(n)));
        }
        assert_eq!(
            range_of(&index, vec![("$gte", Value::Float(-0.5)), ("$lte", Value::Int(0))]),
            3
        );
        assert_eq!(range_of(&index, vec![("$lt", Value::Float(-1.0))]), 1);
        assert_eq!(range_of(&index, vec![("$gt", Value::Float(1.0))]), 1);
    }
}
