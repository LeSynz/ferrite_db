use std::collections::{ HashMap, HashSet };

use super::index::Index;
use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::query::filter::{ is_operator_doc, matches, validate };
use crate::query::update::apply_update;

pub struct Collection {
    docs: HashMap<ObjectId, Document>,
    indexes: HashMap<String, Index>,
}

impl Collection {
    pub fn new() -> Self {
        Collection { docs: HashMap::new(), indexes: HashMap::new() }
    }

    pub fn insert(&mut self, mut doc: Document) -> Result<ObjectId, String> {
        doc.ensure_id();

        let id = match doc.fields.get("_id") {
            Some(Value::ObjectId(id)) => *id,
            _ => {
                return Err(String::from("_id must be an ObjectId"));
            }
        };

        if self.docs.contains_key(&id) {
            return Err(String::from("duplicate _id"));
        }

        for index in self.indexes.values_mut() {
            index.add(id, &doc);
        }
        self.docs.insert(id, doc);
        Ok(id)
    }

    pub fn get(&self, id: &ObjectId) -> Option<&Document> {
        self.docs.get(id)
    }

    pub fn delete(&mut self, id: &ObjectId) -> Option<Document> {
        let doc = self.docs.remove(id)?;
        for index in self.indexes.values_mut() {
            index.remove(id, &doc);
        }
        Some(doc)
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn docs(&self) -> impl Iterator<Item = &Document> {
        self.docs.values()
    }

    pub fn index_fields(&self) -> impl Iterator<Item = &str> {
        self.indexes.keys().map(|field| field.as_str())
    }

    // false if the field already had an index
    pub fn create_index(&mut self, field: &str) -> bool {
        if self.indexes.contains_key(field) {
            return false;
        }

        let mut index = Index::new(field);
        for (id, doc) in &self.docs {
            index.add(*id, doc);
        }
        self.indexes.insert(field.to_string(), index);
        true
    }

    #[cfg(test)]
    pub fn has_index(&self, field: &str) -> bool {
        self.indexes.contains_key(field)
    }

    pub fn find(&self, filter: &Document) -> Result<Vec<&Document>, String> {
        Ok(
            self
                .matching(filter)?
                .into_iter()
                .map(|(_, doc)| doc)
                .collect()
        )
    }

    pub fn update(&mut self, filter: &Document, update: &Document) -> Result<usize, String> {
        let mut changed = Vec::new();
        for (id, doc) in self.matching(filter)? {
            let mut new_doc = doc.clone();
            apply_update(&mut new_doc, update)?;
            changed.push((*id, new_doc));
        }

        let count = changed.len();
        for (id, new_doc) in changed {
            if let Some(old) = self.docs.get(&id) {
                for index in self.indexes.values_mut() {
                    index.remove(&id, old);
                    index.add(id, &new_doc);
                }
            }
            self.docs.insert(id, new_doc);
        }
        Ok(count)
    }

    fn matching(&self, filter: &Document) -> Result<Vec<(&ObjectId, &Document)>, String> {
        validate(filter)?;

        let mut found = Vec::new();
        match self.candidates(filter) {
            Some(ids) => {
                for id in ids {
                    if let Some((id, doc)) = self.docs.get_key_value(&id) {
                        if matches(doc, filter)? {
                            found.push((id, doc));
                        }
                    }
                }
            }
            None => {
                for (id, doc) in &self.docs {
                    if matches(doc, filter)? {
                        found.push((id, doc));
                    }
                }
            }
        }
        Ok(found)
    }

    // Top-level entries of a filter all have to match, so any one of them that
    // an index can answer gives a list that holds every match. `matches` still
    // checks the whole filter on those documents.
    fn candidates(&self, filter: &Document) -> Option<Vec<ObjectId>> {
        for (name, condition) in &filter.fields {
            if !name.starts_with('$') {
                if let Some(ids) = self.lookup(name, condition) {
                    return Some(ids);
                }
            }
        }
        None
    }

    fn lookup(&self, field: &str, condition: &Value) -> Option<Vec<ObjectId>> {
        if let (true, Value::ObjectId(id)) = (field == "_id", condition) {
            return Some(if self.docs.contains_key(id) { vec![*id] } else { vec![] });
        }

        let index = self.indexes.get(field)?;
        match condition {
            Value::Document(ops) if is_operator_doc(ops) => {
                let Some(Value::Array(values)) = ops.fields.get("$in") else {
                    return index.range(ops);
                };
                let mut ids = HashSet::new();
                for value in values {
                    ids.extend(index.lookup(value)?);
                }
                Some(ids.into_iter().collect())
            }
            _ => index.lookup(condition),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_then_get() {
        let mut c = Collection::new();
        let id = c.insert(Document::new()).unwrap();
        let doc = c.get(&id).unwrap();
        assert!(doc.fields.contains_key("_id"));
    }

    #[test]
    fn delete_removes() {
        let mut c = Collection::new();
        let id = c.insert(Document::new()).unwrap();
        assert!(c.delete(&id).is_some());
        assert!(c.get(&id).is_none());
    }

    #[test]
    fn insert_rejects_duplicate_id() {
        let mut c = Collection::new();
        let id = c.insert(Document::new()).unwrap();

        let mut copy = Document::new();
        copy.fields.insert(String::from("_id"), Value::ObjectId(id));
        assert!(c.insert(copy).is_err());
    }

    #[test]
    fn insert_rejects_non_object_id() {
        let mut c = Collection::new();
        let mut doc = Document::new();
        doc.fields.insert(String::from("_id"), Value::Int(1));
        assert!(c.insert(doc).is_err());
    }

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn gt(n: i64) -> Value {
        Value::Document(Document::from_pairs(vec![("$gt", Value::Int(n))]))
    }

    fn inc_age() -> Document {
        let age = Document::from_pairs(vec![("age", Value::Int(1))]);
        Document::from_pairs(vec![("$inc", Value::Document(age))])
    }

    fn people() -> Collection {
        let mut c = Collection::new();
        c.insert(
            Document::from_pairs(vec![("name", s("Dylan")), ("age", Value::Int(25))])
        ).unwrap();
        c.insert(Document::from_pairs(vec![("name", s("Sam")), ("age", Value::Int(17))])).unwrap();
        c.insert(Document::from_pairs(vec![("name", s("Alex")), ("age", Value::Int(40))])).unwrap();
        c
    }

    #[test]
    fn find_by_equality() {
        let c = people();
        let filter = Document::from_pairs(vec![("name", s("Sam"))]);
        assert_eq!(c.find(&filter).unwrap().len(), 1);
    }

    #[test]
    fn find_with_operator() {
        let c = people();
        let filter = Document::from_pairs(vec![("age", gt(18))]);
        assert_eq!(c.find(&filter).unwrap().len(), 2);
    }

    #[test]
    fn find_with_empty_filter_returns_everything() {
        let c = people();
        assert_eq!(c.find(&Document::new()).unwrap().len(), 3);
    }

    #[test]
    fn find_with_bad_filter_is_an_error() {
        let c = people();
        let filter = Document::from_pairs(vec![("$nope", Value::Int(1))]);
        assert!(c.find(&filter).is_err());
    }

    #[test]
    fn update_changes_every_match() {
        let mut c = people();
        let filter = Document::from_pairs(vec![("age", gt(18))]);
        assert_eq!(c.update(&filter, &inc_age()).unwrap(), 2);

        let now_26 = Document::from_pairs(vec![("age", Value::Int(26))]);
        assert_eq!(c.find(&now_26).unwrap().len(), 1);
        let still_17 = Document::from_pairs(vec![("age", Value::Int(17))]);
        assert_eq!(c.find(&still_17).unwrap().len(), 1);
    }

    #[test]
    fn failed_update_changes_nothing() {
        let mut c = people();
        c.insert(Document::from_pairs(vec![("name", s("Robin")), ("age", s("unknown"))])).unwrap();

        assert!(c.update(&Document::new(), &inc_age()).is_err());
        let still_25 = Document::from_pairs(vec![("age", Value::Int(25))]);
        assert_eq!(c.find(&still_25).unwrap().len(), 1);
    }

    fn eq(field: &str, value: Value) -> Document {
        Document::from_pairs(vec![(field, value)])
    }

    fn ids(docs: Vec<&Document>) -> Vec<String> {
        let mut ids: Vec<String> = docs
            .iter()
            .map(|doc| doc.id_field("_id").unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn index_gives_the_same_answers_as_a_scan() {
        let mut plain = Collection::new();
        let mut indexed = Collection::new();
        indexed.create_index("age");
        indexed.create_index("name");

        let ages = [
            Value::Int(10),
            Value::Float(10.0),
            Value::Int(20),
            Value::Null,
            Value::Bool(true),
            s("10"),
            Value::Array(vec![Value::Int(10)]),
            Value::Float(f64::NAN),
            Value::Float(-0.0),
            Value::Int(0),
            Value::Float(-7.5),
            Value::Int(9007199254740992),
            Value::Int(9007199254740993),
            s("apple"),
            s("banana"),
            s(""),
        ];
        for (i, age) in ages.iter().enumerate() {
            for name in ["a", "b"] {
                let mut doc = Document::from_pairs(vec![
                    ("age", age.clone()),
                    ("name", s(name)),
                    ("n", Value::Int(i as i64)),
                ]);
                doc.ensure_id();
                plain.insert(doc.clone()).unwrap();
                indexed.insert(doc).unwrap();
            }
        }
        let mut no_age = Document::from_pairs(vec![("name", s("a"))]);
        no_age.ensure_id();
        plain.insert(no_age.clone()).unwrap();
        indexed.insert(no_age).unwrap();

        let range = |ops: Vec<(&str, Value)>| Value::Document(Document::from_pairs(ops));
        let in_values = |values: Vec<Value>| eq("age", Value::Document(eq("$in", Value::Array(values))));
        let mut and_name = eq("age", Value::Int(10));
        and_name.fields.insert(String::from("name"), s("a"));
        let mut and_range = eq("name", s("b"));
        and_range.fields.insert(String::from("n"), gt(2));

        let filters = vec![
            eq("age", Value::Int(10)),
            eq("age", Value::Float(10.0)),
            eq("age", Value::Int(20)),
            eq("age", Value::Null),
            eq("age", Value::Bool(true)),
            eq("age", s("10")),
            eq("age", Value::Array(vec![Value::Int(10)])),
            eq("age", Value::Int(99)),
            eq("height", Value::Int(1)),
            eq("age", gt(15)),
            in_values(vec![Value::Int(10), Value::Int(20)]),
            in_values(vec![Value::Int(99)]),
            in_values(vec![]),
            in_values(vec![Value::Int(10), Value::Array(vec![])]),
            and_name,
            and_range,
            eq("age", range(vec![("$gt", Value::Int(10))])),
            eq("age", range(vec![("$gte", Value::Int(10))])),
            eq("age", range(vec![("$lt", Value::Int(20))])),
            eq("age", range(vec![("$lte", Value::Float(10.0))])),
            eq("age", range(vec![("$gt", Value::Int(0)), ("$lt", Value::Int(20))])),
            eq("age", range(vec![("$gt", Value::Int(20)), ("$lt", Value::Int(10))])),
            eq("age", range(vec![("$gt", Value::Float(-1.0)), ("$lte", Value::Int(0))])),
            eq("age", range(vec![("$lt", Value::Float(-7.5))])),
            eq("age", range(vec![("$gte", Value::Float(-7.5))])),
            eq("age", range(vec![("$gt", Value::Int(9007199254740992))])),
            eq("age", range(vec![("$gte", Value::Int(9007199254740993))])),
            eq("age", range(vec![("$lt", Value::Int(9007199254740993))])),
            eq("age", range(vec![("$gt", Value::Float(f64::NAN))])),
            eq("age", range(vec![("$gt", Value::Float(f64::NEG_INFINITY))])),
            eq("age", range(vec![("$gt", s("a"))])),
            eq("age", range(vec![("$gte", s("")), ("$lt", s("b"))])),
            eq("age", range(vec![("$gt", Value::Bool(false))])),
            eq("age", range(vec![("$gt", Value::Null)])),
            eq("age", range(vec![("$gt", Value::Int(10)), ("$ne", Value::Int(20))])),
            eq("name", range(vec![("$gt", s("a"))])),
            eq("name", s("a")),
            Document::new(),
        ];
        for filter in &filters {
            assert_eq!(ids(plain.find(filter).unwrap()), ids(indexed.find(filter).unwrap()));
        }
    }

    #[test]
    fn indexes_are_used_when_they_can_be() {
        let mut c = people();
        c.create_index("name");

        assert!(c.candidates(&eq("name", s("Sam"))).is_some());
        assert!(c.candidates(&eq("name", Value::Document(eq("$in", Value::Array(vec![s("Sam")]))))).is_some());
        assert!(c.candidates(&eq("age", Value::Int(25))).is_none());

        c.create_index("age");
        let over = |n| eq("age", Value::Document(eq("$gt", Value::Int(n))));
        assert!(c.candidates(&over(18)).is_some());
        assert_eq!(c.find(&over(18)).unwrap().len(), 2);
        assert_eq!(c.find(&over(25)).unwrap().len(), 1);
        assert!(c.candidates(&eq("name", Value::Document(eq("$ne", s("Sam"))))).is_none());
        assert!(c.candidates(&Document::new()).is_none());
    }

    #[test]
    fn index_follows_updates_and_deletes() {
        let mut c = people();
        c.create_index("age");

        let filter = Document::from_pairs(vec![("age", gt(18))]);
        c.update(&filter, &inc_age()).unwrap();
        assert_eq!(c.find(&eq("age", Value::Int(25))).unwrap().len(), 0);
        assert_eq!(c.find(&eq("age", Value::Int(26))).unwrap().len(), 1);

        let dylan = c.find(&eq("age", Value::Int(26))).unwrap()[0].id_field("_id").unwrap();
        c.delete(&dylan);
        assert_eq!(c.find(&eq("age", Value::Int(26))).unwrap().len(), 0);

        c.insert(eq("age", Value::Int(26))).unwrap();
        assert_eq!(c.find(&eq("age", Value::Int(26))).unwrap().len(), 1);
    }

    #[test]
    fn index_can_be_made_after_the_data() {
        let mut c = people();
        assert!(c.create_index("name"));
        assert!(!c.create_index("name"));
        assert!(c.has_index("name"));
        assert_eq!(c.find(&eq("name", s("Sam"))).unwrap().len(), 1);
    }

    #[test]
    fn find_by_id_in_a_filter() {
        let c = people();
        let id = c.find(&eq("name", s("Sam"))).unwrap()[0].id_field("_id").unwrap();
        assert_eq!(c.find(&eq("_id", Value::ObjectId(id))).unwrap().len(), 1);
        assert_eq!(c.find(&eq("_id", Value::ObjectId(ObjectId::new()))).unwrap().len(), 0);
    }

    #[test]
    fn bad_filter_is_an_error_even_when_nothing_can_match() {
        let mut c = people();
        c.create_index("name");
        let mut filter = eq("name", s("nobody"));
        filter.fields.insert(String::from("$nope"), Value::Int(1));
        assert!(c.find(&filter).is_err());
        assert!(c.update(&filter, &inc_age()).is_err());
    }
}
