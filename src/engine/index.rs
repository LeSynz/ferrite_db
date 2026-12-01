use std::borrow::Borrow;
use std::collections::{ hash_set, BTreeMap, BTreeSet, HashMap, HashSet };
use std::iter;
use std::ops::Bound;

use crate::error::Error;
use crate::document::document::{ Document, array_index };
use crate::document::object_id::ObjectId;
use crate::document::value::Value;

// equal values share a key, Int(1) and Float(1.0) too. Arrays and documents have none and are never indexed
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

pub(super) fn order(n: f64) -> u64 {
    let n = if n == 0.0 { 0.0 } else { n };
    let bits = n.to_bits();
    if (bits >> 63) == 1 {
        !bits
    } else {
        bits | (1 << 63)
    }
}

// Past this a number can share its key with a different one, 2^53 + 1 and 2^53
pub(super) const EXACT_ABOVE: f64 = 9007199254740992.0;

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

fn emit_slot(
    ids: &Ids,
    visit: &mut dyn FnMut(&ObjectId) -> Result<bool, Error>
) -> Result<bool, Error> {
    match ids {
        Ids::One(id) => visit(id),
        Ids::Many(_) => emit(by_id(ids.iter()), visit),
    }
}

fn emit_slots<'a>(
    slots: impl Iterator<Item = &'a Ids>,
    visit: &mut dyn FnMut(&ObjectId) -> Result<bool, Error>
) -> Result<bool, Error> {
    for ids in slots {
        if !emit_slot(ids, visit)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn emit_merged(
    a: &BTreeSet<ObjectId>,
    b: &BTreeSet<ObjectId>,
    visit: &mut dyn FnMut(&ObjectId) -> Result<bool, Error>
) -> Result<bool, Error> {
    let (mut a, mut b) = (a.iter().peekable(), b.iter().peekable());
    loop {
        let next = match (a.peek(), b.peek()) {
            (None, None) => {
                return Ok(true);
            }
            (Some(_), None) => a.next(),
            (None, Some(_)) => b.next(),
            (Some(x), Some(y)) => {
                if x < y { a.next() } else { b.next() }
            }
        };
        if let Some(id) = next {
            if !visit(id)? {
                return Ok(false);
            }
        }
    }
}

pub type Found<'a> = Box<dyn Iterator<Item = ObjectId> + 'a>;

// the ids that have one value. Most values belong to one document, and then there is no table at all
pub(super) enum Ids {
    One(ObjectId),
    Many(Box<HashSet<ObjectId>>),
}

impl Ids {
    pub(super) fn insert(&mut self, id: ObjectId) {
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

    pub(super) fn remove(&mut self, id: &ObjectId) -> bool {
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

    pub(super) fn len(&self) -> usize {
        match self {
            Ids::One(_) => 1,
            Ids::Many(set) => set.len(),
        }
    }

    fn contains(&self, id: &ObjectId) -> bool {
        match self {
            Ids::One(only) => only == id,
            Ids::Many(set) => set.contains(id),
        }
    }

    pub(super) fn iter(&self) -> IdsIter<'_> {
        match self {
            Ids::One(id) => IdsIter::One(Some(id)),
            Ids::Many(set) => IdsIter::Many(set.iter()),
        }
    }
}

pub(super) enum IdsIter<'a> {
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

// which ids have which value, used for the values themselves and for the elements of arrays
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
            remember(&mut self.numbers, n, id);
        } else if let Value::String(s) = value {
            remember(&mut self.strings, s.clone(), id);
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

    fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.numbers.is_empty() && self.strings.is_empty()
    }
}

// every document is in the index once under `whole`, in the part of the sort order its value belongs to, so all of
// them can be handed out in order. A document with an array value is also under `elements` once per element, and so is one
// that has the field inside the documents of an array, so a lookup for 3 finds [1, 2, 3]
pub struct Index {
    field: String,
    pub unique: bool,
    whole: Postings,
    elements: Postings,
    // these two sort as null, in order of id so a sort can walk them without copying
    missing: BTreeSet<ObjectId>,
    nulls: BTreeSet<ObjectId>,
    nans: HashSet<ObjectId>,
    // values that are not in the lookup maps, or are but are not all equal
    documents: HashSet<ObjectId>,
    arrays: HashSet<ObjectId>,
    object_ids: BTreeMap<ObjectId, Ids>,
    dates: BTreeMap<i64, Ids>,
}

impl Index {
    pub fn new(field: &str) -> Index {
        Index {
            field: field.to_string(),
            unique: false,
            whole: Postings::default(),
            elements: Postings::default(),
            missing: BTreeSet::new(),
            nulls: BTreeSet::new(),
            nans: HashSet::new(),
            documents: HashSet::new(),
            arrays: HashSet::new(),
            object_ids: BTreeMap::new(),
            dates: BTreeMap::new(),
        }
    }

    pub fn field(&self) -> &str {
        &self.field
    }

    pub fn holders(&self, value: &Value) -> Option<Vec<ObjectId>> {
        let mut ids: Vec<ObjectId> = self.lookup(value)?.collect();
        if matches!(value, Value::Null) {
            ids.extend(self.missing.iter().copied());
        }
        Some(ids)
    }

    pub fn add(&mut self, id: ObjectId, doc: &Document) {
        let direct = doc.get_path(&self.field);
        self.add_whole(id, direct);

        let Index { field, elements, .. } = self;
        doc.with_values(field, |found| {
            for value in elements_of(found, direct) {
                elements.add(id, value);
            }
        });
    }

    pub fn remove(&mut self, id: &ObjectId, doc: &Document) {
        let direct = doc.get_path(&self.field);
        self.remove_whole(id, direct);

        let Index { field, elements, .. } = self;
        doc.with_values(field, |found| {
            for value in elements_of(found, direct) {
                elements.remove(id, value);
            }
        });
    }

    pub fn update(&mut self, id: &ObjectId, old: &Document, new: &Document) {
        let (before, after) = (old.get_path(&self.field), new.get_path(&self.field));
        if before != after {
            self.remove_whole(id, before);
            self.add_whole(*id, after);
        }

        let Index { field, elements, .. } = self;
        old.with_values(field, |was| {
            new.with_values(field, |now| {
                // a push leaves the old elements where they were and adds to the end
                let mut rest = elements_of(now, after);
                let kept = elements_of(was, before).all(|old| rest.next() == Some(old));
                if kept {
                    for value in rest {
                        elements.add(*id, value);
                    }
                    return;
                }
                for value in elements_of(was, before) {
                    elements.remove(id, value);
                }
                for value in elements_of(now, after) {
                    elements.add(*id, value);
                }
            })
        });
    }

    fn add_whole(&mut self, id: ObjectId, value: Option<&Value>) {
        let Some(value) = value else {
            self.missing.insert(id);
            return;
        };
        self.whole.add(id, value);
        match value {
            Value::Null => {
                self.nulls.insert(id);
            }
            Value::Int(_) | Value::Float(_) if number_order(value).is_none() => {
                self.nans.insert(id);
            }
            Value::Document(_) => {
                self.documents.insert(id);
            }
            Value::Array(_) => {
                self.arrays.insert(id);
            }
            Value::ObjectId(own) => remember(&mut self.object_ids, *own, id),
            Value::Date(ms) => remember(&mut self.dates, *ms, id),
            _ => {}
        }
    }

    fn remove_whole(&mut self, id: &ObjectId, value: Option<&Value>) {
        let Some(value) = value else {
            self.missing.remove(id);
            return;
        };
        self.whole.remove(id, value);
        match value {
            Value::Null => {
                self.nulls.remove(id);
            }
            Value::Int(_) | Value::Float(_) if number_order(value).is_none() => {
                self.nans.remove(id);
            }
            Value::Document(_) => {
                self.documents.remove(id);
            }
            Value::Array(_) => {
                self.arrays.remove(id);
            }
            Value::ObjectId(own) => forget(&mut self.object_ids, own, id),
            Value::Date(ms) => forget(&mut self.dates, ms, id),
            _ => {}
        }
    }

    pub fn shrink(&mut self) {
        self.whole.entries.shrink_to_fit();
        self.elements.entries.shrink_to_fit();
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.whole.is_empty() &&
            self.elements.is_empty() &&
            self.missing.is_empty() &&
            self.nulls.is_empty() &&
            self.nans.is_empty() &&
            self.documents.is_empty() &&
            self.arrays.is_empty() &&
            self.object_ids.is_empty() &&
            self.dates.is_empty()
    }

    // an array goes where its smallest or largest element goes, among the other types, which the groups of
    // `in_order` can't do, so with an array in the index the caller sorts the documents itself
    pub fn can_walk_in_order(&self) -> bool {
        self.arrays.is_empty()
    }

    // hands the ids of every document to `visit` in the order a sort on this field gives, until it says false.
    // `docs` is only read for values that are not alike inside one slot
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
        let mut groups = GROUPS;
        if descending {
            groups.reverse();
        }

        let whole = &self.whole;
        for group in groups {
            let go_on = match group {
                Group::Null => emit_merged(&self.missing, &self.nulls, visit)?,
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
                        let go = if unorder(*key).abs() >= EXACT_ABOVE {
                            emit(self.by_value(ids.iter(), docs, descending), visit)?
                        } else {
                            emit_slot(ids, visit)?
                        };
                        if !go {
                            go_on = false;
                            break;
                        }
                    }
                    go_on
                }
                Group::Strings => {
                    if descending {
                        emit_slots(whole.strings.values().rev(), visit)?
                    } else {
                        emit_slots(whole.strings.values(), visit)?
                    }
                }
                Group::Documents =>
                    emit(self.by_value(self.documents.iter(), docs, descending), visit)?,
                Group::Arrays => emit(self.by_value(self.arrays.iter(), docs, descending), visit)?,
                Group::ObjectIds => {
                    if descending {
                        emit_slots(self.object_ids.values().rev(), visit)?
                    } else {
                        emit_slots(self.object_ids.values(), visit)?
                    }
                }
                Group::Dates => {
                    if descending {
                        emit_slots(self.dates.values().rev(), visit)?
                    } else {
                        emit_slots(self.dates.values(), visit)?
                    }
                }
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
    pub fn lookup(&self, value: &Value) -> Option<Found<'_>> {
        let key = key(value)?;
        let whole = self.whole.entries.get(&key);
        let elements = self.elements.entries.get(&key);
        Some(match (whole, elements) {
            (None, None) => Box::new(iter::empty()),
            (Some(ids), None) | (None, Some(ids)) => Box::new(ids.iter().copied()),
            (Some(whole), Some(elements)) => {
                let more = elements
                    .iter()
                    .copied()
                    .filter(move |id| !whole.contains(id));
                Box::new(whole.iter().copied().chain(more))
            }
        })
    }

    pub fn count_of(&self, value: &Value) -> Option<usize> {
        let key = key(value)?;
        let whole = self.whole.entries.get(&key).map_or(0, Ids::len);
        Some(whole + self.elements.entries.get(&key).map_or(0, Ids::len))
    }

    // takes the operators of a filter like {"$gt": 5, "$lte": 10}, None if there is no range operator. The bounds are
    // inclusive even for $gt and $lt, which can return a few too many ids but never too few: Int(2^53 + 1) and Int(2^53)
    // have the same key. The caller checks every document again
    pub fn range(&self, ops: &Document) -> Option<Found<'_>> {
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

        match lower.or(upper)? {
            Value::Int(_) | Value::Float(_) => {
                if lower.or(upper).and_then(number_order).is_none() {
                    return Some(Box::new(iter::empty()));
                }
                let (lo, hi) = (lower.and_then(number_order), upper.and_then(number_order));
                let (one_lo, one_hi) = one_bound(lower.is_some(), lo, hi);
                // with no array on the path a document has one value and it has to meet both bounds, otherwise it can have two,
                // one for each bound
                if self.elements.is_empty() {
                    return Some(numbers_in(&self.whole.numbers, lo, hi));
                }
                Some(
                    merged(
                        numbers_in(&self.whole.numbers, one_lo, one_hi),
                        numbers_in(&self.elements.numbers, one_lo, one_hi)
                    )
                )
            }
            Value::String(_) => {
                let (lo, hi) = (text(lower), text(upper));
                let (one_lo, one_hi) = one_bound(lower.is_some(), lo, hi);
                if self.elements.is_empty() {
                    return Some(strings_in(&self.whole.strings, lo, hi));
                }
                Some(
                    merged(
                        strings_in(&self.whole.strings, one_lo, one_hi),
                        strings_in(&self.elements.strings, one_lo, one_hi)
                    )
                )
            }
            // no sorted map for these, so a range can't be answered, and "nothing" would be wrong: $gte true finds true
            _ => None,
        }
    }
}

