use std::collections::HashMap;
use std::path::Path;

use super::collection::Collection;
use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::storage::log::{ Entry, Log };

pub struct Database {
    collections: HashMap<String, Collection>,
    log: Option<Log>,
}

impl Database {
    pub fn new() -> Self {
        Database { collections: HashMap::new(), log: None }
    }

    pub fn open(path: &Path) -> Result<Database, String> {
        let (log, entries) = Log::open(path)?;

        let mut db = Database::new();
        for entry in entries {
            db.apply(entry)?;
        }
        db.log = Some(log);
        Ok(db)
    }

    fn collection(&mut self, name: &str) -> &mut Collection {
        self.collections.entry(name.to_string()).or_insert_with(Collection::new)
    }

    fn apply(&mut self, entry: Entry) -> Result<(), String> {
        match entry {
            Entry::Insert { collection, doc } => {
                self.collection(&collection).insert(doc)?;
            }
            Entry::Update { collection, filter, update } => {
                self.collection(&collection).update(&filter, &update)?;
            }
            Entry::Delete { collection, id } => {
                self.collection(&collection).delete(&id);
            }
        }
        Ok(())
    }

    // apply first, log after, so failed changes never reach the log
    fn log(&mut self, entry: Entry) -> Result<(), String> {
        match &mut self.log {
            Some(log) => log.append(&entry),
            None => Ok(()),
        }
    }

    pub fn insert(&mut self, collection: &str, mut doc: Document) -> Result<ObjectId, String> {
        // replay needs the same _id
        doc.ensure_id();
        let id = self.collection(collection).insert(doc.clone())?;
        self.log(Entry::Insert { collection: collection.to_string(), doc })?;
        Ok(id)
    }

    pub fn update(
        &mut self,
        collection: &str,
        filter: &Document,
        update: &Document
    ) -> Result<usize, String> {
        let count = self.collection(collection).update(filter, update)?;
        if count > 0 {
            let (filter, update) = (filter.clone(), update.clone());
            self.log(Entry::Update { collection: collection.to_string(), filter, update })?;
        }
        Ok(count)
    }

    pub fn delete(&mut self, collection: &str, id: &ObjectId) -> Result<bool, String> {
        if self.collection(collection).delete(id).is_none() {
            return Ok(false);
        }
        self.log(Entry::Delete { collection: collection.to_string(), id: *id })?;
        Ok(true)
    }

    pub fn get(&self, collection: &str, id: &ObjectId) -> Option<&Document> {
        self.collections.get(collection)?.get(id)
    }

    pub fn find(&self, collection: &str, filter: &Document) -> Result<Vec<&Document>, String> {
        match self.collections.get(collection) {
            Some(c) => c.find(filter),
            None => Ok(Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    use super::*;
    use crate::document::value::Value;

    fn person(age: i64) -> Document {
        Document::from_pairs(vec![("age", Value::Int(age))])
    }

    fn age_over(n: i64) -> Document {
        let over = Document::from_pairs(vec![("$gt", Value::Int(n))]);
        Document::from_pairs(vec![("age", Value::Document(over))])
    }

    fn add_to_age(n: i64) -> Document {
        let add = Document::from_pairs(vec![("age", Value::Int(n))]);
        Document::from_pairs(vec![("$inc", Value::Document(add))])
    }

    fn temp_log(name: &str) -> PathBuf {
        let path = std::env
            ::temp_dir()
            .join(format!("ferrite_{}_{}.log", std::process::id(), name));
        let _ = fs::remove_file(&path);
        path
    }

    fn count(db: &Database, collection: &str) -> usize {
        db.find(collection, &Document::new()).unwrap().len()
    }

    #[test]
    fn documents_are_kept_between_calls() {
        let mut db = Database::new();
        let id = db.insert("users", Document::new()).unwrap();
        assert!(db.get("users", &id).is_some());
    }

    #[test]
    fn collections_are_separate() {
        let mut db = Database::new();
        let id = db.insert("users", Document::new()).unwrap();
        assert!(db.get("admins", &id).is_none());
        assert_eq!(count(&db, "admins"), 0);
    }

    #[test]
    fn delete_reports_whether_anything_was_removed() {
        let mut db = Database::new();
        let id = db.insert("users", Document::new()).unwrap();
        assert!(db.delete("users", &id).unwrap());
        assert!(!db.delete("users", &id).unwrap());
    }

    #[test]
    fn reopening_replays_inserts_updates_and_deletes() {
        let path = temp_log("replay");

        let (kept, removed) = {
            let mut db = Database::open(&path).unwrap();
            let kept = db.insert("users", person(10)).unwrap();
            let removed = db.insert("users", person(20)).unwrap();
            db.insert("admins", person(30)).unwrap();
            db.update("users", &age_over(0), &add_to_age(1)).unwrap();
            db.delete("users", &removed).unwrap();
            (kept, removed)
        };

        let db = Database::open(&path).unwrap();
        assert_eq!(count(&db, "users"), 1);
        assert_eq!(count(&db, "admins"), 1);
        assert!(db.get("users", &removed).is_none());
        let doc = db.get("users", &kept).unwrap();
        assert!(matches!(doc.fields.get("age"), Some(Value::Int(11))));

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn failed_changes_are_not_logged() {
        let path = temp_log("failed");

        {
            let mut db = Database::open(&path).unwrap();
            let id = db.insert("users", person(10)).unwrap();

            let mut copy = person(99);
            copy.fields.insert(String::from("_id"), Value::ObjectId(id));
            assert!(db.insert("users", copy).is_err());

            let bad_update = Document::from_pairs(vec![("$nope", Value::Int(1))]);
            assert!(db.update("users", &Document::new(), &bad_update).is_err());
        }

        let db = Database::open(&path).unwrap();
        assert_eq!(count(&db, "users"), 1);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn half_written_last_line_is_dropped() {
        let path = temp_log("partial");

        {
            let mut db = Database::open(&path).unwrap();
            db.insert("users", person(1)).unwrap();
        }
        fs::OpenOptions
            ::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(br#"{"op":"ins"#)
            .unwrap();

        {
            let mut db = Database::open(&path).unwrap();
            assert_eq!(count(&db, "users"), 1);
            db.insert("users", person(2)).unwrap();
        }

        let db = Database::open(&path).unwrap();
        assert_eq!(count(&db, "users"), 2);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn corrupt_line_is_an_error() {
        let path = temp_log("corrupt");
        fs::write(&path, "this is not json\n").unwrap();

        let err = Database::open(&path).err().unwrap();
        assert!(err.contains("line 1"), "{}", err);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn unknown_op_is_an_error() {
        let path = temp_log("unknown_op");
        fs::write(&path, "{\"op\":\"explode\",\"collection\":\"users\"}\n").unwrap();

        assert!(Database::open(&path).is_err());

        fs::remove_file(&path).unwrap();
    }
}
