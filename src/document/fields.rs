use std::collections::{ hash_map, HashMap, HashSet };
use std::ops::Index;
use std::sync::Arc;
use std::{ slice, vec };

use super::value::Value;

// shared between documents, since nearly all of them have the same few
pub type Name = Arc<str>;

// a plain list is quicker for small documents, a map after this many fields so big ones stay fast
pub const LIST_MAX: usize = 24;

pub fn name_order<'a>(list: &[(Name, Value)], order: &'a mut [u8; LIST_MAX]) -> &'a [u8] {
    for i in 0..list.len() {
        let mut at = i;
        while at > 0 && list[order[at - 1] as usize].0 > list[i].0 {
            order[at] = order[at - 1];
            at -= 1;
        }
        order[at] = i as u8;
    }
    &order[..list.len()]
}

#[derive(Clone)]
pub enum Fields {
    List(Vec<(Name, Value)>),
    Map(Box<HashMap<Name, Value>>),
}

impl Fields {
    pub fn new() -> Fields {
        Fields::List(Vec::new())
    }

    pub fn with_capacity(n: usize) -> Fields {
        if n > LIST_MAX {
            Fields::Map(Box::new(HashMap::with_capacity(n)))
        } else {
            Fields::List(Vec::with_capacity(n))
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Fields::List(list) => list.len(),
            Fields::Map(map) => map.len(),
        }
    }

    pub fn as_list(&self) -> Option<&[(Name, Value)]> {
        match self {
            Fields::List(list) => Some(list),
            Fields::Map(_) => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        match self {
            Fields::List(list) => {
                list.iter()
                    .find(|(field, _)| &**field == name)
                    .map(|(_, value)| value)
            }
            Fields::Map(map) => map.get(name),
        }
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut Value> {
        match self {
            Fields::List(list) => {
                list.iter_mut()
                    .find(|(field, _)| &**field == name)
                    .map(|(_, value)| value)
            }
            Fields::Map(map) => map.get_mut(name),
        }
    }

    pub fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn insert<N: AsRef<str> + Into<Name>>(&mut self, name: N, value: Value) -> Option<Value> {
        match self {
            Fields::List(list) => {
                let text = name.as_ref();
                if let Some(slot) = list.iter_mut().find(|(field, _)| &**field == text) {
                    return Some(std::mem::replace(&mut slot.1, value));
                }
                if list.len() < LIST_MAX {
                    list.push((name.into(), value));
                    return None;
                }
                let mut map: HashMap<Name, Value> = std::mem::take(list).into_iter().collect();
                map.insert(name.into(), value);
                *self = Fields::Map(Box::new(map));
                None
            }
            Fields::Map(map) => {
                if let Some(slot) = map.get_mut(name.as_ref()) {
                    return Some(std::mem::replace(slot, value));
                }
                map.insert(name.into(), value);
                None
            }
        }
    }

    pub fn remove(&mut self, name: &str) -> Option<Value> {
        match self {
            Fields::List(list) => {
                let at = list.iter().position(|(field, _)| &**field == name)?;
                Some(list.remove(at).1)
            }
            Fields::Map(map) => map.remove(name),
        }
    }

    pub fn get_or_insert_with(&mut self, name: &str, make: impl FnOnce() -> Value) -> &mut Value {
        if !self.contains_key(name) {
            self.insert(name, make());
        }
        self.get_mut(name).expect("the field was just added")
    }

    pub fn iter(&self) -> Iter<'_> {
        match self {
            Fields::List(list) => Iter::List(list.iter()),
            Fields::Map(map) => Iter::Map(map.iter()),
        }
    }

    // by name, the order JSON and the binary wire both write a document in
    pub fn for_each_by_name<'a>(&'a self, mut each: impl FnMut(&'a str, &'a Value)) {
        match self.as_list() {
            Some(list) if list.len() <= LIST_MAX => {
                let mut order = [0; LIST_MAX];
                for &i in name_order(list, &mut order) {
                    each(&list[i as usize].0, &list[i as usize].1);
                }
            }
            _ => {
                let mut fields: Vec<(&str, &Value)> = self.iter().collect();
                fields.sort_unstable_by(|a, b| a.0.cmp(b.0));
                for (name, value) in fields {
                    each(name, value);
                }
            }
        }
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.iter().map(|(name, _)| name)
    }

    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.iter().map(|(_, value)| value)
    }

    pub fn extend(&mut self, other: Fields) {
        for (name, value) in other {
            self.insert(name, value);
        }
    }

    // equal names share one allocation, and `known` stops growing at `limit` so endless names can't grow it for good
    pub fn share_names(&mut self, known: &mut HashSet<Name>, limit: usize) {
        match self {
            Fields::List(list) => {
                for (name, value) in list.iter_mut() {
                    match known.get(&**name) {
                        Some(same) => {
                            *name = Arc::clone(same);
                        }
                        None if known.len() < limit => {
                            known.insert(Arc::clone(name));
                        }
                        None => {}
                    }
                    share_in_value(value, known, limit);
                }
            }
            Fields::Map(map) => {
                for value in map.values_mut() {
                    share_in_value(value, known, limit);
                }
            }
        }
    }

    pub fn shrink_to_fit(&mut self) {
        if let Fields::List(list) = self {
            list.shrink_to_fit();
        }
    }
}

