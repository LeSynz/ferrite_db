use std::collections::BTreeMap;
use std::collections::btree_map::Range;
use std::ops::Bound;

use super::index::{ EXACT_ABOVE, Found, Ids, key_values, order };
use crate::error::Error;
use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::query::filter::is_operator_doc;
use crate::query::find::Direction;

#[derive(Default, PartialEq)]
pub struct Keys {
    list: Vec<Box<[u8]>>,
    loose: bool,
}

// fields encoded one after another, so the key sorts the way the values do
#[derive(Clone)]
pub struct Compound {
    fields: Vec<String>,
    unique: bool,
    entries: BTreeMap<Box<[u8]>, Ids>,
    // documents with an array or a document under a field, whose keys don't sort as the values do
    loose: usize,
}

pub struct Probe {
    from: Vec<u8>,
    to: Option<Vec<u8>>,
    fixed: usize,
    ranged: bool,
}

impl Probe {
    pub fn is_useful(&self) -> bool {
        self.fixed > 0 || self.ranged
    }

    pub fn covers(&self) -> usize {
        self.fixed + (self.ranged as usize)
    }
}

impl Compound {
    pub fn new(fields: Vec<String>, unique: bool) -> Compound {
        Compound { fields, unique, entries: BTreeMap::new(), loose: 0 }
    }

    pub fn fields(&self) -> &[String] {
        &self.fields
    }

    pub fn unique(&self) -> bool {
        self.unique
    }

    pub fn keys(&self, doc: &Document) -> Result<Keys, Error> {
        let columns: Vec<_> = self.fields
            .iter()
            .map(|field| key_values(doc, field))
            .collect();
        let arrays: Vec<&str> = self.fields
            .iter()
            .zip(&columns)
            .filter(|(_, column)| column.1)
            .map(|(field, _)| field.as_str())
            .collect();
        if arrays.len() > 1 {
            return Err(
                Error::invalid(format!("cannot index parallel arrays [{}]", arrays.join(", ")))
            );
        }

        let rows = columns
            .iter()
            .map(|column| column.0.len())
            .max()
            .unwrap_or(1);
        let mut list = Vec::with_capacity(rows);
        for row in 0..rows {
            let mut key = Vec::new();
            for (values, _) in &columns {
                put(&mut key, values[row.min(values.len() - 1)], true);
            }
            list.push(key.into_boxed_slice());
        }
        let loose =
            !arrays.is_empty() ||
            columns
                .iter()
                .any(|(values, _)| {
                    values.iter().any(|value| matches!(value, Value::Document(_)))
                });
        Ok(Keys { list, loose })
    }

    pub fn clash(&self, id: &ObjectId, keys: &Keys) -> bool {
        keys.list
            .iter()
            .any(|key| {
                self.entries.get(&**key).is_some_and(|ids| ids.iter().any(|other| other != id))
            })
    }

    pub fn add(&mut self, id: ObjectId, keys: Keys) {
        self.loose += keys.loose as usize;
        for key in keys.list {
            self.entries
                .entry(key)
                .and_modify(|ids| ids.insert(id))
                .or_insert(Ids::One(id));
        }
    }

    pub fn remove(&mut self, id: &ObjectId, keys: &Keys) {
        self.loose -= keys.loose as usize;
        for key in &keys.list {
            if let Some(ids) = self.entries.get_mut(&**key) {
                if ids.remove(id) {
                    self.entries.remove(&**key);
                }
            }
        }
    }

    pub fn update(&mut self, id: &ObjectId, old: &Document, new: &Document) {
        let before = self.keys(old).unwrap_or_default();
        let after = self.keys(new).unwrap_or_default();
        if before == after {
            return;
        }
        self.remove(id, &before);
        self.add(*id, after);
    }

    pub fn probe(&self, filter: &Document) -> Probe {
        let mut prefix = Vec::new();
        let mut fixed = 0;
        for field in &self.fields {
            let Some(condition) = filter.fields.get(field) else {
                break;
            };
            match condition {
                Value::Document(ops) if is_operator_doc(ops) => {
                    return self.ranged(prefix, fixed, ops);
                }
                Value::Document(_) | Value::Array(_) | Value::Regex(_) => {
                    break;
                }
                value => {
                    put(&mut prefix, value, true);
                    fixed += 1;
                }
            }
        }
        plain(prefix, fixed)
    }

