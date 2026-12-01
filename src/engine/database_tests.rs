use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use super::*;
use crate::server::{ exclusive, shared };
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
    let path = std::env::temp_dir().join(format!("ferrite_{}_{}.log", std::process::id(), name));
    let _ = fs::remove_file(&path);
    path
}

fn count(db: &Database, collection: &str) -> usize {
    db.find(collection, &Document::new(), &FindOptions::default()).unwrap().len()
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
        db.update("users", &age_over(0), &add_to_age(1), None).unwrap();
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
        assert!(db.update("users", &Document::new(), &bad_update, None).is_err());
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
        .write_all(&[40, 0, 0, 0, 1, 2, 3])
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
    fs::write(&path, "this is not a log at all\n").unwrap();

    let err = Database::open(&path, SyncPolicy::Always).err().unwrap();
    assert!(matches!(&err, Error::Storage(_)));
    assert!(err.message().contains("ferrite log"), "{}", err);

    fs::remove_file(&path).unwrap();
}

#[test]
fn unknown_op_is_an_error() {
    let path = temp_log("unknown_op");
    let mut bytes = b"FERRITE1".to_vec();
    bytes.extend_from_slice(&crate::storage::log::raw_record(&[99, 0, 0, 0, 0]));
    fs::write(&path, bytes).unwrap();

    let err = Database::open(&path, SyncPolicy::Always).err().unwrap();
    assert!(err.message().contains("unknown op"), "{}", err);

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
    assert_eq!(db.find("users", &filter, &FindOptions::default()).unwrap().len(), 2);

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
        db.update("users", &age_over(0), &add_to_age(1), None).unwrap();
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
        assert_eq!(db.log_len(), 2);
    }

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(count(&db, "users"), 1);
    assert!(db.collection("users").has_index("age"));
    let filter = Document::from_pairs(vec![("age", Value::Int(21))]);
    assert_eq!(db.find("users", &filter, &FindOptions::default()).unwrap().len(), 1);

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
        assert_eq!(db.find("users", &filter, &FindOptions::default()).unwrap().len(), 1);

        fs::remove_file(&path).unwrap();
    }
}

#[test]
fn leftover_temp_file_does_not_matter() {
    let path = temp_log("leftover");
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&tmp, "half a compaction, not even a log").unwrap();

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
        assert!(db.log_len() < 10);
    }

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    let filter = Document::from_pairs(vec![("age", Value::Int(31))]);
    assert_eq!(db.find("users", &filter, &FindOptions::default()).unwrap().len(), 1);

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
    assert_eq!(db.log_len(), 31);
    db.compact_min = 10;
    db.compact_if_wanted();
    assert_eq!(db.log_len(), 1);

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

fn ages(db: &Database) -> Vec<i64> {
    let mut ages: Vec<i64> = db
        .find("users", &Document::new(), &FindOptions::default())
        .unwrap()
        .iter()
        .map(|doc| {
            match doc.fields.get("age") {
                Some(Value::Int(n)) => *n,
                _ => -1,
            }
        })
        .collect();
    ages.sort();
    ages
}

#[test]
fn a_limited_update_replays_onto_the_same_documents() {
    let path = temp_log("limited_update");

    let before = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        for _ in 0..5 {
            db.insert("users", person(1)).unwrap();
        }
        assert_eq!(db.update("users", &age_over(0), &add_to_age(10), Some(2)).unwrap(), 2);
        assert_eq!(db.update("users", &age_over(10), &add_to_age(100), Some(1)).unwrap(), 1);
        ages(&db)
    };
    assert_eq!(before, vec![1, 1, 1, 11, 111]);

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(ages(&db), before);

    fs::remove_file(&path).unwrap();
}

#[test]
fn delete_many_replays() {
    let path = temp_log("delete_many");

    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        for age in [1, 2, 3, 4, 5, 6] {
            db.insert("users", person(age)).unwrap();
        }
        assert_eq!(db.delete_many("users", &age_over(4), None).unwrap(), 2);
        assert_eq!(db.delete_many("users", &age_over(0), Some(2)).unwrap(), 2);
        assert_eq!(db.delete_many("users", &age_over(100), None).unwrap(), 0);
        assert_eq!(db.count("users", &Document::new()).unwrap(), 2);
    }

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(db.count("users", &Document::new()).unwrap(), 2);
    assert_eq!(db.count("nothing", &Document::new()).unwrap(), 0);

    fs::remove_file(&path).unwrap();
}