fn share_in_value(value: &mut Value, known: &mut HashSet<Name>, limit: usize) {
    match value {
        Value::Document(doc) => doc.fields.share_names(known, limit),
        Value::Array(items) => {
            for item in items {
                share_in_value(item, known, limit);
            }
        }
        _ => {}
    }
}

impl Default for Fields {
    fn default() -> Fields {
        Fields::new()
    }
}

impl PartialEq for Fields {
    fn eq(&self, other: &Fields) -> bool {
        self.len() == other.len() && self.iter().all(|(name, value)| other.get(name) == Some(value))
    }
}

impl Index<&str> for Fields {
    type Output = Value;

    fn index(&self, name: &str) -> &Value {
        self.get(name).expect("no such field")
    }
}

impl<N: AsRef<str> + Into<Name>> FromIterator<(N, Value)> for Fields {
    fn from_iter<I: IntoIterator<Item = (N, Value)>>(pairs: I) -> Fields {
        let mut fields = Fields::new();
        for (name, value) in pairs {
            fields.insert(name, value);
        }
        fields
    }
}

// names come out as plain text, so readers don't need to know they are shared
pub enum Iter<'a> {
    List(slice::Iter<'a, (Name, Value)>),
    Map(hash_map::Iter<'a, Name, Value>),
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a str, &'a Value);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Iter::List(list) => list.next().map(|(name, value)| (&**name, value)),
            Iter::Map(map) => map.next().map(|(name, value)| (&**name, value)),
        }
    }
}

impl<'a> IntoIterator for &'a Fields {
    type Item = (&'a str, &'a Value);
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

pub enum IntoIter {
    List(vec::IntoIter<(Name, Value)>),
    Map(hash_map::IntoIter<Name, Value>),
}

impl Iterator for IntoIter {
    type Item = (Name, Value);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            IntoIter::List(list) => list.next(),
            IntoIter::Map(map) => map.next(),
        }
    }
}

impl IntoIterator for Fields {
    type Item = (Name, Value);
    type IntoIter = IntoIter;