    fn ranged(&self, prefix: Vec<u8>, fixed: usize, ops: &Document) -> Probe {
        let (mut lower, mut upper) = (None, None);
        for (op, arg) in &ops.fields {
            match op {
                "$gt" | "$gte" => {
                    lower = lower.or(Some(arg));
                }
                "$lt" | "$lte" => {
                    upper = upper.or(Some(arg));
                }
                _ => {}
            }
        }
        lower = lower.filter(|bound| kind(bound).is_some());
        upper = upper.filter(|bound| kind(bound).is_some());
        // a document can meet each bound with a different element of an array
        (lower, upper) = match (lower, upper) {
            (Some(a), Some(b)) if kind(a) != kind(b) => (None, None),
            (Some(a), Some(_)) if self.loose > 0 => (Some(a), None),
            bounds => bounds,
        };
        let Some(kind) = lower.or(upper).and_then(kind) else {
            return plain(prefix, fixed);
        };

        let mut from = prefix.clone();
        match lower {
            Some(bound) => put(&mut from, bound, false),
            None => from.push(kind),
        }
        let mut end = prefix;
        match upper {
            Some(bound) => put(&mut end, bound, false),
            None => end.push(kind),
        }
        Probe { from, to: successor(end), fixed, ranged: true }
    }

    fn slots(&self, probe: &Probe) -> Option<Range<'_, Box<[u8]>, Ids>> {
        let to = match &probe.to {
            Some(to) => {
                if probe.from.as_slice() >= to.as_slice() {
                    return None;
                }
                Bound::Excluded(to.as_slice())
            }
            None => Bound::Unbounded,
        };
        Some(self.entries.range::<[u8], _>((Bound::Included(probe.from.as_slice()), to)))
    }

    pub fn ids(&self, probe: &Probe) -> Found<'_> {
        let ids = self
            .slots(probe)
            .into_iter()
            .flatten()
            .flat_map(|(_, ids)| ids.iter().copied());
        if self.loose == 0 {
            return Box::new(ids);
        }
        let mut all: Vec<ObjectId> = ids.collect();
        all.sort_unstable();
        all.dedup();
        Box::new(all.into_iter())
    }

    pub fn count(&self, probe: &Probe, cap: usize) -> usize {
        let mut count = 0;
        for (_, ids) in self.slots(probe).into_iter().flatten() {
            count += ids.len();
            if count >= cap {
                break;
            }
        }
        count
    }

    pub fn can_walk_in_order(&self) -> bool {
        self.loose == 0
    }

    pub fn sorts_as(&self, probe: &Probe, sort: &[(String, Direction)]) -> Option<bool> {
        let rest = &self.fields[probe.fixed..];
        let (_, first) = sort.first()?;
        let same =
            sort.len() == rest.len() &&
            sort
                .iter()
                .zip(rest)
                .all(|((name, way), field)| name == field && way == first);
        same.then_some(*first == Direction::Descending)
    }

    pub fn in_order(
        &self,
        probe: &Probe,
        descending: bool,
        visit: &mut dyn FnMut(&ObjectId) -> bool
    ) {
        let Some(slots) = self.slots(probe) else {
            return;
        };
        let mut each = |ids: &Ids| -> bool {
            match ids {
                Ids::One(id) => visit(id),
                Ids::Many(_) => {
                    let mut ids: Vec<ObjectId> = ids.iter().copied().collect();
                    ids.sort_unstable();
                    ids.iter().all(|id| visit(id))
                }
            }
        };
        if descending {
            for (_, ids) in slots.rev() {
                if !each(ids) {
                    return;
                }
            }
        } else {
            for (_, ids) in slots {
                if !each(ids) {
                    return;
                }
            }
        }
    }
}