pub(super) fn key_values<'a>(doc: &'a Document, field: &str) -> (Vec<&'a Value>, bool) {
    if let Some(value) = doc.get_path(field) {
        if
            !matches!(value, Value::Array(_)) &&
            !field.split('.').any(|part| array_index(part).is_some())
        {
            return (vec![value], false);
        }
    }
    let found = doc.resolve(field);
    let mut array = found.len() > 1 || (!found.is_empty() && doc.get_path(field).is_none());
    let mut keys = Vec::with_capacity(found.len());
    for value in found {
        match value {
            Value::Array(items) if !items.is_empty() => {
                keys.extend(items.iter());
                array = true;
            }
            Value::Array(_) => {
                keys.push(value);
                array = true;
            }
            _ => keys.push(value),
        }
    }
    if keys.is_empty() {
        keys.push(&Value::Null);
    }
    (keys, array)
}

// one value has to meet both bounds, but the elements of an array can meet one each: [1, 9] is above 2 and below
// 5 though no element is between
fn one_bound<T>(has_lower: bool, lo: Option<T>, hi: Option<T>) -> (Option<T>, Option<T>) {
    if has_lower { (lo, None) } else { (None, hi) }
}

// a document can be in both, through two routes, and must not be found twice
fn merged<'a>(
    ids: impl Iterator<Item = ObjectId>,
    more: impl Iterator<Item = ObjectId>
) -> Found<'a> {
    let mut ids: Vec<ObjectId> = ids.chain(more).collect();
    ids.sort_unstable();
    ids.dedup();
    Box::new(ids.into_iter())
}