#[test]
fn nothing_is_logged_when_nothing_changed() {
    let path = temp_log("nothing_changed");

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    db.insert("users", person(1)).unwrap();
    let before = db.log_len();

    db.update("users", &age_over(100), &add_to_age(1), Some(1)).unwrap();
    db.delete_many("users", &age_over(100), None).unwrap();
    assert_eq!(db.log_len(), before);

    fs::remove_file(&path).unwrap();
}

#[test]
fn a_delete_many_survives_compaction() {
    let path = temp_log("delete_compact");

    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        for age in [1, 2, 3] {
            db.insert("users", person(age)).unwrap();
        }
        db.delete_many("users", &age_over(1), None).unwrap();
        db.compact().unwrap();
    }

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(ages(&db), vec![1]);

    fs::remove_file(&path).unwrap();
}

#[test]
fn insert_refuses_field_names_with_dots_or_dollars() {
    let mut db = Database::new();
    for name in ["a.b", "$a", ""] {
        let doc = Document::from_pairs(vec![(name, Value::Int(1))]);
        assert!(db.insert("users", doc).is_err(), "{:?}", name);

        let deep = Document::from_pairs(
            vec![(
                "ok",
                Value::Array(
                    vec![Value::Document(Document::from_pairs(vec![(name, Value::Int(1))]))]
                ),
            )]
        );
        assert!(db.insert("users", deep).is_err(), "{:?}", name);
    }
    assert_eq!(count(&db, "users"), 0);
}

#[test]
fn nested_updates_and_indexes_replay() {
    let path = temp_log("nested");

    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        let mut doc = Document::new();
        doc.set_path("address.zip", Value::Int(10)).unwrap();
        db.insert("users", doc).unwrap();
        db.create_index("users", "address.zip").unwrap();

        let bump = Document::from_pairs(
            vec![(
                "$inc",
                Value::Document(Document::from_pairs(vec![("address.zip", Value::Int(5))])),
            )]
        );
        db.update("users", &Document::new(), &bump, None).unwrap();
        let tag = Document::from_pairs(
            vec![(
                "$set",
                Value::Document(
                    Document::from_pairs(
                        vec![("address.city.name", Value::String(String::from("Leeds")))]
                    )
                ),
            )]
        );
        db.update("users", &Document::new(), &tag, None).unwrap();
    }

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert!(db.collection("users").has_index("address.zip"));
    let filter = Document::from_pairs(vec![("address.zip", Value::Int(15))]);
    assert_eq!(db.find("users", &filter, &FindOptions::default()).unwrap().len(), 1);
    let filter = Document::from_pairs(
        vec![("address.city.name", Value::String(String::from("Leeds")))]
    );
    assert_eq!(db.find("users", &filter, &FindOptions::default()).unwrap().len(), 1);

    fs::remove_file(&path).unwrap();
}

#[test]
fn index_paths_have_to_be_field_names() {
    let mut db = Database::new();
    for field in ["", ".", "a.", ".a", "a..b", "$a", "a.$b"] {
        assert!(db.create_index("users", field).is_err(), "{:?}", field);
    }
    assert!(db.create_index("users", "a.b.c").unwrap());
}

#[test]
fn array_updates_and_indexes_replay() {
    let path = temp_log("arrays");

    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        let mut doc = Document::new();
        doc.set_path("tags", Value::Array(vec![Value::String(String::from("red"))])).unwrap();
        db.insert("users", doc).unwrap();
        db.create_index("users", "tags").unwrap();

        let push = Document::from_pairs(
            vec![(
                "$set",
                Value::Document(
                    Document::from_pairs(vec![("tags.1", Value::String(String::from("blue")))])
                ),
            )]
        );
        assert_eq!(db.update("users", &Document::new(), &push, None).unwrap(), 1);
    }

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert!(db.collection("users").has_index("tags"));
    let blue = Document::from_pairs(vec![("tags", Value::String(String::from("blue")))]);
    assert_eq!(db.find("users", &blue, &FindOptions::default()).unwrap().len(), 1);

    fs::remove_file(&path).unwrap();
}

fn set(path: &str, value: Value) -> Document {
    Document::from_pairs(vec![("$set", Value::Document(Document::from_pairs(vec![(path, value)])))])
}