fn plain(prefix: Vec<u8>, fixed: usize) -> Probe {
    Probe { to: successor(prefix.clone()), from: prefix, fixed, ranged: false }
}

fn successor(mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    while let Some(last) = bytes.last_mut() {
        if *last < 0xff {
            *last += 1;
            return Some(bytes);
        }
        bytes.pop();
    }
    None
}

fn kind(value: &Value) -> Option<u8> {
    match value {
        Value::Int(_) => Some(1),
        Value::Float(n) if !n.is_nan() => Some(1),
        Value::String(_) => Some(2),
        Value::ObjectId(_) => Some(5),
        Value::Bool(_) => Some(6),
        Value::Date(_) => Some(7),
        _ => None,
    }
}

// past 2^53 an exact integer follows its float, so they stay apart. A bound leaves it off
fn put(out: &mut Vec<u8>, value: &Value, exact: bool) {
    match value {
        Value::Null => out.push(0),
        Value::Int(n) => put_number(out, *n as f64, Some(*n), exact),
        Value::Float(n) => {
            let whole = (-9223372036854775808.0..9223372036854775808.0).contains(n);
            put_number(out, *n, whole.then_some(*n as i64), exact);
        }
        Value::String(text) => {
            out.push(2);
            put_text(out, text);
        }
        Value::Document(doc) => {
            out.push(3);
            let mut fields: Vec<_> = doc.fields.iter().collect();
            fields.sort_unstable_by(|a, b| a.0.cmp(b.0));
            for (name, value) in fields {
                out.push(1);
                put_text(out, name);
                put(out, value, true);
            }
            out.push(0);
        }
        Value::Array(items) => {
            out.push(4);
            for item in items {
                out.push(1);
                put(out, item, true);
            }
            out.push(0);
        }
        Value::ObjectId(id) => {
            out.push(5);
            out.extend_from_slice(id.as_bytes());
        }
        Value::Bool(b) => out.extend_from_slice(&[6, *b as u8]),
        Value::Date(ms) => {
            out.push(7);
            out.extend_from_slice(&((*ms as u64) ^ (1 << 63)).to_be_bytes());
        }
        Value::Regex(re) => {
            out.push(8);
            put_text(out, &re.pattern);
            put_text(out, &re.options);
        }
    }
}

fn put_number(out: &mut Vec<u8>, n: f64, whole: Option<i64>, exact: bool) {
    out.push(1);
    out.extend_from_slice(&(if n.is_nan() { 0 } else { order(n) }).to_be_bytes());
    if exact && n.abs() >= EXACT_ABOVE {
        match whole {
            Some(whole) => {
                out.push(0);
                out.extend_from_slice(&((whole as u64) ^ (1 << 63)).to_be_bytes());
            }
            None => out.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0]),
        }
    }
}