fn text(bound: Option<&Value>) -> Option<&str> {
    match bound {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn remember<K: Ord>(map: &mut BTreeMap<K, Ids>, key: K, id: ObjectId) {
    map.entry(key)
        .and_modify(|ids| ids.insert(id))
        .or_insert(Ids::One(id));
}

fn forget<K: Ord + Borrow<Q>, Q: Ord + ?Sized>(map: &mut BTreeMap<K, Ids>, key: &Q, id: &ObjectId) {
    if let Some(ids) = map.get_mut(key) {
        if ids.remove(id) {
            map.remove(key);
        }
    }
}

fn elements_of<'a>(
    found: &'a [&'a Value],
    direct: Option<&'a Value>
) -> impl Iterator<Item = &'a Value> {
    found.iter().flat_map(move |&value| {
        match value {
            Value::Array(items) => items.iter(),
            _ if direct.is_some_and(|direct| std::ptr::eq(direct, value)) => [].iter(),
            _ => std::slice::from_ref(value).iter(),
        }
    })
}

// BTreeMap::range panics on bounds that can't both be met, so give none
fn strings_in<'a>(map: &'a BTreeMap<String, Ids>, lo: Option<&str>, hi: Option<&str>) -> Found<'a> {
    let from = lo.map_or(Bound::Unbounded, Bound::Included);
    let to = hi.map_or(Bound::Unbounded, Bound::Included);
    let ready = !lo.zip(hi).is_some_and(|(lo, hi)| lo > hi);
    let slots = ready.then(|| map.range::<str, _>((from, to)));
    Box::new(
        slots
            .into_iter()
            .flatten()
            .flat_map(|(_, ids)| ids.iter().copied())
    )
}