#[test]
fn a_document_as_deep_as_is_allowed_survives_compaction_and_reopening() {
    let path = temp_log("deepest");
    let deepest = vec!["a"; crate::document::json::MAX_DOC_DEPTH].join(".");
    let too_deep = vec!["a"; crate::document::json::MAX_DOC_DEPTH + 1].join(".");

    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.insert("c", Document::new()).unwrap();

        let error = db
            .update("c", &Document::new(), &set(&too_deep, Value::Int(1)), None)
            .unwrap_err();
        assert!(matches!(error, Error::Limit(_)));
        assert_eq!(
            db.update("c", &Document::new(), &set(&deepest, Value::Int(1)), None).unwrap(),
            1
        );
        // the log has to be able to hold it as an insert
        db.compact().unwrap();
    }

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    let filter = Document::from_pairs(vec![(deepest.as_str(), Value::Int(1))]);
    assert_eq!(db.find("c", &filter, &FindOptions::default()).unwrap().len(), 1);

    fs::remove_file(&path).unwrap();
}

#[test]
fn a_path_of_any_length_is_an_error_not_a_crash() {
    let mut db = Database::new();
    db.insert("c", Document::new()).unwrap();
    for parts in [101, 5_000, 300_000] {
        let long = vec!["a"; parts].join(".");
        assert!(db.update("c", &Document::new(), &set(&long, Value::Int(1)), None).is_err());
    }
    assert_eq!(count(&db, "c"), 1);
}

#[test]
fn an_update_on_a_collection_that_is_not_there_makes_nothing_and_still_checks() {
    let mut db = Database::new();
    let ok = Document::new();
    assert_eq!(db.update("ghost", &ok, &set("a", Value::Int(1)), None).unwrap(), 0);
    assert_eq!(db.delete_many("ghost", &ok, None).unwrap(), 0);
    assert!(!db.delete("ghost", &ObjectId::new()).unwrap());
    assert_eq!(db.count("ghost", &ok).unwrap(), 0);
    assert!(db.find("ghost", &ok, &FindOptions::default()).unwrap().is_empty());
    assert!(db.collections.is_empty());

    // a bad request is a bad request whether or not anything is there to run it on
    let bad_filter = Document::from_pairs(vec![("$nope", Value::Int(1))]);
    let bad_update = Document::from_pairs(vec![("$nope", Value::Document(Document::new()))]);
    assert!(db.update("ghost", &bad_filter, &set("a", Value::Int(1)), None).is_err());
    assert!(db.update("ghost", &ok, &bad_update, None).is_err());
    assert!(db.update("ghost", &ok, &set("_id", Value::Int(1)), None).is_err());
    assert!(db.delete_many("ghost", &bad_filter, None).is_err());
    assert!(db.count("ghost", &bad_filter).is_err());
    assert!(db.find("ghost", &bad_filter, &FindOptions::default()).is_err());
    assert!(db.collections.is_empty());

    // and on one that is there, with nothing that matches
    db.insert("real", Document::new()).unwrap();
    let none = Document::from_pairs(vec![("a", Value::Int(99))]);
    assert!(db.update("real", &none, &bad_update, None).is_err());
    assert!(db.update("real", &none, &set("_id", Value::Int(1)), None).is_err());
    assert_eq!(db.update("real", &none, &set("a", Value::Int(1)), None).unwrap(), 0);
}

#[test]
fn updates_with_several_operators_replay_to_the_same_documents() {
    let path = temp_log("many_operators");

    let both = Document::from_pairs(
        vec![
            (
                "$set",
                Value::Document(
                    Document::from_pairs(
                        vec![("a", Value::Int(10)), ("s.t", Value::String(String::from("x")))]
                    )
                ),
            ),
            (
                "$inc",
                Value::Document(
                    Document::from_pairs(vec![("b", Value::Int(1)), ("c.d", Value::Int(5))])
                ),
            )
        ]
    );

    for round in 0..30 {
        let before = {
            let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
            db.insert("c", Document::new()).unwrap();
            db.update("c", &Document::new(), &both, None).unwrap();
            db.update("c", &Document::new(), &both, None).unwrap();
            ages_json(&db)
        };
        let after = ages_json(&Database::open(&path, SyncPolicy::Always).unwrap());
        assert_eq!(before, after, "round {}", round);
        fs::remove_file(&path).unwrap();
    }
}