    fn into_iter(self) -> IntoIter {
        match self {
            Fields::List(list) => IntoIter::List(list.into_iter()),
            Fields::Map(map) => IntoIter::Map(map.into_iter()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn n(i: i64) -> Value {
        Value::Int(i)
    }

    fn is_map(fields: &Fields) -> bool {
        matches!(fields, Fields::Map(_))
    }

    #[test]
    fn insert_get_replace_and_remove() {
        let mut f = Fields::new();
        assert!(f.is_empty());
        assert!(f.insert("a", n(1)).is_none());
        assert!(f.insert("b", n(2)).is_none());
        assert!(f.insert(String::from("a"), n(3)) == Some(n(1)));
        assert_eq!(f.len(), 2);
        assert!(f.get("a") == Some(&n(3)));
        assert!(f.contains_key("b") && !f.contains_key("c"));
        assert!(f["b"] == n(2));
        *f.get_mut("b").unwrap() = n(9);
        assert!(f.remove("b") == Some(n(9)));
        assert!(f.remove("b").is_none());
        assert_eq!(f.len(), 1);
    }

    #[test]
    fn a_document_with_many_fields_moves_to_a_map_and_behaves_the_same() {
        let mut f = Fields::new();
        for i in 0..LIST_MAX {
            f.insert(format!("f{}", i), n(i as i64));
        }
        assert!(!is_map(&f));
        f.insert("f0", n(100));
        assert!(!is_map(&f));

        f.insert("one more", n(-1));
        assert!(is_map(&f));
        assert_eq!(f.len(), LIST_MAX + 1);
        assert!(f.get("f0") == Some(&n(100)));
        assert!(f.get("f7") == Some(&n(7)));
        assert!(f.get("one more") == Some(&n(-1)));
        assert!(f.remove("f7") == Some(n(7)));
        assert_eq!(f.iter().count(), LIST_MAX);
        assert_eq!(f.keys().count(), LIST_MAX);
        assert_eq!(f.values().count(), LIST_MAX);
    }

    #[test]
    fn equal_fields_are_equal_in_any_order_and_in_either_form() {
        let a: Fields = vec![("x", n(1)), ("y", n(2))]
            .into_iter()
            .collect();
        let b: Fields = vec![("y", n(2)), ("x", n(1))]
            .into_iter()
            .collect();
        let c: Fields = vec![("y", n(2)), ("x", n(5))]
            .into_iter()
            .collect();
        assert!(a == b);
        assert!(a != c);
        assert!(a != Fields::new());

        let names: Vec<String> = (0..50).map(|i| format!("f{}", i)).collect();
        let big: Fields = names
            .iter()
            .map(|name| (name.as_str(), n(1)))
            .collect();
        let reversed: Fields = names
            .iter()
            .rev()
            .map(|name| (name.as_str(), n(1)))
            .collect();
        assert!(is_map(&big) && big == reversed);
        assert!(big != a);
    }

    #[test]
    fn collecting_pairs_with_the_same_name_keeps_the_last() {
        let f: Fields = vec![("a", n(1)), ("b", n(2)), ("a", n(3))]
            .into_iter()
            .collect();
        assert_eq!(f.len(), 2);
        assert!(f["a"] == n(3));
    }

    #[test]
    fn get_or_insert_with_only_makes_a_value_when_it_has_to() {
        let mut f = Fields::new();
        f.insert("a", n(1));
        assert!(*f.get_or_insert_with("a", || panic!("made one")) == n(1));
        *f.get_or_insert_with("b", || n(2)) = n(7);
        assert!(f["b"] == n(7));
    }

    #[test]
    fn extend_and_into_iter_work_for_both_forms() {
        let mut a: Fields = vec![("x", n(1))]
            .into_iter()
            .collect();
        let names: Vec<String> = (0..40).map(|i| format!("f{}", i)).collect();
        let big: Fields = names
            .iter()
            .map(|name| (name.as_str(), n(2)))
            .collect();
        a.extend(big);
        assert_eq!(a.len(), 41);
        assert_eq!(a.into_iter().count(), 41);
    }

    #[test]
    fn a_hundred_thousand_fields_are_not_a_slow_walk() {
        let start = Instant::now();
        let mut f = Fields::new();
        for i in 0..100_000 {
            f.insert(format!("f{}", i), n(i));
        }
        for i in 0..100_000 {
            assert!(f.get(&format!("f{}", i)).is_some());
        }
        assert!(start.elapsed().as_secs() < 2, "{:?}", start.elapsed());
    }

    #[test]
    fn shared_names_are_one_allocation_and_the_table_has_a_limit() {
        let make = |k: &str| {
            let inner: Fields = vec![(k, n(1))]
                .into_iter()
                .collect();
            let mut f: Fields = vec![("a", n(1)), ("b", Value::Array(vec![]))]
                .into_iter()
                .collect();
            f.insert(
                "c",
                Value::Array(
                    vec![Value::Document(crate::document::document::Document { fields: inner })]
                )
            );
            f
        };
        let mut known = HashSet::new();
        let (mut one, mut two) = (make("k"), make("k"));
        one.share_names(&mut known, 100);
        two.share_names(&mut known, 100);
        assert_eq!(known.len(), 4);
        let (Fields::List(a), Fields::List(b)) = (&one, &two) else { panic!("not lists") };
        for (x, y) in a.iter().zip(b) {
            assert!(Arc::ptr_eq(&x.0, &y.0), "{}", x.0);
        }
        assert!(one == two);

        let mut small = HashSet::new();
        for i in 0..10 {
            let mut f = make(&format!("k{}", i));
            f.share_names(&mut small, 5);
        }
        assert_eq!(small.len(), 5);
    }

    #[test]
    fn replacing_a_field_keeps_its_name_and_place() {
        for size in [3, LIST_MAX + 5] {
            let mut f = Fields::new();
            for i in 0..size {
                f.insert(format!("f{}", i), n(i as i64));
            }
            let name: Name = Arc::from("f1");
            let before: Vec<String> = f.keys().map(String::from).collect();
            assert!(f.insert(Arc::clone(&name), n(100)) == Some(n(1)));
            assert!(f.insert("f1", n(101)) == Some(n(100)));
            assert_eq!(f.len(), size);
            assert!(f.get("f1") == Some(&n(101)));
            assert_eq!(f.keys().map(String::from).collect::<Vec<_>>(), before);
            assert_eq!(Arc::strong_count(&name), 1);
        }
    }

    #[test]
    fn a_value_is_no_bigger_than_a_string_and_a_tag() {
        assert!(std::mem::size_of::<Value>() <= 32, "{}", std::mem::size_of::<Value>());
    }
}