fn numbers_in(map: &BTreeMap<u64, Ids>, lo: Option<u64>, hi: Option<u64>) -> Found<'_> {
    let from = lo.map_or(Bound::Unbounded, Bound::Included);
    let to = hi.map_or(Bound::Unbounded, Bound::Included);
    let ready = !lo.zip(hi).is_some_and(|(lo, hi)| lo > hi);
    let slots = ready.then(|| map.range((from, to)));
    Box::new(
        slots
            .into_iter()
            .flatten()
            .flat_map(|(_, ids)| ids.iter().copied())
    )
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
        assert!(!ids.remove(&a));
        assert_eq!(ids.iter().count(), 1);
        assert!(ids.remove(&c));
    }

    use super::*;

    fn lookup(index: &Index, value: &Value) -> Option<Vec<ObjectId>> {
        index.lookup(value).map(|found| found.collect())
    }

    fn range(index: &Index, ops: &Document) -> Option<Vec<ObjectId>> {
        index.range(ops).map(|found| found.collect())
    }

    fn doc(value: Value) -> Document {
        Document::from_pairs(vec![("x", value)])
    }

    #[test]
    fn equal_numbers_share_a_key() {
        let mut index = Index::new("x");
        let id = ObjectId::new();
        index.add(id, &doc(Value::Int(1)));

        assert_eq!(lookup(&index, &Value::Float(1.0)).unwrap().len(), 1);
        assert_eq!(lookup(&index, &Value::Int(2)).unwrap().len(), 0);
    }

    #[test]
    fn zero_and_negative_zero_share_a_key() {
        let mut index = Index::new("x");
        index.add(ObjectId::new(), &doc(Value::Float(-0.0)));
        assert_eq!(lookup(&index, &Value::Int(0)).unwrap().len(), 1);
    }

    #[test]
    fn different_types_do_not_collide() {
        let mut index = Index::new("x");
        index.add(ObjectId::new(), &doc(Value::String(String::from("1"))));
        index.add(ObjectId::new(), &doc(Value::Bool(true)));
        assert_eq!(lookup(&index, &Value::Int(1)).unwrap().len(), 0);
        assert_eq!(lookup(&index, &Value::Null).unwrap().len(), 0);
    }

    #[test]
    fn remove_forgets_the_document() {
        let mut index = Index::new("x");
        let (a, b) = (ObjectId::new(), ObjectId::new());
        let d = doc(Value::Int(1));
        index.add(a, &d);
        index.add(b, &d);

        index.remove(&a, &d);
        assert!(lookup(&index, &Value::Int(1)).unwrap() == vec![b]);
        index.remove(&b, &d);
        assert!(lookup(&index, &Value::Int(1)).unwrap().is_empty());
    }

    #[test]
    fn arrays_and_documents_are_not_indexed() {
        let mut index = Index::new("x");
        index.add(ObjectId::new(), &doc(Value::Array(vec![])));
        assert!(lookup(&index, &Value::Array(vec![])).is_none());
        assert!(lookup(&index, &Value::Document(Document::new())).is_none());
    }

    #[test]
    fn missing_field_is_not_indexed() {
        let mut index = Index::new("x");
        index.add(ObjectId::new(), &Document::new());
        assert!(lookup(&index, &Value::Null).unwrap().is_empty());
    }

    fn range_of(index: &Index, ops: Vec<(&str, Value)>) -> usize {
        range(&index, &Document::from_pairs(ops)).unwrap().len()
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
        // "nothing" would be wrong, since {"$gte": true} finds true
        for bound in [
            Value::Bool(false),
            Value::Null,
            Value::ObjectId(ObjectId::new()),
            Value::Array(vec![]),
            Value::Document(Document::new()),
        ] {
            assert!(range(&index, &Document::from_pairs(vec![("$gt", bound.clone())])).is_none());
            assert!(range(&index, &Document::from_pairs(vec![("$gte", bound)])).is_none());
        }

        let (a, b) = (Value::String(String::from("a")), Value::String(String::from("b")));
        assert_eq!(range_of(&index, vec![("$gt", b), ("$lt", a)]), 0);
    }

    #[test]
    fn no_range_operator_is_none() {
        let index = numbers_index();
        assert!(range(&index, &Document::from_pairs(vec![("$ne", Value::Int(1))])).is_none());
        assert!(range(&index, &Document::new()).is_none());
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
        assert_eq!(lookup(&index, &Value::Int(5)).unwrap(), vec![ida]);
        assert_eq!(lookup(&index, &Value::Int(7)).unwrap().len(), 2);
        assert_eq!(range_of(&index, vec![("$gt", Value::Int(6))]), 2);
        assert_eq!(range_of(&index, vec![("$lt", Value::Int(6))]), 1);

        index.remove(&ida, &a);
        assert!(lookup(&index, &Value::Int(5)).unwrap().is_empty());
        assert_eq!(lookup(&index, &Value::Int(7)).unwrap(), vec![idb]);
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

        let mut found = lookup(&index, &Value::Int(2)).unwrap();
        found.sort();
        let mut both = vec![id, scalar];
        both.sort();
        assert_eq!(found, both);
        assert_eq!(lookup(&index, &Value::Int(3)).unwrap(), vec![id]);
        assert_eq!(range_of(&index, vec![("$gte", Value::Int(2))]), 2);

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
        assert_eq!(lookup(&index, &Value::Int(5)).unwrap(), vec![id]);
        index.remove(&id, &a);
        assert!(index.is_empty());
    }

    fn ints(values: &[i64]) -> Value {
        Value::Array(
            values
                .iter()
                .map(|n| Value::Int(*n))
                .collect()
        )
    }

    fn walk(index: &Index, docs: &HashMap<ObjectId, Document>, descending: bool) -> Vec<ObjectId> {
        let mut seen = Vec::new();
        index
            .in_order(
                docs,
                descending,
                &mut (|id| {
                    seen.push(*id);
                    Ok(true)
                })
            )
            .unwrap();
        seen
    }

    #[test]
    fn an_update_leaves_the_index_as_a_remove_and_an_add_would() {
        let items = |values: &[i64]| {
            let items = values
                .iter()
                .map(|n| Value::Document(Document::from_pairs(vec![("y", Value::Int(*n))])))
                .collect();
            Document::from_pairs(vec![("x", Value::Array(items))])
        };
        let docs = vec![
            Document::new(),
            doc(Value::Null),
            doc(Value::Int(1)),
            doc(Value::Float(f64::NAN)),
            doc(Value::String(String::from("s"))),
            doc(ints(&[])),
            doc(ints(&[1])),
            doc(ints(&[1, 1])),
            doc(ints(&[1, 2])),
            doc(ints(&[2, 1])),
            doc(ints(&[1, 2, 3])),
            doc(Value::Date(5)),
            items(&[]),
            items(&[1, 2]),
            items(&[1, 2, 3]),
            items(&[3])
        ];
        let probes = [Value::Int(1), Value::Int(2), Value::Int(3), Value::Null];

        for field in ["x", "x.y"] {
            for old in &docs {
                for new in &docs {
                    let id = ObjectId::new();
                    let (mut updated, mut fresh) = (Index::new(field), Index::new(field));
                    updated.add(id, old);
                    updated.update(&id, old, new);
                    fresh.add(id, new);
                    for probe in &probes {
                        assert_eq!(lookup(&updated, probe), lookup(&fresh, probe));
                    }
                    let both = HashMap::from([(id, new.clone())]);
                    assert_eq!(walk(&updated, &both, false), walk(&fresh, &both, false));
                    updated.remove(&id, new);
                    assert!(updated.is_empty());
                }
            }
        }
    }

    #[test]
    fn dates_and_ids_come_in_order_both_ways_with_equal_ones_by_id() {
        let mut index = Index::new("x");
        let mut docs = HashMap::new();
        let mut made = Vec::new();
        for (i, ms) in [30, 10, 20, 10, 30, -5].into_iter().enumerate() {
            let id = ObjectId::new();
            let value = if i % 2 == 0 { Value::Date(ms) } else { Value::ObjectId(ObjectId::new()) };
            let d = doc(value.clone());
            index.add(id, &d);
            docs.insert(id, d);
            made.push((id, value));
        }
        for descending in [false, true] {
            let mut expected: Vec<_> = made.iter().collect();
            expected.sort_by(|a, b| {
                let order = a.1.sort_cmp(&b.1).then_with(|| a.0.cmp(&b.0));
                if descending {
                    b.1.sort_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
                } else {
                    order
                }
            });
            let expected: Vec<ObjectId> = expected
                .iter()
                .map(|(id, _)| *id)
                .collect();
            assert!(walk(&index, &docs, descending) == expected);
        }
        for (id, value) in &made {
            index.remove(id, &doc(value.clone()));
        }
        assert!(index.is_empty());
    }

    #[test]
    fn missing_and_null_come_together_in_order_of_id() {
        let mut index = Index::new("x");
        let mut docs = HashMap::new();
        let mut nothing = Vec::new();
        for i in 0..8 {
            let id = ObjectId::new();
            let d = match i % 3 {
                0 => Document::new(),
                1 => doc(Value::Null),
                _ => doc(Value::Int(i)),
            };
            index.add(id, &d);
            if i % 3 != 2 {
                nothing.push(id);
            }
            docs.insert(id, d);
        }
        nothing.sort();
        let ascending = walk(&index, &docs, false);
        assert!(ascending[..nothing.len()] == nothing[..]);
        let descending = walk(&index, &docs, true);
        assert!(descending[descending.len() - nothing.len()..] == nothing[..]);
    }

    #[test]
    fn a_pushed_element_is_all_an_update_adds() {
        let mut index = Index::new("x");
        let id = ObjectId::new();
        let mut old = doc(ints(&[]));
        index.add(id, &old);
        for n in 1..=5 {
            let mut values: Vec<i64> = (1..=n).collect();
            values.push(n);
            let new = doc(ints(&values));
            index.update(&id, &old, &new);
            old = new;
        }
        assert_eq!(index.count_of(&Value::Int(5)), Some(1));
        assert_eq!(lookup(&index, &Value::Int(1)).unwrap(), vec![id]);
        index.remove(&id, &old);
        assert!(index.is_empty());
    }
}