// the whole collection as sorted JSON, without the generated ids
fn ages_json(db: &Database) -> Vec<String> {
    let mut all: Vec<String> = db
        .find("c", &Document::new(), &FindOptions::default())
        .unwrap()
        .iter()
        .map(|doc| {
            let mut doc = (*doc).clone();
            doc.fields.remove("_id");
            crate::document::json::to_json(&Value::Document(doc))
        })
        .collect();
    all.sort();
    all
}

#[test]
fn overlapping_targets_are_refused_by_the_database_too() {
    let mut db = Database::new();
    db.insert("c", Document::new()).unwrap();
    let clash = Document::from_pairs(
        vec![
            ("$set", Value::Document(Document::from_pairs(vec![("a", Value::Int(5))]))),
            ("$inc", Value::Document(Document::from_pairs(vec![("a.b", Value::Int(1))])))
        ]
    );
    for _ in 0..20 {
        assert!(db.update("c", &Document::new(), &clash, None).is_err());
    }
    assert_eq!(ages_json(&db), vec![String::from("{}")]);
}

#[test]
fn after_a_write_to_the_log_fails_no_more_changes_are_taken() {
    let path = temp_log("fail_stop");

    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.insert("users", person(1)).unwrap();

        db.log_mut().fail_next_write_after(9);
        let error = db.insert("users", person(2)).unwrap_err();
        assert!(matches!(error, Error::Storage(_)));
        // that one is in memory, and not in the log
        assert_eq!(count(&db, "users"), 2);

        // from here on nothing is applied, whichever way it is asked
        let before = count(&db, "users");
        let any = Document::new();
        for result in [
            db.insert("users", person(3)).map(|_| ()),
            db.update("users", &any, &add_to_age(1), None).map(|_| ()),
            db.delete_many("users", &any, None).map(|_| ()),
            db.create_index("users", "age").map(|_| ()),
            db.delete("users", &ObjectId::new()).map(|_| ()),
            db.compact(),
        ] {
            let error = result.unwrap_err();
            assert!(matches!(error, Error::Storage(_)));
            assert!(error.message().contains("restart"), "{}", error);
        }
        assert_eq!(count(&db, "users"), before);
        assert_eq!(ages(&db), vec![1, 2]);
        // reading goes on
        assert_eq!(db.find("users", &age_over(1), &FindOptions::default()).unwrap().len(), 1);
    }

    // and what a restart reads is what was really written
    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(ages(&db), vec![1]);

    fs::remove_file(&path).unwrap();
}

#[test]
fn a_compaction_that_fails_waits_before_it_tries_again() {
    let path = temp_log("compact_backoff");
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    let _ = fs::remove_dir_all(&tmp);
    // a directory where the new log is to be written, so every try fails
    fs::create_dir(&tmp).unwrap();

    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.compact_min = 6;
        db.insert("users", person(1)).unwrap();
        assert_eq!(db.retry_at(), 0);

        churn(&mut db, 8);
        let first = db.retry_at();
        assert!(first >= 6, "no try was made");

        // these writes are short of where the next try is, and would each have tried again
        churn(&mut db, 2);
        assert_eq!(db.retry_at(), first);
        // and past it there is one more try, which fails and moves the next one on
        churn(&mut db, 4);
        assert!(db.retry_at() > first);
        assert_eq!(ages(&db), vec![15]);
    }

    fs::remove_dir_all(&tmp).unwrap();
    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(ages(&db), vec![15]);
    fs::remove_file(&path).unwrap();
}

#[test]
fn an_entry_that_cannot_be_applied_is_named_when_the_log_is_opened() {
    let path = temp_log("bad_entry");
    let id = ObjectId::new();
    let taken = || Entry::Insert {
        collection: String::from("c"),
        doc: Document::from_pairs(vec![("_id", Value::ObjectId(id))]),
    };

    {
        let (mut log, _) = Log::open_all(&path, SyncPolicy::Always).unwrap();
        log.append(&taken()).unwrap();
        log.append(&taken()).unwrap();
    }

    let error = Database::open(&path, SyncPolicy::Always).err().unwrap();
    assert!(matches!(error, Error::Storage(_)));
    assert!(error.message().contains("entry 2"), "{}", error);
    assert!(error.message().contains("duplicate"), "{}", error);
    fs::remove_file(&path).unwrap();
}