// a zero byte is 00 ff and the end is 00, so the order of the text is kept
fn put_text(out: &mut Vec<u8>, text: &str) {
    for byte in text.bytes() {
        out.push(byte);
        if byte == 0 {
            out.push(0xff);
        }
    }
    out.push(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(value: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        put(&mut out, value, true);
        out
    }

    fn text(value: &str) -> Value {
        Value::String(value.to_string())
    }

    #[test]
    fn bytes_sort_as_the_values_do() {
        let values = vec![
            Value::Null,
            Value::Int(-5),
            Value::Float(-0.5),
            Value::Float(-0.0),
            Value::Int(0),
            Value::Float(0.0),
            Value::Int(1),
            Value::Float(1.0),
            Value::Int(9007199254740992),
            Value::Float(9007199254740992.0),
            Value::Int(9007199254740993),
            Value::Float(9007199254740994.0),
            Value::Int(i64::MAX),
            Value::Int(i64::MIN),
            Value::Float(9223372036854775808.0),
            Value::Float(-9223372036854775808.0),
            Value::Float(f64::INFINITY),
            Value::Float(f64::NEG_INFINITY),
            Value::Float(f64::NAN),
            text(""),
            text("a"),
            text("a\0"),
            text("a\0b"),
            text("ab"),
            text("b"),
            Value::ObjectId(ObjectId::new()),
            Value::ObjectId(ObjectId::new()),
            Value::Bool(false),
            Value::Bool(true),
            Value::Date(-1),
            Value::Date(0),
            Value::Date(5)
        ];
        for a in &values {
            for b in &values {
                assert_eq!(bytes(a).cmp(&bytes(b)), a.sort_cmp(b));
            }
        }
    }

    #[test]
    fn equal_documents_and_arrays_have_equal_bytes() {
        let fields = |pairs: Vec<(&str, Value)>| Value::Document(Document::from_pairs(pairs));
        let one = fields(vec![("a", Value::Int(1)), ("b", Value::Array(vec![text("x")]))]);
        let same = fields(vec![("b", Value::Array(vec![text("x")])), ("a", Value::Float(1.0))]);
        assert_eq!(bytes(&one), bytes(&same));
        let other = [
            fields(vec![("a", Value::Int(1))]),
            fields(vec![("a", Value::Int(1)), ("b", Value::Array(vec![text("y")]))]),
            fields(vec![("a", Value::Int(1)), ("b", Value::Array(vec![text("x"), Value::Null]))]),
            fields(vec![("a", Value::Int(1)), ("c", Value::Array(vec![text("x")]))]),
            Value::Array(vec![]),
            Value::Array(vec![Value::Array(vec![])]),
        ];
        for value in &other {
            assert_ne!(bytes(&one), bytes(value));
        }
        let nested = Value::Array(vec![Value::Array(vec![Value::Int(1)]), Value::Int(2)]);
        let flat = Value::Array(vec![Value::Array(vec![Value::Int(1), Value::Int(2)])]);
        assert_ne!(bytes(&nested), bytes(&flat));
    }

    #[test]
    fn a_probe_fixes_the_leading_fields_and_ranges_the_next() {
        let compound = Compound::new(vec![String::from("a"), String::from("b")], false);
        let filter = |pairs: Vec<(&str, Value)>| Document::from_pairs(pairs);
        let above = |n: i64| Value::Document(filter(vec![("$gt", Value::Int(n))]));

        assert!(!compound.probe(&filter(vec![("b", Value::Int(1))])).is_useful());
        assert!(!compound.probe(&filter(vec![("a", Value::Array(vec![]))])).is_useful());
        assert!(!compound.probe(&filter(vec![("a", Value::Document(filter(vec![])))])).is_useful());
        assert!(compound.probe(&filter(vec![("a", Value::Null)])).is_useful());
        assert!(compound.probe(&filter(vec![("a", above(1))])).is_useful());
        let probe = compound.probe(&filter(vec![("a", Value::Int(1)), ("b", above(1))]));
        assert!(probe.is_useful());
        assert_eq!(probe.fixed, 1);
        assert!(probe.ranged);
        let probe = compound.probe(&filter(vec![("a", above(1)), ("b", Value::Int(1))]));
        assert_eq!(probe.fixed, 0);
        assert!(compound.probe(&Document::new()).from.is_empty());
    }

    #[test]
    fn two_arrays_are_refused_and_one_gives_a_key_for_each_element() {
        let compound = Compound::new(vec![String::from("a"), String::from("b")], false);
        let list = |items: Vec<i64>| Value::Array(items.into_iter().map(Value::Int).collect());
        let doc = |a: Value, b: Value| Document::from_pairs(vec![("a", a), ("b", b)]);

        let error = compound
            .keys(&doc(list(vec![1]), list(vec![2])))
            .err()
            .unwrap();
        assert_eq!(error.message(), "cannot index parallel arrays [a, b]");
        assert_eq!(
            compound
                .keys(&doc(Value::Int(1), list(vec![2, 3, 4])))
                .unwrap()
                .list.len(),
            3
        );
        assert_eq!(
            compound
                .keys(&doc(Value::Int(1), list(vec![])))
                .unwrap()
                .list.len(),
            1
        );
        let plain = compound.keys(&doc(Value::Int(1), Value::Int(2))).unwrap();
        assert_eq!(plain.list.len(), 1);
        assert!(!plain.loose);
    }
}
