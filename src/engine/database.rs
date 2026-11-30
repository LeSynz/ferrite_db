use std::collections::HashMap;
use std::path::Path;

use super::collection::Collection;
use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::storage::log::{ Durable, Entry, Log, SyncPolicy };

// the log is rewritten once it holds this many entries and twice as many as it needs
const COMPACT_MIN: usize = 10_000;

pub struct Database {
    collections: HashMap<String, Collection>,
    log: Option<Log>,
    compact_min: usize,
}

impl Database {
    pub fn new() -> Self {
        Database { collections: HashMap::new(), log: None, compact_min: COMPACT_MIN }
    }

    pub fn open(path: &Path, policy: SyncPolicy) -> Result<Database, String> {
        let (log, entries) = Log::open(path, policy)?;

        let mut db = Database::new();
        for entry in entries {
            db.apply(entry)?;
        }
        db.log = Some(log);
        db.maybe_compact();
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
            Entry::CreateIndex { collection, field } => {
                self.collection(&collection).create_index(&field);
            }
            Entry::Delete { collection, id } => {
                self.collection(&collection).delete(&id);
            }
        }
        Ok(())
    }

    pub fn durable(&self) -> Option<Durable> {
        self.log.as_ref().and_then(|log| log.durable())
    }

    // apply first, log after, so failed changes never reach the log
    fn log(&mut self, entry: Entry) -> Result<(), String> {
        let Some(log) = &mut self.log else {
            return Ok(());
        };
        log.append(&entry)?;
        self.maybe_compact();
        Ok(())
    }

    // The change that got us here already succeeded, so a failure is only reported.
    fn maybe_compact(&mut self) {
        let Some(log) = &self.log else {
            return;
        };
        let needed: usize = self.collections
            .values()
            .map(|c| c.len() + c.index_fields().count())
            .sum();

        if log.len() >= self.compact_min && log.len() >= 2 * needed {
            if let Err(e) = self.compact() {
                eprintln!("cannot compact log: {}", e);
            }
        }
    }

    // Rewrites the log as one entry per document and index. Holds up writers
    // while it runs, for as long as it takes to write every document.
    pub fn compact(&mut self) -> Result<(), String> {
        let Some(log) = &mut self.log else {
            return Err(String::from("database has no log"));
        };

        let entries = self.collections.iter().flat_map(|(name, c)| {
            let inserts = c
                .docs()
                .map(move |doc| Entry::Insert { collection: name.clone(), doc: doc.clone() });
            let indexes = c
                .index_fields()
                .map(move |field| Entry::CreateIndex {
                    collection: name.clone(),
                    field: field.to_string(),
                });
            inserts.chain(indexes)
        });
        log.compact(entries)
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

    pub fn create_index(&mut self, collection: &str, field: &str) -> Result<bool, String> {
        if field.is_empty() || field.starts_with('$') {
            return Err(String::from("bad index field"));
        }
        if !self.collection(collection).create_index(field) {
            return Ok(false);
        }
        self.log(Entry::CreateIndex { collection: collection.to_string(), field: field.to_string() })?;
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
    use std::time::Duration;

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
            let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
            let kept = db.insert("users", person(10)).unwrap();
            let removed = db.insert("users", person(20)).unwrap();
            db.insert("admins", person(30)).unwrap();
            db.update("users", &age_over(0), &add_to_age(1)).unwrap();
            db.delete("users", &removed).unwrap();
            (kept, removed)
        };

        let db = Database::open(&path, SyncPolicy::Always).unwrap();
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
            let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
            let id = db.insert("users", person(10)).unwrap();

            let mut copy = person(99);
            copy.fields.insert(String::from("_id"), Value::ObjectId(id));
            assert!(db.insert("users", copy).is_err());

            let bad_update = Document::from_pairs(vec![("$nope", Value::Int(1))]);
            assert!(db.update("users", &Document::new(), &bad_update).is_err());
        }

        let db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(count(&db, "users"), 1);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn half_written_last_line_is_dropped() {
        let path = temp_log("partial");

        {
            let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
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
            let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
            assert_eq!(count(&db, "users"), 1);
            db.insert("users", person(2)).unwrap();
        }

        let db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(count(&db, "users"), 2);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn corrupt_line_is_an_error() {
        let path = temp_log("corrupt");
        fs::write(&path, "this is not json\n").unwrap();

        let err = Database::open(&path, SyncPolicy::Always).err().unwrap();
        assert!(err.contains("line 1"), "{}", err);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn unknown_op_is_an_error() {
        let path = temp_log("unknown_op");
        fs::write(&path, "{\"op\":\"explode\",\"collection\":\"users\"}\n").unwrap();

        assert!(Database::open(&path, SyncPolicy::Always).is_err());

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn interval_sync_keeps_data() {
        let path = temp_log("interval");

        {
            let policy = SyncPolicy::Every(Duration::from_millis(10));
            let mut db = Database::open(&path, policy).unwrap();
            db.insert("users", person(1)).unwrap();
            db.insert("users", person(2)).unwrap();
        }

        let db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(count(&db, "users"), 2);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn indexes_come_back_after_reopen() {
        let path = temp_log("index");

        {
            let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
            db.insert("users", person(1)).unwrap();
            assert!(db.create_index("users", "age").unwrap());
            assert!(!db.create_index("users", "age").unwrap());
            db.insert("users", person(1)).unwrap();
        }

        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert!(db.collection("users").has_index("age"));
        let filter = Document::from_pairs(vec![("age", Value::Int(1))]);
        assert_eq!(db.find("users", &filter).unwrap().len(), 2);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn bad_index_field_is_an_error() {
        let mut db = Database::new();
        assert!(db.create_index("users", "").is_err());
        assert!(db.create_index("users", "$age").is_err());
    }

    fn file_len(path: &PathBuf) -> u64 {
        fs::metadata(path).unwrap().len()
    }

    fn churn(db: &mut Database, times: i64) {
        for _ in 0..times {
            db.update("users", &age_over(0), &add_to_age(1)).unwrap();
        }
    }

    #[test]
    fn compact_shrinks_the_log_and_keeps_the_data() {
        let path = temp_log("compact");

        {
            let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
            db.insert("users", person(1)).unwrap();
            let gone = db.insert("users", person(2)).unwrap();
            churn(&mut db, 20);
            db.delete("users", &gone).unwrap();
            db.create_index("users", "age").unwrap();

            let before = file_len(&path);
            db.compact().unwrap();
            assert!(file_len(&path) < before);
            // one insert and one index
            assert_eq!(db.log.as_ref().unwrap().len(), 2);
        }

        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(count(&db, "users"), 1);
        assert!(db.collection("users").has_index("age"));
        let filter = Document::from_pairs(vec![("age", Value::Int(21))]);
        assert_eq!(db.find("users", &filter).unwrap().len(), 1);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn writes_after_compaction_are_kept() {
        let policies = [SyncPolicy::Always, SyncPolicy::Every(Duration::from_millis(10))];
        for (i, policy) in policies.into_iter().enumerate() {
            let path = temp_log(&format!("after_compact_{}", i));

            {
                let mut db = Database::open(&path, policy).unwrap();
                db.insert("users", person(1)).unwrap();
                churn(&mut db, 5);
                db.compact().unwrap();
                db.insert("users", person(2)).unwrap();
                churn(&mut db, 1);
            }

            let db = Database::open(&path, SyncPolicy::Always).unwrap();
            assert_eq!(count(&db, "users"), 2);
            let filter = Document::from_pairs(vec![("age", Value::Int(7))]);
            assert_eq!(db.find("users", &filter).unwrap().len(), 1);

            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn leftover_temp_file_does_not_matter() {
        let path = temp_log("leftover");
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        fs::write(&tmp, "half a compaction, not even json").unwrap();

        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.insert("users", person(1)).unwrap();
        db.compact().unwrap();
        assert!(!tmp.exists());
        drop(db);

        let db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(count(&db, "users"), 1);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn compact_needs_a_log() {
        assert!(Database::new().compact().is_err());
    }

    #[test]
    fn log_compacts_itself() {
        let path = temp_log("auto");

        {
            let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
            db.compact_min = 10;
            db.insert("users", person(1)).unwrap();
            churn(&mut db, 30);
            assert!(db.log.as_ref().unwrap().len() < 10);
        }

        let db = Database::open(&path, SyncPolicy::Always).unwrap();
        let filter = Document::from_pairs(vec![("age", Value::Int(31))]);
        assert_eq!(db.find("users", &filter).unwrap().len(), 1);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_log_that_grew_too_big_is_compacted_on_open() {
        let path = temp_log("on_open");

        {
            let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
            db.insert("users", person(1)).unwrap();
            churn(&mut db, 30);
        }

        // the first open sees 31 entries for one document
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(db.log.as_ref().unwrap().len(), 31);
        db.compact_min = 10;
        db.maybe_compact();
        assert_eq!(db.log.as_ref().unwrap().len(), 1);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn only_group_commit_has_a_durable_handle() {
        let path = temp_log("durable_none");
        assert!(Database::new().durable().is_none());
        assert!(Database::open(&path, SyncPolicy::Always).unwrap().durable().is_none());
        assert!(Database::open(&path, SyncPolicy::Group).unwrap().durable().is_some());
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn group_commit_waits_for_the_sync_and_replays() {
        let path = temp_log("group");

        {
            let mut db = Database::open(&path, SyncPolicy::Group).unwrap();
            let durable = db.durable().unwrap();
            assert_eq!(durable.appended(), 0);
            durable.wait(0).unwrap();

            for n in 0..3 {
                db.insert("users", person(n)).unwrap();
            }
            assert_eq!(durable.appended(), 3);
            durable.wait(3).unwrap();
        }

        let db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(count(&db, "users"), 3);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn group_commit_survives_compaction() {
        let path = temp_log("group_compact");

        {
            let mut db = Database::open(&path, SyncPolicy::Group).unwrap();
            let durable = db.durable().unwrap();
            db.insert("users", person(1)).unwrap();
            churn(&mut db, 5);

            db.compact().unwrap();
            durable.wait(durable.appended()).unwrap();

            db.insert("users", person(2)).unwrap();
            durable.wait(durable.appended()).unwrap();
        }

        let db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(count(&db, "users"), 2);

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn many_threads_can_wait_on_the_same_sync() {
        use std::sync::{ Arc, Mutex };
        use std::thread;

        let path = temp_log("group_threads");

        {
            let db = Database::open(&path, SyncPolicy::Group).unwrap();
            let durable = db.durable().unwrap();
            let db = Arc::new(Mutex::new(db));

            let threads: Vec<_> = (0..8)
                .map(|t| {
                    let (db, durable) = (Arc::clone(&db), durable.clone());
                    thread::spawn(move || {
                        for n in 0..25 {
                            let ticket = {
                                let mut db = db.lock().unwrap();
                                db.insert("users", person(t * 100 + n)).unwrap();
                                durable.appended()
                            };
                            durable.wait(ticket).unwrap();
                        }
                    })
                })
                .collect();
            for thread in threads {
                thread.join().unwrap();
            }
            assert_eq!(durable.appended(), 200);
        }

        let db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(count(&db, "users"), 200);

        fs::remove_file(&path).unwrap();
    }
}
