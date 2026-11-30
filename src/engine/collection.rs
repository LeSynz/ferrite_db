use std::collections::HashMap;

use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::query::filter::matches;
use crate::query::update::apply_update;

pub struct Collection {
    docs: HashMap<ObjectId, Document>,
}

impl Collection {
    pub fn new() -> Self {
        Collection { docs: HashMap::new() }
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

        self.docs.insert(id, doc);
        Ok(id)
    }

    pub fn get(&self, id: &ObjectId) -> Option<&Document> {
        self.docs.get(id)
    }

    pub fn delete(&mut self, id: &ObjectId) -> Option<Document> {
        self.docs.remove(id)
    }

    // Order is random (HashMap).
    pub fn find(&self, filter: &Document) -> Result<Vec<&Document>, String> {
        let mut found = Vec::new();
        for doc in self.docs.values() {
            if matches(doc, filter)? {
                found.push(doc);
            }
        }
        Ok(found)
    }

    // All or nothing: no document changes if any one fails.
    pub fn update(&mut self, filter: &Document, update: &Document) -> Result<usize, String> {
        let mut changed = Vec::new();
        for (id, doc) in &self.docs {
            if matches(doc, filter)? {
                let mut new_doc = doc.clone();
                apply_update(&mut new_doc, update)?;
                changed.push((*id, new_doc));
            }
        }

        let count = changed.len();
        for (id, doc) in changed {
            self.docs.insert(id, doc);
        }
        Ok(count)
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
}