fn user(role: Role) -> User {
    User::new("a long enough password", role).unwrap()
}

#[test]
fn users_are_made_changed_and_dropped() {
    let mut db = Database::new();
    assert!(!db.has_users());
    db.create_user("bob", user(Role::Read)).unwrap();
    db.create_user("alice", user(Role::Admin)).unwrap();
    assert!(db.has_users());
    assert_eq!(db.users(), vec![("alice", Role::Admin), ("bob", Role::Read)]);

    let error = db.create_user("bob", user(Role::Read)).unwrap_err();
    assert!(matches!(error, Error::Duplicate(_)));
    for bad in ["", "has space", "a,b", "a=b", &"x".repeat(65)] {
        assert!(db.create_user(bad, user(Role::Read)).is_err(), "{:?}", bad);
    }

    // a role alone keeps the keys, a password alone keeps the role
    let before = db.user("bob").unwrap().clone();
    db.update_user("bob", None, Some(Role::ReadWrite)).unwrap();
    let after = db.user("bob").unwrap();
    assert_eq!(after.role, Role::ReadWrite);
    assert_eq!((&after.salt, after.stored_key), (&before.salt, before.stored_key));

    db.update_user("bob", Some(user(Role::Read)), None).unwrap();
    let after = db.user("bob").unwrap();
    assert_eq!(after.role, Role::ReadWrite);
    assert_ne!(after.stored_key, before.stored_key);
    assert!(db.update_user("nobody", None, Some(Role::Read)).is_err());

    db.drop_user("bob").unwrap();
    assert!(db.user("bob").is_none());
    assert!(db.drop_user("bob").is_err());
}

#[test]
fn users_come_back_after_a_restart_and_a_compaction() {
    let path = temp_log("users");
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.create_user("alice", user(Role::Admin)).unwrap();
        db.create_user("bob", user(Role::Read)).unwrap();
        db.create_user("carol", user(Role::Read)).unwrap();
        db.update_user("bob", None, Some(Role::ReadWrite)).unwrap();
        db.drop_user("carol").unwrap();
        db.insert("things", person(1)).unwrap();
    }

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(db.users(), vec![("alice", Role::Admin), ("bob", Role::ReadWrite)]);
    let keys = db.user("alice").unwrap().clone();

    db.compact().unwrap();
    drop(db);
    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(db.users(), vec![("alice", Role::Admin), ("bob", Role::ReadWrite)]);
    assert_eq!(db.user("alice").unwrap(), &keys);
    assert_eq!(count(&db, "things"), 1);
    fs::remove_file(&path).unwrap();
}

#[test]
fn the_log_does_not_hold_the_password() {
    let path = temp_log("no_password");
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        let user = User::new("hunter2 hunter2 hunter2", Role::Read).unwrap();
        db.create_user("alice", user).unwrap();
    }
    let bytes = fs::read(&path).unwrap();
    assert!(!bytes.windows(7).any(|w| w == b"hunter2"));
    fs::remove_file(&path).unwrap();
}

