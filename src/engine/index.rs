use std::borrow::Borrow;
use std::collections::{ hash_set, BTreeMap, HashMap, HashSet };
use std::ops::Bound;

use crate::error::Error;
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
    Date(i64),
}

fn key(value: &Value) -> Option<Key> {
    match value {
        Value::Null => Some(Key::Null),
        Value::Bool(b) => Some(Key::Bool(*b)),
        Value::Int(n) => Some(number(*n as f64)),
        Value::Float(n) => Some(number(*n)),
        Value::String(s) => Some(Key::String(s.clone())),
        Value::ObjectId(id) => Some(Key::ObjectId(*id)),
        Value::Date(ms) => Some(Key::Date(*ms)),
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

// Past this a number can share its key with a different one, 2^53 + 1 and 2^53
const EXACT_ABOVE: f64 = 9007199254740992.0;

// the other way from `order`
fn unorder(key: u64) -> f64 {
    if (key >> 63) == 1 { f64::from_bits(key ^ (1 << 63)) } else { f64::from_bits(!key) }
}

fn number_order(value: &Value) -> Option<u64> {
    match value {
        Value::Int(n) => Some(order(*n as f64)),
        Value::Float(n) if !n.is_nan() => Some(order(*n)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Group {
    Null,
    Nan,
    Numbers,
    Strings,
    Documents,
    Arrays,
    ObjectIds,
    Bools,
    Dates,
}

// Equal values go by id, whichever way the sort runs.
fn by_id<'a>(ids: impl Iterator<Item = &'a ObjectId>) -> Vec<ObjectId> {
    let mut ids: Vec<ObjectId> = ids.copied().collect();
    ids.sort_unstable();
    ids
}

// false when `visit` has had enough
fn emit(
    ids: Vec<ObjectId>,
    visit: &mut dyn FnMut(&ObjectId) -> Result<bool, Error>
) -> Result<bool, Error> {
    for id in &ids {
        if !visit(id)? {
            return Ok(false);
        }
    }
    Ok(true)
}

// The ids that have one value. Most values belong to one document, and then there is
// no table at all, which is most of what an index of unique values costs.
enum Ids {
    One(ObjectId),
    Many(Box<HashSet<ObjectId>>),
}

impl Ids {
    fn insert(&mut self, id: ObjectId) {
        match self {
            Ids::One(first) if *first == id => {}
            Ids::One(first) => {
                let mut set = HashSet::new();
                set.insert(*first);
                set.insert(id);
                *self = Ids::Many(Box::new(set));
            }
            Ids::Many(set) => {
                set.insert(id);
            }
        }
    }

    // true when there are none left, and the value can be dropped
    fn remove(&mut self, id: &ObjectId) -> bool {
        match self {
            Ids::One(only) => only == id,
            Ids::Many(set) => {
                set.remove(id);
                if set.len() == 1 {
                    let only = set.iter().next().copied();
                    if let Some(only) = only {
                        *self = Ids::One(only);
                    }
                }
                false
            }
        }
    }

    fn iter(&self) -> IdsIter<'_> {
        match self {
            Ids::One(id) => IdsIter::One(Some(id)),
            Ids::Many(set) => IdsIter::Many(set.iter()),
        }
    }
}

enum IdsIter<'a> {
    One(Option<&'a ObjectId>),
    Many(hash_set::Iter<'a, ObjectId>),
}

impl<'a> Iterator for IdsIter<'a> {
    type Item = &'a ObjectId;

    fn next(&mut self) -> Option<&'a ObjectId> {
        match self {
            IdsIter::One(id) => id.take(),
            IdsIter::Many(ids) => ids.next(),
        }
    }
}

impl<'a> IntoIterator for &'a Ids {
    type Item = &'a ObjectId;
    type IntoIter = IdsIter<'a>;

    fn into_iter(self) -> IdsIter<'a> {
        self.iter()
    }
}

// Which ids have which value. Used twice by an index, once for the values
// themselves and once for the elements of arrays.
#[derive(Default)]
struct Postings {
    entries: HashMap<Key, Ids>,
    numbers: BTreeMap<u64, Ids>,
    strings: BTreeMap<String, Ids>,
}

impl Postings {
    fn add(&mut self, id: ObjectId, value: &Value) {
        if let Some(key) = key(value) {
            self.entries
                .entry(key)
                .and_modify(|ids| ids.insert(id))
                .or_insert(Ids::One(id));
        }
        if let Some(n) = number_order(value) {
            self.numbers
                .entry(n)
                .and_modify(|ids| ids.insert(id))
                .or_insert(Ids::One(id));
        } else if let Value::String(s) = value {
            self.strings
                .entry(s.clone())
                .and_modify(|ids| ids.insert(id))
                .or_insert(Ids::One(id));
        }
    }

    fn remove(&mut self, id: &ObjectId, value: &Value) {
        if let Some(key) = key(value) {
            if let Some(ids) = self.entries.get_mut(&key) {
                if ids.remove(id) {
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

    fn lookup(&self, value: &Value) -> Option<Vec<ObjectId>> {
        let key = key(value)?;
        Some(self.entries.get(&key).map_or_else(Vec::new, |ids| ids.iter().copied().collect()))
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.numbers.is_empty() && self.strings.is_empty()
    }
}

// Every document is in the index exactly once under `whole`, under the part of the
// sort order its value belongs to, so the index can hand out all of them in order.
// A document whose value is an array is also under `elements` once per element,
// and so is one that has the field inside the documents of an array, so that a
// lookup for 3 finds [1, 2, 3].
pub struct Index {
    field: String,
    whole: Postings,
    elements: Postings,
    // these sort as null
    missing: HashSet<ObjectId>,
    nans: HashSet<ObjectId>,
    // values that are not in the lookup maps, or are but are not all equal
    documents: HashSet<ObjectId>,
    arrays: HashSet<ObjectId>,
    object_ids: HashSet<ObjectId>,
    // sorted by looking at the documents, like ids
    dates: HashSet<ObjectId>,
}

impl Index {
    pub fn new(field: &str) -> Index {
        Index {
            field: field.to_string(),
            whole: Postings::default(),
            elements: Postings::default(),
            missing: HashSet::new(),
            nans: HashSet::new(),
            documents: HashSet::new(),
            arrays: HashSet::new(),
            object_ids: HashSet::new(),
            dates: HashSet::new(),
        }
    }

    pub fn add(&mut self, id: ObjectId, doc: &Document) {
        match doc.get_path(&self.field) {
            None => {
                self.missing.insert(id);
            }
            Some(value) => {
                self.whole.add(id, value);
                match value {
                    Value::Int(_) | Value::Float(_) if number_order(value).is_none() => {
                        self.nans.insert(id);
                    }
                    Value::Document(_) => {
                        self.documents.insert(id);
                    }
                    Value::Array(_) => {
                        self.arrays.insert(id);
                    }
                    Value::ObjectId(_) => {
                        self.object_ids.insert(id);
                    }
                    Value::Date(_) => {
                        self.dates.insert(id);
                    }
                    _ => {}
                }
            }
        }

        for value in self.element_values(doc) {
            self.elements.add(id, value);
        }
    }

    pub fn remove(&mut self, id: &ObjectId, doc: &Document) {
        match doc.get_path(&self.field) {
            None => {
                self.missing.remove(id);
            }
            Some(value) => {
                self.whole.remove(id, value);
                match value {
                    Value::Int(_) | Value::Float(_) if number_order(value).is_none() => {
                        self.nans.remove(id);
                    }
                    Value::Document(_) => {
                        self.documents.remove(id);
                    }
                    Value::Array(_) => {
                        self.arrays.remove(id);
                    }
                    Value::ObjectId(_) => {
                        self.object_ids.remove(id);
                    }
                    Value::Date(_) => {
                        self.dates.remove(id);
                    }
                    _ => {}
                }
            }
        }

        for value in self.element_values(doc) {
            self.elements.remove(id, value);
        }
    }

    // The elements of arrays on the path, and the values reached by going through
    // an array. Not the value the path leads to directly, that is in `whole`.
    fn element_values<'a>(&self, doc: &'a Document) -> Vec<&'a Value> {
        let direct = doc.get_path(&self.field);
        let mut values = Vec::new();
        for value in doc.resolve(&self.field) {
            match value {
                Value::Array(items) => values.extend(items.iter()),
                _ if direct.is_some_and(|direct| std::ptr::eq(direct, value)) => {}
                _ => values.push(value),
            }
        }
        values
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.whole.is_empty() &&
            self.elements.is_empty() &&
            self.missing.is_empty() &&
            self.nans.is_empty() &&
            self.documents.is_empty() &&
            self.arrays.is_empty() &&
            self.object_ids.is_empty() &&
            self.dates.is_empty()
    }

    // A sort puts an array where its smallest or largest element goes, among the other
    // types, and the groups of `in_order` have each array in one place. So with an array in
    // the index the caller has to sort the documents itself.
    pub fn can_walk_in_order(&self) -> bool {
        self.arrays.is_empty()
    }

    // Hands the ids of every document to `visit` in the order a sort on this
    // field gives, the same as `arrange` does, and stops when it says false.
    // `docs` is only read for values that are not alike inside one slot.
    pub fn in_order(
        &self,
        docs: &HashMap<ObjectId, Document>,
        descending: bool,
        visit: &mut dyn FnMut(&ObjectId) -> Result<bool, Error>
    ) -> Result<(), Error> {
        const GROUPS: [Group; 9] = [
            Group::Null,
            Group::Nan,
            Group::Numbers,
            Group::Strings,
            Group::Documents,
            Group::Arrays,
            Group::ObjectIds,
            Group::Bools,
            Group::Dates,
        ];
        let mut groups = GROUPS.to_vec();
        if descending {
            groups.reverse();
        }

        let whole = &self.whole;
        for group in groups {
            let go_on = match group {
                Group::Null => {
                    let nulls = whole.entries.get(&Key::Null).into_iter().flatten();
                    emit(by_id(self.missing.iter().chain(nulls)), visit)?
                }
                Group::Nan => emit(by_id(self.nans.iter()), visit)?,
                Group::Numbers => {
                    let slots: Box<dyn Iterator<Item = _>> = if descending {
                        Box::new(whole.numbers.iter().rev())
                    } else {
                        Box::new(whole.numbers.iter())
                    };
                    let mut go_on = true;
                    for (key, ids) in slots {
                        // above 2^53 one key can hold numbers that are not equal
                        let ids = if unorder(*key).abs() >= EXACT_ABOVE {
                            self.by_value(ids.iter(), docs, descending)
                        } else {
                            by_id(ids.iter())
                        };
                        if !emit(ids, visit)? {
                            go_on = false;
                            break;
                        }
                    }
                    go_on
                }
                Group::Strings => {
                    let slots: Box<dyn Iterator<Item = _>> = if descending {
                        Box::new(whole.strings.values().rev())
                    } else {
                        Box::new(whole.strings.values())
                    };
                    let mut go_on = true;
                    for ids in slots {
                        if !emit(by_id(ids.iter()), visit)? {
                            go_on = false;
                            break;
                        }
                    }
                    go_on
                }
                Group::Documents =>
                    emit(self.by_value(self.documents.iter(), docs, descending), visit)?,
                Group::Arrays => emit(self.by_value(self.arrays.iter(), docs, descending), visit)?,
                Group::ObjectIds =>
                    emit(self.by_value(self.object_ids.iter(), docs, descending), visit)?,
                Group::Dates => emit(self.by_value(self.dates.iter(), docs, descending), visit)?,
                Group::Bools => {
                    let (no, yes) = (Key::Bool(false), Key::Bool(true));
                    let order = if descending { [&yes, &no] } else { [&no, &yes] };
                    let mut go_on = true;
                    for key in order {
                        if !emit(by_id(whole.entries.get(key).into_iter().flatten()), visit)? {
                            go_on = false;
                            break;
                        }
                    }
                    go_on
                }
            };
            if !go_on {
                break;
            }
        }
        Ok(())
    }

    // for a slot whose values are not all equal: by value, then by id
    fn by_value<'a>(
        &self,
        ids: impl Iterator<Item = &'a ObjectId>,
        docs: &HashMap<ObjectId, Document>,
        descending: bool
    ) -> Vec<ObjectId> {
        let value = |id: &ObjectId| {
            docs.get(id)
                .and_then(|doc| doc.get_path(&self.field))
                .unwrap_or(&Value::Null)
        };
        let mut ids: Vec<ObjectId> = ids.copied().collect();
        ids.sort_by(|a, b| {
            let order = if descending {
                value(b).sort_cmp(value(a))
            } else {
                value(a).sort_cmp(value(b))
            };
            order.then_with(|| a.cmp(b))
        });
        ids
    }

    // None if the value can't be looked up, then the caller has to scan.
    pub fn lookup(&self, value: &Value) -> Option<Vec<ObjectId>> {
        let ids = self.whole.lookup(value)?;
        let in_arrays = self.elements.lookup(value)?;
        Some(merge(ids, in_arrays))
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

        // only the type of the first bound is used, a number can't be above a string
        match lower.or(upper)? {
            Value::Int(_) | Value::Float(_) => {
                // NaN is not above or below anything
                if lower.or(upper).and_then(number_order).is_none() {
                    return Some(Vec::new());
                }
                let (lo, hi) = (lower.and_then(number_order), upper.and_then(number_order));
                let (one_lo, one_hi) = one_bound(lower.is_some(), lo, hi);
                // With no array anywhere on the path a document has one value, and it has to
                // meet both bounds. Otherwise one document can have two (a number at a
                // position, and the ones reached through the array), one for each bound.
                let (whole_lo, whole_hi) = if self.elements.is_empty() {
                    (lo, hi)
                } else {
                    (one_lo, one_hi)
                };
                Some(
                    merge(
                        collect(&self.whole.numbers, whole_lo, whole_hi),
                        collect(&self.elements.numbers, one_lo, one_hi)
                    )
                )
            }
            Value::String(_) => {
                let (lo, hi) = (text(lower), text(upper));
                let (one_lo, one_hi) = one_bound(lower.is_some(), lo, hi);
                let (whole_lo, whole_hi) = if self.elements.is_empty() {
                    (lo, hi)
                } else {
                    (one_lo, one_hi)
                };
                Some(
                    merge(
                        strings_in(&self.whole.strings, whole_lo, whole_hi),
                        strings_in(&self.elements.strings, one_lo, one_hi)
                    )
                )
            }
            // booleans, ids, null, documents and arrays have no sorted map here, so a
            // range over them can't be answered, and "nothing" would be wrong: $gte
            // true finds true
            _ => None,
        }
    }
}

// One value has to meet both bounds, but the elements of an array can meet one
// each: [1, 9] is above 2 and below 5 though no element is between. So for
// elements any one bound is all that can be required.
fn one_bound<T>(has_lower: bool, lo: Option<T>, hi: Option<T>) -> (Option<T>, Option<T>) {
    if has_lower { (lo, None) } else { (None, hi) }
}

// A document can be in both, through two routes, and must not be found twice.
fn merge(mut ids: Vec<ObjectId>, more: Vec<ObjectId>) -> Vec<ObjectId> {
    if !more.is_empty() {
        ids.extend(more);
        ids.sort_unstable();
        ids.dedup();
    }
    ids
}

fn text(bound: Option<&Value>) -> Option<&str> {
    match bound {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn forget<K: Ord + Borrow<Q>, Q: Ord + ?Sized>(map: &mut BTreeMap<K, Ids>, key: &Q, id: &ObjectId) {
    if let Some(ids) = map.get_mut(key) {
        if ids.remove(id) {
            map.remove(key);
        }
    }
}

// empty when the bounds can't both be met, not a panic: BTreeMap::range refuses them
fn strings_in(map: &BTreeMap<String, Ids>, lo: Option<&str>, hi: Option<&str>) -> Vec<ObjectId> {
    if lo.zip(hi).is_some_and(|(lo, hi)| lo > hi) {
        return Vec::new();
    }
    let from = lo.map_or(Bound::Unbounded, Bound::Included);
    let to = hi.map_or(Bound::Unbounded, Bound::Included);
    ids_in(map.range::<str, _>((from, to)))
}

fn collect(map: &BTreeMap<u64, Ids>, lo: Option<u64>, hi: Option<u64>) -> Vec<ObjectId> {
    if lo.zip(hi).is_some_and(|(lo, hi)| lo > hi) {
        return Vec::new();
    }
    let from = lo.map_or(Bound::Unbounded, Bound::Included);
    let to = hi.map_or(Bound::Unbounded, Bound::Included);
    ids_in(map.range((from, to)))
}

fn ids_in<'a, K: 'a>(entries: impl Iterator<Item = (&'a K, &'a Ids)>) -> Vec<ObjectId> {
    entries.flat_map(|(_, ids)| ids.iter().copied()).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn ids_grow_to_a_table_and_shrink_back_to_one() {
        let (a, b, c) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        let mut ids = Ids::One(a);
        ids.insert(a);
        assert!(matches!(ids, Ids::One(_)));
        ids.insert(b);
        ids.insert(c);
        assert!(matches!(ids, Ids::Many(_)));
        assert_eq!(ids.iter().count(), 3);

        assert!(!ids.remove(&b));
        assert!(!ids.remove(&b));
        assert!(!ids.remove(&a));
        assert!(matches!(ids, Ids::One(only) if only == c));
        // an id that is not there leaves the last one alone
        assert!(!ids.remove(&a));
        assert_eq!(ids.iter().count(), 1);
        assert!(ids.remove(&c));
    }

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
        // no sorted map for these, so the index can't answer and the caller has to scan:
        // "nothing" would be wrong, since {"$gte": true} finds true
        for bound in [
            Value::Bool(false),
            Value::Null,
            Value::ObjectId(ObjectId::new()),
            Value::Array(vec![]),
            Value::Document(Document::new()),
        ] {
            assert!(index.range(&Document::from_pairs(vec![("$gt", bound.clone())])).is_none());
            assert!(index.range(&Document::from_pairs(vec![("$gte", bound)])).is_none());
        }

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

    fn every_kind() -> Vec<Option<Value>> {
        vec![
            None,
            Some(Value::Null),
            Some(Value::Int(1)),
            Some(Value::Float(1.0)),
            Some(Value::Float(f64::NAN)),
            Some(Value::Int(i64::MAX)),
            Some(Value::String(String::from("a"))),
            Some(Value::Bool(true)),
            Some(Value::Bool(false)),
            Some(Value::Array(vec![Value::Int(1)])),
            Some(Value::Document(Document::new())),
            Some(Value::ObjectId(ObjectId::new()))
        ]
    }

    fn doc_with(value: &Option<Value>) -> Document {
        match value {
            Some(value) => doc(value.clone()),
            None => Document::new(),
        }
    }

    #[test]
    fn every_document_is_in_the_order_exactly_once_and_leaves_cleanly() {
        let values = every_kind();
        let mut docs = HashMap::new();
        let mut index = Index::new("x");
        for value in &values {
            let (id, d) = (ObjectId::new(), doc_with(value));
            index.add(id, &d);
            docs.insert(id, d);
        }

        for descending in [false, true] {
            let mut seen = Vec::new();
            index
                .in_order(
                    &docs,
                    descending,
                    &mut (|id| {
                        seen.push(*id);
                        Ok(true)
                    })
                )
                .unwrap();

            let mut sorted = seen.clone();
            sorted.sort();
            sorted.dedup();
            assert_eq!(sorted.len(), values.len());
            assert_eq!(seen.len(), values.len());
        }

        for (id, d) in &docs {
            index.remove(id, d);
        }
        assert!(index.is_empty());
    }

    #[test]
    fn the_walk_stops_when_told_to_and_passes_errors_on() {
        let mut docs = HashMap::new();
        let mut index = Index::new("x");
        for n in 0..10 {
            let (id, d) = (ObjectId::new(), doc(Value::Int(n)));
            index.add(id, &d);
            docs.insert(id, d);
        }

        let mut count = 0;
        index
            .in_order(
                &docs,
                false,
                &mut (|_| {
                    count += 1;
                    Ok(count < 3)
                })
            )
            .unwrap();
        assert_eq!(count, 3);

        let result = index.in_order(&docs, false, &mut (|_| Err(Error::invalid("stop"))));
        assert_eq!(result, Err(Error::invalid("stop")));
    }

    #[test]
    fn unorder_undoes_order() {
        for n in [
            0.0,
            1.0,
            -1.0,
            1e300,
            -1e300,
            0.5,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MIN_POSITIVE,
        ] {
            assert_eq!(unorder(order(n)), n);
        }
    }

    #[test]
    fn elements_are_found_through_the_array_and_leave_with_the_document() {
        let item = |price: i64|
            Value::Document(Document::from_pairs(vec![("price", Value::Int(price))]));
        let a = Document::from_pairs(
            vec![("items", Value::Array(vec![item(5), item(7), item(5)]))]
        );
        let b = Document::from_pairs(vec![("items", Value::Array(vec![item(7)]))]);
        let (ida, idb) = (ObjectId::new(), ObjectId::new());

        let mut index = Index::new("items.price");
        index.add(ida, &a);
        index.add(idb, &b);
        assert_eq!(index.lookup(&Value::Int(5)).unwrap(), vec![ida]);
        assert_eq!(index.lookup(&Value::Int(7)).unwrap().len(), 2);
        assert_eq!(range_of(&index, vec![("$gt", Value::Int(6))]), 2);
        assert_eq!(range_of(&index, vec![("$lt", Value::Int(6))]), 1);

        index.remove(&ida, &a);
        assert!(index.lookup(&Value::Int(5)).unwrap().is_empty());
        assert_eq!(index.lookup(&Value::Int(7)).unwrap(), vec![idb]);
        index.remove(&idb, &b);
        assert!(index.is_empty());
    }

    #[test]
    fn the_elements_of_an_array_value_are_looked_up_and_the_array_sorts_as_one_value() {
        let list = |items: Vec<i64>| doc(Value::Array(items.into_iter().map(Value::Int).collect()));
        let mut index = Index::new("x");
        let (id, scalar) = (ObjectId::new(), ObjectId::new());
        index.add(id, &list(vec![1, 2, 3]));
        index.add(scalar, &doc(Value::Int(2)));

        let mut found = index.lookup(&Value::Int(2)).unwrap();
        found.sort();
        let mut both = vec![id, scalar];
        both.sort();
        assert_eq!(found, both);
        assert_eq!(index.lookup(&Value::Int(3)).unwrap(), vec![id]);
        assert_eq!(range_of(&index, vec![("$gte", Value::Int(2))]), 2);

        // in the order it is once, as an array
        let mut docs = HashMap::new();
        docs.insert(id, list(vec![1, 2, 3]));
        docs.insert(scalar, doc(Value::Int(2)));
        let mut seen = Vec::new();
        index
            .in_order(
                &docs,
                false,
                &mut (|i| {
                    seen.push(*i);
                    Ok(true)
                })
            )
            .unwrap();
        assert!(seen == vec![scalar, id]);
    }

    #[test]
    fn a_document_found_two_ways_is_found_once() {
        // a number at a position, also reached by the documents in the array
        let a = Document::from_pairs(
            vec![(
                "list",
                Value::Array(
                    vec![
                        Value::Document(Document::from_pairs(vec![("0", Value::Int(5))])),
                        Value::Int(5)
                    ]
                ),
            )]
        );
        let id = ObjectId::new();
        let mut index = Index::new("list.0");
        index.add(id, &a);
        assert_eq!(index.lookup(&Value::Int(5)).unwrap(), vec![id]);
        index.remove(&id, &a);
        assert!(index.is_empty());
    }
}