#[test]
fn the_new_update_operators_are_the_same_after_a_restart() {
    let json = |text: &str| {
        let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
            panic!("not a document")
        };
        doc
    };
    let everything = |db: &Database| {
        let options = FindOptions::default();
        let mut docs: Vec<String> = db
            .find("c", &Document::new(), &options)
            .unwrap()
            .into_iter()
            .map(|doc| crate::document::json::to_json(&Value::Document(doc.clone())))
            .collect();
        docs.sort();
        docs
    };

    let path = temp_log("new_updates");
    let before = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        for text in [
            r#"{"n":1,"tags":["a","b"],"k":{"x":1,"y":2}}"#,
            r#"{"n":2,"tags":["b","c","b"],"k":{"x":3}}"#,
            r#"{"n":3}"#,
        ] {
            db.insert("c", json(text)).unwrap();
        }
        db.create_index("c", "tags").unwrap();
        let all = Document::new();
        let updates = [
            (all.clone(), r#"{"$mul":{"n":10},"$unset":{"k.x":""}}"#, None),
            (json(r#"{"tags":"b"}"#), r#"{"$pull":{"tags":"b"},"$push":{"seen":1}}"#, None),
            (all.clone(), r#"{"$push":{"log":{"$each":[1,2]}}}"#, Some(2)),
            (json(r#"{"n":{"$mod":[20,0]}}"#), r#"{"$push":{"tags":"new"}}"#, None),
            (all.clone(), r#"{"$addToSet":{"tags":{"$each":["b","extra"]}}}"#, None),
            (all.clone(), r#"{"$min":{"n":15},"$rename":{"seen":"watched"}}"#, None),
            (
                json(r#"{"tags":{"$regex":"^ex"}}"#),
                r#"{"$push":{"tags":{"$each":["z"],"$sort":-1,"$slice":3}},"$pop":{"log":-1}}"#,
                Some(2),
            ),
        ];
        for (filter, update, limit) in updates {
            db.update("c", &filter, &json(update), limit).unwrap();
        }
        everything(&db)
    };
    assert!(before.iter().any(|doc| doc.contains(r#""watched":[1]"#)));

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(everything(&db), before);
    let by_tag = json(r#"{"tags":"new"}"#);
    assert_eq!(db.count("c", &by_tag).unwrap(), 1);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_time_from_current_date_is_the_same_after_a_restart() {
    let json = |text: &str| {
        let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
            panic!("not a document")
        };
        doc
    };
    let seen = |db: &Database| {
        let docs = db.find("c", &json(r#"{"a":1}"#), &FindOptions::default()).unwrap();
        match docs[0].get_path("seen") {
            Some(Value::Date(ms)) => *ms,
            _ => panic!("no date"),
        }
    };

    let path = temp_log("current_date");
    let (first, second) = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.insert("c", json(r#"{"a":1}"#)).unwrap();
        db.insert("c", json(r#"{"a":2}"#)).unwrap();
        db.create_index("c", "seen").unwrap();
        db.update(
            "c",
            &json(r#"{"a":1}"#),
            &json(r#"{"$currentDate":{"seen":true}}"#),
            None
        ).unwrap();
        let first = seen(&db);
        std::thread::sleep(std::time::Duration::from_millis(20));
        db.update(
            "c",
            &json(r#"{"a":2}"#),
            &json(r#"{"$currentDate":{"seen":true},"$inc":{"n":1}}"#),
            None
        ).unwrap();
        (
            first,
            db
                .find("c", &json(r#"{"a":2}"#), &FindOptions::default())
                .unwrap()[0]
                .get_path("seen")
                .cloned(),
        )
    };
    assert!(matches!(second, Some(Value::Date(ms)) if ms >= first + 20));

    std::thread::sleep(std::time::Duration::from_millis(30));
    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(seen(&db), first);
    // and it can be looked up and sorted, by the index
    let by_date = json(&format!(r#"{{"seen":{{"$date":{}}}}}"#, first));
    assert_eq!(db.count("c", &by_date).unwrap(), 1);
    let mut options = FindOptions::default();
    options.sort = vec![(String::from("seen"), crate::query::find::Direction::Descending)];
    let docs = db.find("c", &Document::new(), &options).unwrap();
    assert!(matches!(docs[0].get_path("a"), Some(Value::Int(2))));
    fs::remove_file(&path).unwrap();
}

#[test]
fn positional_updates_are_the_same_after_a_restart() {
    let json = |text: &str| {
        let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
            panic!("not a document")
        };
        doc
    };
    let everything = |db: &Database| {
        let mut docs: Vec<String> = db
            .find("c", &Document::new(), &FindOptions::default())
            .unwrap()
            .into_iter()
            .map(|doc| crate::document::json::to_json(&Value::Document(doc.clone())))
            .collect();
        docs.sort();
        docs
    };

    let path = temp_log("positional");
    let before = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        for text in [
            r#"{"n":1,"g":[10,20,30],"s":[{"k":1},{"k":2}]}"#,
            r#"{"n":2,"g":[20,5],"s":[{"k":2}]}"#,
            r#"{"n":3,"g":[20,20],"s":[]}"#,
            r#"{"n":4,"g":[7]}"#,
        ] {
            db.insert("c", json(text)).unwrap();
        }
        db.create_index("c", "g").unwrap();

        let all = Document::new();
        let steps = [
            (json(r#"{"g":20}"#), r#"{"$set":{"g.$":99}}"#, None),
            // a limit logs the ids, and the filter next to them for the element
            (json(r#"{"g":{"$gt":0}}"#), r#"{"$inc":{"g.$":1}}"#, Some(2)),
            (json(r#"{"s.k":2}"#), r#"{"$set":{"s.$.found":true}}"#, Some(1)),
            (json(r#"{"_id":{"$exists":true}}"#), r#"{"$inc":{"g.$":1}}"#, Some(1)),
            (
                all.clone(),
                r#"{"$inc":{"g.$[big]":1000},"$arrayFilters":[{"big":{"$gt":50}}]}"#,
                None,
            ),
            (all.clone(), r#"{"$set":{"s.$[].seen":1}}"#, None),
        ];
        for (filter, update, limit) in steps {
            // the last two can't be done to a document without the array, which is the test
            let _ = db.update("c", &filter, &json(update), limit);
        }
        everything(&db)
    };
    assert!(before.iter().any(|doc| doc.contains(r#""found":true"#)));
    let raised = |doc: &String| { doc.contains("1099") || doc.contains("1100") };
    assert!(before.iter().any(raised));

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(everything(&db), before);
    fs::remove_file(&path).unwrap();
}

#[test]
fn an_upserted_document_is_the_same_after_a_restart_and_is_found_by_the_index() {
    let json = |text: &str| {
        let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
            panic!("not a document")
        };
        doc
    };
    let path = temp_log("upsert");
    let (id, stamp) = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.create_index("c", "name").unwrap();
        let update = json(
            r#"{"$inc":{"n":1},"$setOnInsert":{"first":true},"$currentDate":{"made":true}}"#
        );
        let filter = json(r#"{"name":"a","tags":[1,2]}"#);
        assert_eq!(db.update("c", &filter, &update, None).unwrap(), 0);
        let id = db.upsert("c", &filter, &update).unwrap();
        let found = db.find("c", &json(r#"{"name":"a"}"#), &FindOptions::default()).unwrap();
        assert_eq!(found.len(), 1);
        let stamp = found[0].get_path("made").cloned();
        assert!(matches!(stamp, Some(Value::Date(_))));
        (id, stamp)
    };

    std::thread::sleep(std::time::Duration::from_millis(20));
    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    let doc = db.get("c", &id).unwrap();
    assert!(doc.get_path("made") == stamp.as_ref());
    assert!(matches!(doc.get_path("n"), Some(Value::Int(1))));
    assert!(matches!(doc.get_path("first"), Some(Value::Bool(true))));
    assert_eq!(db.count("c", &json(r#"{"name":"a"}"#)).unwrap(), 1);
    fs::remove_file(&path).unwrap();
}

fn json(text: &str) -> Document {
    let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
        panic!("not a document")
    };
    doc
}

// runs `f` on a thread, and fails the test if it takes more than `secs`
fn finishes_within<R: Send + 'static>(secs: u64, f: impl (FnOnce() -> R) + Send + 'static) -> R {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(f());
    });
    result
        .recv_timeout(std::time::Duration::from_secs(secs))
        .expect("it was held up by a lock that it has no need of")
}

#[test]
fn a_collection_that_is_busy_does_not_hold_up_another() {
    let mut db = Database::new();
    db.insert("busy", json(r#"{"a":1}"#)).unwrap();
    db.insert("free", json(r#"{"a":1}"#)).unwrap();
    let db = std::sync::Arc::new(db);

    // somebody is in the middle of changing `busy`
    let held = writing(db.cell("busy").unwrap());

    let other = std::sync::Arc::clone(&db);
    finishes_within(5, move || {
        other.insert_in("free", json(r#"{"a":2}"#)).unwrap();
        other.update_in("free", &json(r#"{"a":1}"#), &json(r#"{"$inc":{"a":10}}"#), None).unwrap();
        other.delete_many_in("free", &json(r#"{"a":2}"#), None).unwrap();
        other.create_index_in("free", "a").unwrap();
        assert_eq!(other.count("free", &Document::new()).unwrap(), 1);
        let found = other.find("free", &Document::new(), &FindOptions::default()).unwrap();
        assert!(matches!(found[0].get_path("a"), Some(Value::Int(11))));
    });

    // and `busy` itself has to wait, for reading as well as writing, until it is let go
    let waiting = std::sync::Arc::clone(&db);
    let (started, running) = std::sync::mpsc::channel();
    let (done, finished) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        started.send(()).unwrap();
        let count = waiting.count("busy", &Document::new()).unwrap();
        done.send(count).unwrap();
    });
    running.recv().unwrap();
    assert!(finished.recv_timeout(std::time::Duration::from_millis(150)).is_err());
    drop(held);
    assert_eq!(finished.recv_timeout(std::time::Duration::from_secs(5)).unwrap(), 1);
    reader.join().unwrap();
}

#[test]
fn readers_of_one_collection_do_not_wait_for_each_other() {
    let mut db = Database::new();
    db.insert("c", json(r#"{"a":1}"#)).unwrap();
    let db = std::sync::Arc::new(db);

    let first = reading(db.cell("c").unwrap());
    let other = std::sync::Arc::clone(&db);
    finishes_within(5, move || {
        assert_eq!(other.count("c", &Document::new()).unwrap(), 1);
    });
    drop(first);
}

#[test]
fn many_threads_changing_collections_at_once_lose_nothing_and_the_log_replays_the_same() {
    let path = temp_log("concurrent");
    let threads = 8;
    let per_thread = 150;
    {
        let mut db = Database::open(
            &path,
            SyncPolicy::Every(std::time::Duration::from_millis(5))
        ).unwrap();
        // a small log limit, so that rewrites happen in the middle of it all
        db.compact_min = 60;
        for name in ["a", "b", "c", "shared"] {
            db.ensure_collection(name);
        }
        db.insert("shared", json(r#"{"name":"counter","n":0}"#)).unwrap();
        let db = std::sync::RwLock::new(db);

        std::thread::scope(|scope| {
            for t in 0..threads {
                let db = &db;
                scope.spawn(move || {
                    let own = ["a", "b", "c"][t % 3];
                    for i in 0..per_thread {
                        // what the server does for a write: share the database, and have it
                        // all only to rewrite the log
                        {
                            let guard = shared(db);
                            guard
                                .insert_in(own, json(&format!(r#"{{"t":{},"i":{}}}"#, t, i)))
                                .unwrap();
                            guard
                                .update_in(
                                    "shared",
                                    &json(r#"{"name":"counter"}"#),
                                    &json(r#"{"$inc":{"n":1}}"#),
                                    None
                                )
                                .unwrap();
                            if i % 3 == 0 {
                                guard
                                    .delete_many_in(
                                        own,
                                        &json(&format!(r#"{{"t":{},"i":{}}}"#, t, i)),
                                        None
                                    )
                                    .unwrap();
                            }
                        }
                        if shared(db).wants_compaction() {
                            exclusive(db).compact_if_wanted();
                        }
                    }
                });
            }
        });
        let db = db.into_inner().unwrap();

        let counter = db
            .find("shared", &json(r#"{"name":"counter"}"#), &FindOptions::default())
            .unwrap();
        assert!(
            matches!(counter[0].get_path("n"), Some(Value::Int(n)) if *n == (threads * per_thread) as i64)
        );
        let kept: usize = ["a", "b", "c"]
            .iter()
            .map(|name| count(&db, name))
            .sum();
        assert_eq!(kept, threads * per_thread - (threads * per_thread) / 3);
        // the rewriting really happened
        assert!(db.log_len() < threads * per_thread * 2);
    }

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    let counter = db
        .find("shared", &json(r#"{"name":"counter"}"#), &FindOptions::default())
        .unwrap();
    assert!(
        matches!(counter[0].get_path("n"), Some(Value::Int(n)) if *n == (threads * per_thread) as i64)
    );
    let kept: usize = ["a", "b", "c"]
        .iter()
        .map(|name| count(&db, name))
        .sum();
    assert_eq!(kept, threads * per_thread - (threads * per_thread) / 3);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_full_database_takes_deletes_and_nothing_that_grows_it() {
    let mut db = Database::new();
    let id = db.insert("users", person(30)).unwrap();
    db.ensure_collection("users");
    db.full_flag().store(true, Ordering::Relaxed);

    assert_eq!(db.insert_in("users", person(31)).unwrap_err().code(), "limit");
    let update = db.update_in("users", &Document::new(), &add_to_age(1), None);
    assert_eq!(update.unwrap_err().code(), "limit");
    assert_eq!(db.create_index_in("users", "age").unwrap_err().code(), "limit");
    assert_eq!(db.upsert_in("users", &age_over(100), &add_to_age(1)).unwrap_err().code(), "limit");
    assert!(db.get("users", &id).is_some());
    assert!(db.delete_in("users", &id).unwrap());

    db.full_flag().store(false, Ordering::Relaxed);
    db.insert_in("users", person(31)).unwrap();
}
