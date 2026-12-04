use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use super::*;
use super::super::feed::{ Subscription, Wait };
use crate::server::{ exclusive, shared };
use crate::document::value::Value;
use crate::query::find::Direction;
use crate::users::{ Role, User };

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
fn a_regex_value_survives_a_restart_and_compaction() {
    let json = |text: &str| {
        let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
            panic!("not a document")
        };
        doc
    };
    let count_of = |db: &Database, filter: &str| db.count("c", &json(filter)).unwrap();
    let by_regex = r#"{"re":{"$regularExpression":{"pattern":"^a","options":"i"}}}"#;
    let path = temp_log("regex_value");
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        let first = r#"{"n":1,"re":{"$regularExpression":{"pattern":"^a","options":"i"}}}"#;
        let set = r#"{"$set":{"re":{"$regularExpression":{"pattern":"b"}}}}"#;
        db.insert("c", json(first)).unwrap();
        db.insert("c", json(r#"{"n":2}"#)).unwrap();
        db.create_index("c", "re").unwrap();
        db.update("c", &json(r#"{"n":2}"#), &json(set), None).unwrap();
        assert_eq!(count_of(&db, by_regex), 1);
    }
    for round in 0..2 {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(count_of(&db, by_regex), 1);
        assert_eq!(count_of(&db, r#"{"re":{"$type":"regex"}}"#), 2);
        assert_eq!(count_of(&db, r#"{"re":{"$regex":"b"}}"#), 1);
        let docs = db.find("c", &json(r#"{"n":1}"#), &FindOptions::default()).unwrap();
        assert!(docs[0].get_path("re") == Value::regex("^a", "i").as_ref());
        if round == 0 {
            db.compact().unwrap();
        }
    }
    fs::remove_file(&path).unwrap();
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

    let bad_filter = Document::from_pairs(vec![("$nope", Value::Int(1))]);
    let bad_update = Document::from_pairs(vec![("$nope", Value::Document(Document::new()))]);
    assert!(db.update("ghost", &bad_filter, &set("a", Value::Int(1)), None).is_err());
    assert!(db.update("ghost", &ok, &bad_update, None).is_err());
    assert!(db.update("ghost", &ok, &set("_id", Value::Int(1)), None).is_err());
    assert!(db.delete_many("ghost", &bad_filter, None).is_err());
    assert!(db.count("ghost", &bad_filter).is_err());
    assert!(db.find("ghost", &bad_filter, &FindOptions::default()).is_err());
    assert!(db.collections.is_empty());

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
        assert_eq!(count(&db, "users"), 2);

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
        assert_eq!(db.find("users", &age_over(1), &FindOptions::default()).unwrap().len(), 1);
    }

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

        churn(&mut db, 2);
        assert_eq!(db.retry_at(), first);
        churn(&mut db, 4);
        assert!(db.retry_at() > first);
        assert_eq!(ages(&db), vec![15]);

        fs::remove_dir_all(&tmp).unwrap();
        db.compact().unwrap();
        assert_eq!(db.retry_at(), 0);
    }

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
        let id = db.upsert("c", &filter, &update).unwrap().1.unwrap();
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

    let held = db.writing(db.cell("busy").unwrap(), "busy").unwrap();

    let other = std::sync::Arc::clone(&db);
    finishes_within(5, move || {
        other.insert_in("free", json(r#"{"a":2}"#)).unwrap();
        other.update_in("free", &json(r#"{"a":1}"#), &json(r#"{"$inc":{"a":10}}"#), None).unwrap();
        other.delete_many_in("free", &json(r#"{"a":2}"#), None).unwrap();
        other.create_index_in("free", &[String::from("a")], false).unwrap();
        assert_eq!(other.count("free", &Document::new()).unwrap(), 1);
        let found = other.find("free", &Document::new(), &FindOptions::default()).unwrap();
        assert!(matches!(found[0].get_path("a"), Some(Value::Int(11))));
    });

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
        // a small limit, so the log is rewritten during the run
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
                        // like the server: shared lock for writes, exclusive only to compact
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
    assert_eq!(
        db
            .create_index_in("users", &[String::from("age")], false)
            .unwrap_err()
            .code(),
        "limit"
    );
    assert_eq!(db.upsert("users", &age_over(100), &add_to_age(1)).unwrap_err().code(), "limit");
    assert!(db.get("users", &id).is_some());
    assert!(db.delete_in("users", &id).unwrap());

    db.full_flag().store(false, Ordering::Relaxed);
    db.insert_in("users", person(31)).unwrap();
}

#[test]
fn upserts_with_the_same_filter_at_once_make_one_document() {
    let path = temp_log("upsert_race");
    let (threads, each) = (8, 50);
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.ensure_collection("c");
        let filter = json(r#"{"name":"x"}"#);
        let update = json(r#"{"$inc":{"n":1}}"#);

        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    for _ in 0..each {
                        let (count, _) = db.upsert_in("c", &filter, &update, None).unwrap();
                        assert_eq!(count, 1);
                    }
                });
            }
        });
        let found = db.find("c", &filter, &FindOptions::default()).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].get_path("n") == Some(&Value::Int(threads * each)));
        db.compact().unwrap();
    }

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    let found = db.find("c", &json(r#"{"name":"x"}"#), &FindOptions::default()).unwrap();
    assert_eq!(found.len(), 1);
    assert!(found[0].get_path("n") == Some(&Value::Int(threads * each)));
    fs::remove_file(&path).unwrap();
}

#[test]
fn an_upsert_says_whether_it_made_a_document_and_replays_the_same() {
    let path = temp_log("upsert_log");
    let id = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        let filter = json(r#"{"name":"x"}"#);
        let set = json(r#"{"$set":{"v":1},"$setOnInsert":{"first":true}}"#);
        let (count, id) = db.upsert("c", &filter, &set).unwrap();
        assert_eq!((count, id.is_some()), (1, true));
        let (count, again) = db.upsert("c", &filter, &json(r#"{"$set":{"v":2}}"#)).unwrap();
        assert_eq!((count, again), (1, None));
        id.unwrap()
    };

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    let doc = db.get("c", &id).unwrap();
    assert!(doc.get_path("v") == Some(&Value::Int(2)));
    assert!(doc.get_path("first") == Some(&Value::Bool(true)));
    assert_eq!(count(&db, "c"), 1);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_write_says_where_it_went_in_the_log() {
    let path = temp_log("position");
    let mut db = Database::open(&path, SyncPolicy::Group).unwrap();
    assert_eq!(Database::take_position(), None);

    db.insert("c", person(1)).unwrap();
    assert_eq!(Database::take_position(), Some(1));
    db.insert("c", person(2)).unwrap();
    assert_eq!(Database::take_position(), Some(2));
    assert_eq!(Database::take_position(), None);

    db.update("c", &age_over(100), &add_to_age(1), None).unwrap();
    assert_eq!(Database::take_position(), None);
    db.delete("c", &ObjectId::new()).unwrap();
    assert_eq!(Database::take_position(), None);
    assert!(db.update("c", &Document::new(), &json(r#"{"$nope":1}"#), None).is_err());
    assert_eq!(Database::take_position(), None);

    db.update("c", &Document::new(), &add_to_age(1), None).unwrap();
    assert_eq!(Database::take_position(), Some(3));
    drop(db);
    fs::remove_file(&path).unwrap();

    let mut db = Database::new();
    db.insert("c", person(1)).unwrap();
    assert_eq!(Database::take_position(), None);
}

#[test]
fn a_collection_left_half_changed_by_a_panic_is_read_but_not_written() {
    let mut db = Database::new();
    db.insert("bad", person(1)).unwrap();
    db.insert("good", person(1)).unwrap();

    let cell = db.cell("bad").unwrap();
    let panicked = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let _held = db.writing(cell, "bad").unwrap();
                panic!("a bug somewhere");
            })
            .join()
    });
    assert!(panicked.is_err());

    assert_eq!(count(&db, "bad"), 1);
    let error = db.insert("bad", person(2)).unwrap_err();
    assert!(matches!(error, Error::Storage(_)));
    assert!(error.message().contains("half changed"), "{}", error);
    assert!(db.update("bad", &Document::new(), &add_to_age(1), None).is_err());
    assert!(db.delete_many("bad", &Document::new(), None).is_err());
    assert_eq!(count(&db, "bad"), 1);

    db.insert("good", person(2)).unwrap();
    assert_eq!(count(&db, "good"), 2);
}

#[test]
fn an_update_of_a_few_documents_is_logged_with_their_ids_and_replays_the_same() {
    let path = temp_log("update_ids");
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        for i in 0..100 {
            db.insert("c", json(&format!(r#"{{"n":{},"all":true}}"#, i))).unwrap();
        }
        db.update("c", &json(r#"{"n":7}"#), &json(r#"{"$set":{"seven":true}}"#), None).unwrap();
        db.update("c", &json(r#"{"all":true}"#), &json(r#"{"$inc":{"hits":1}}"#), None).unwrap();
    }

    let (_, entries) = Log::open_all(&path, SyncPolicy::Always).unwrap();
    let filters: Vec<&Document> = entries
        .iter()
        .filter_map(|entry| {
            match entry {
                Entry::Update { filter, .. } => Some(filter),
                _ => None,
            }
        })
        .collect();
    assert_eq!(filters.len(), 2);
    assert!(filters[0].fields.contains_key("_id") && !filters[0].fields.contains_key("n"));
    assert!(filters[1].fields.contains_key("all"));

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    let seven = db.find("c", &json(r#"{"seven":true}"#), &FindOptions::default()).unwrap();
    assert_eq!(seven.len(), 1);
    assert!(seven[0].get_path("n") == Some(&Value::Int(7)));
    assert_eq!(db.find("c", &json(r#"{"hits":1}"#), &FindOptions::default()).unwrap().len(), 100);
    fs::remove_file(&path).unwrap();
}

#[test]
fn the_count_that_decides_on_compaction_follows_the_changes() {
    let path = temp_log("live_count");
    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    db.create_index("c", "age").unwrap();
    for i in 0..10 {
        db.insert("c", person(i)).unwrap();
    }
    db.delete_many("c", &age_over(6), None).unwrap();
    let first = db
        .find("c", &Document::new(), &FindOptions::default())
        .unwrap()[0]
        .id_field("_id")
        .unwrap();
    db.delete("c", &first).unwrap();
    assert_eq!(db.live.load(Ordering::Relaxed), 6 + 1);
    assert_eq!(db.logged.load(Ordering::Relaxed), db.log_len());
    drop(db);

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(db.live.load(Ordering::Relaxed), 6 + 1);
    assert_eq!(db.logged.load(Ordering::Relaxed), db.log_len());
    fs::remove_file(&path).unwrap();
}

fn first_by(field: &str, direction: Direction) -> FindOptions {
    FindOptions { sort: vec![(field.to_string(), direction)], skip: 0, limit: Some(1) }
}

fn first_one() -> FindOptions {
    FindOptions { limit: Some(1), ..FindOptions::default() }
}

fn ids_of(db: &Database, filter: &str) -> Vec<ObjectId> {
    let found = db.find("c", &json(filter), &FindOptions::default()).unwrap();
    found
        .iter()
        .map(|doc| doc.id_field("_id").unwrap())
        .collect()
}

#[test]
fn a_replacement_keeps_the_id_follows_the_indexes_and_is_the_same_after_a_restart_and_a_compaction() {
    let path = temp_log("replace");
    let id = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.create_index("c", "name").unwrap();
        db.create_index("c", "tags").unwrap();
        db.insert("c", json(r#"{"name":"a","n":1,"tags":["x","y"]}"#)).unwrap();
        db.insert("c", json(r#"{"name":"b","n":2}"#)).unwrap();
        let id = ids_of(&db, r#"{"name":"a"}"#)[0];

        let new = json(r#"{"name":"z","tags":["y","w"]}"#);
        let filter = json(r#"{"name":"a"}"#);
        let done = db.replace_in("c", &filter, new, &first_one(), false).unwrap();
        assert_eq!(done, (1, None));
        assert_eq!(db.count("c", &json(r#"{"name":"a"}"#)).unwrap(), 0);
        assert_eq!(ids_of(&db, r#"{"name":"z"}"#), vec![id]);
        assert_eq!(ids_of(&db, r#"{"tags":"w"}"#), vec![id]);
        assert_eq!(db.count("c", &json(r#"{"tags":"x"}"#)).unwrap(), 0);
        assert_eq!(db.count("c", &json(r#"{"n":1}"#)).unwrap(), 0);
        id
    };

    for compact in [false, true] {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        if compact {
            db.compact().unwrap();
            drop(db);
            db = Database::open(&path, SyncPolicy::Always).unwrap();
        }
        let expected = vec![r#"{"n":2,"name":"b"}"#, r#"{"name":"z","tags":["y","w"]}"#];
        assert_eq!(ages_json(&db), expected);
        assert_eq!(ids_of(&db, r#"{"name":"z"}"#), vec![id]);
        assert_eq!(ids_of(&db, r#"{"tags":"w"}"#), vec![id]);
        assert!(db.collections["c"].read().unwrap().has_index("tags"));
    }
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_replacement_with_another_id_or_a_bad_name_changes_nothing() {
    let mut db = Database::new();
    db.create_index("c", "name").unwrap();
    db.insert("c", json(r#"{"name":"a"}"#)).unwrap();
    let before = ages_json(&db);
    let all = json("{}");

    let other = Value::ObjectId(ObjectId::new());
    let with_id = Document::from_pairs(vec![("_id", other), ("name", Value::String("q".into()))]);
    let err = db.replace_in("c", &all, with_id, &first_one(), false).unwrap_err();
    assert_eq!(err.code(), "invalid");
    for bad in [r#"{"$set":{"a":1}}"#, r#"{"a.b":1}"#, r#"{"x":{"$y":1}}"#] {
        let err = db.replace_in("c", &all, json(bad), &first_one(), false).unwrap_err();
        assert_eq!(err.code(), "invalid", "{}", bad);
    }
    let wrong_type = Document::from_pairs(vec![("_id", Value::Int(1))]);
    assert!(db.replace_in("c", &all, wrong_type, &first_one(), false).is_err());
    assert_eq!(ages_json(&db), before);
    assert_eq!(db.count("c", &json(r#"{"name":"a"}"#)).unwrap(), 1);

    let same = ids_of(&db, r#"{"name":"a"}"#)[0];
    let own = Document::from_pairs(vec![("_id", Value::ObjectId(same)), ("k", Value::Int(1))]);
    assert_eq!(db.replace_in("c", &all, own, &first_one(), false).unwrap(), (1, None));
    assert_eq!(ages_json(&db), vec![r#"{"k":1}"#]);
}

#[test]
fn a_replacement_takes_the_first_after_the_sort_and_an_upsert_makes_one_when_nothing_matches() {
    let path = temp_log("replace_upsert");
    let made = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        for n in [3, 1, 2] {
            db.insert("c", json(&format!(r#"{{"n":{},"old":true}}"#, n))).unwrap();
        }
        let all = json("{}");
        let last = first_by("n", Direction::Descending);
        db.replace_in("c", &all, json(r#"{"n":10}"#), &last, false).unwrap();
        let first = first_by("n", Direction::Ascending);
        db.replace_in("c", &all, json(r#"{"n":0}"#), &first, false).unwrap();
        let expected = vec![r#"{"n":0}"#, r#"{"n":10}"#, r#"{"n":2,"old":true}"#];
        assert_eq!(ages_json(&db), expected);

        let none = json(r#"{"n":99}"#);
        let new = || json(r#"{"m":1}"#);
        assert_eq!(db.replace_in("c", &none, new(), &first_one(), false).unwrap(), (0, None));
        let (count, made) = db.replace_in("c", &none, new(), &first_one(), true).unwrap();
        assert_eq!(count, 1);

        let wanted = ObjectId::new();
        let by_id = Document::from_pairs(vec![("_id", Value::ObjectId(wanted))]);
        let (_, named) = db
            .replace_in("c", &by_id, json(r#"{"m":2}"#), &first_one(), true)
            .unwrap();
        assert_eq!(named, Some(wanted));
        made.unwrap()
    };

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(ids_of(&db, r#"{"m":1}"#), vec![made]);
    assert_eq!(db.count("c", &json("{}")).unwrap(), 5);
    fs::remove_file(&path).unwrap();
}

#[test]
fn find_one_and_update_gives_the_document_before_or_after_and_replays_the_same() {
    let path = temp_log("one_and_update");
    let expected = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.create_index("c", "n").unwrap();
        for n in 1..=3 {
            db.insert("c", json(&format!(r#"{{"n":{},"all":true}}"#, n))).unwrap();
        }
        let all = json(r#"{"all":true}"#);
        let bump = json(r#"{"$inc":{"n":10}}"#);

        let top = first_by("n", Direction::Descending);
        let before = db.find_one_and_update_in("c", &all, &bump, &top, false, false).unwrap();
        assert!(before.unwrap().get_path("n") == Some(&Value::Int(3)));
        let bottom = first_by("n", Direction::Ascending);
        let after = db.find_one_and_update_in("c", &all, &bump, &bottom, false, true).unwrap();
        assert!(after.unwrap().get_path("n") == Some(&Value::Int(11)));

        let none = json(r#"{"n":-5}"#);
        let found = db.find_one_and_update_in("c", &none, &bump, &first_one(), false, true);
        assert!(found.unwrap().is_none());
        let bad = json(r#"{"$nope":{"n":1}}"#);
        assert!(db.find_one_and_update_in("c", &none, &bad, &first_one(), false, true).is_err());

        let made = json(r#"{"$set":{"made":true}}"#);
        let found = db.find_one_and_update_in("c", &none, &made, &first_one(), true, false);
        assert!(found.unwrap().is_none());
        let filter = json(r#"{"k":1}"#);
        let made = json(r#"{"$set":{"made":2}}"#);
        let found = db.find_one_and_update_in("c", &filter, &made, &first_one(), true, true);
        let found = found.unwrap().unwrap();
        assert!(found.get_path("k") == Some(&Value::Int(1)));
        assert!(found.get_path("made") == Some(&Value::Int(2)));

        db.insert("c", json(r#"{"xs":[1,2,3],"p":1}"#)).unwrap();
        let on_array = json(r#"{"$set":{"xs.$":9}}"#);
        let filter = json(r#"{"xs":2}"#);
        db.find_one_and_update_in("c", &filter, &on_array, &first_one(), false, false).unwrap();
        ages_json(&db)
    };

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(ages_json(&db), expected);
    assert!(expected.contains(&r#"{"all":true,"n":13}"#.to_string()));
    assert!(expected.contains(&r#"{"p":1,"xs":[1,9,3]}"#.to_string()));
    assert!(expected.contains(&r#"{"k":1,"made":2}"#.to_string()));
    assert!(expected.iter().any(|doc| doc.contains(r#""made":true"#)));
    fs::remove_file(&path).unwrap();
}

#[test]
fn find_one_and_update_with_array_filters_replays_the_same() {
    let path = temp_log("one_and_update_filters");
    let expected = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.create_index("c", "n").unwrap();
        db.insert("c", json(r#"{"n":1,"g":[1,5,9],"k":[{"v":1},{"v":8}]}"#)).unwrap();
        db.insert("c", json(r#"{"n":2,"g":[2,6,10]}"#)).unwrap();
        let all = json("{}");
        let big = r#""$arrayFilters":[{"big":{"$gte":5}}]"#;

        let bump = json(&format!(r#"{{"$inc":{{"g.$[big]":100}},{}}}"#, big));
        let top = first_by("n", Direction::Descending);
        let before = db.find_one_and_update_in("c", &all, &bump, &top, false, false).unwrap();
        assert!(before.unwrap().get_path("g") == Some(&json(r#"{"g":[2,6,10]}"#).fields["g"]));

        let zero = json(&format!(r#"{{"$set":{{"g.$[big]":0}},{}}}"#, big));
        let bottom = first_by("n", Direction::Ascending);
        let after = db.find_one_and_update_in("c", &all, &zero, &bottom, false, true).unwrap();
        assert!(after.unwrap().get_path("g") == Some(&json(r#"{"g":[1,0,0]}"#).fields["g"]));

        let deep = json(r#"{"$set":{"k.$[e].v":0},"$arrayFilters":[{"e.v":{"$gt":5}}]}"#);
        let filter = json(r#"{"k.v":8}"#);
        db.find_one_and_update_in("c", &filter, &deep, &first_one(), false, false).unwrap();

        let no_filter = json(r#"{"$set":{"g.$[big]":0}}"#);
        assert!(db.find_one_and_update_in("c", &all, &no_filter, &top, false, false).is_err());
        ages_json(&db)
    };

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(ages_json(&db), expected);
    assert!(expected.contains(&r#"{"g":[1,0,0],"k":[{"v":1},{"v":0}],"n":1}"#.to_string()));
    assert!(expected.contains(&r#"{"g":[2,106,110],"n":2}"#.to_string()));
    fs::remove_file(&path).unwrap();
}

#[test]
fn find_one_and_delete_removes_the_first_after_the_sort_and_replays_the_same() {
    let path = temp_log("one_and_delete");
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.create_index("c", "n").unwrap();
        for n in 1..=3 {
            db.insert("c", json(&format!(r#"{{"n":{}}}"#, n))).unwrap();
        }
        let all = json("{}");
        let top = first_by("n", Direction::Descending);
        let gone = db.find_one_and_delete_in("c", &all, &top).unwrap();
        assert!(gone.unwrap().get_path("n") == Some(&Value::Int(3)));
        let none = json(r#"{"n":50}"#);
        assert!(db.find_one_and_delete_in("c", &none, &first_one()).unwrap().is_none());
        assert!(db.find_one_and_delete_in("c", &json(r#"{"$bad":1}"#), &first_one()).is_err());
        assert!(db.find_one_and_delete_in("nothing", &none, &first_one()).unwrap().is_none());
        assert_eq!(db.live.load(Ordering::Relaxed), 2 + 1);
        assert_eq!(db.count("c", &json(r#"{"n":3}"#)).unwrap(), 0);
    }

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(ages_json(&db), vec![r#"{"n":1}"#, r#"{"n":2}"#]);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_dropped_collection_is_gone_with_its_indexes_after_a_restart_and_a_compaction() {
    let path = temp_log("drop");
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.create_index("a", "n").unwrap();
        db.insert("a", json(r#"{"n":1}"#)).unwrap();
        db.insert("b", json(r#"{"n":2}"#)).unwrap();
        assert_eq!(db.collection_names(), vec!["a", "b"]);

        assert!(db.drop_collection("a").unwrap());
        assert!(!db.drop_collection("a").unwrap());
        assert!(!db.drop_collection("never").unwrap());
        assert_eq!(db.collection_names(), vec!["b"]);
        assert_eq!(db.live.load(Ordering::Relaxed), 1);

        db.insert("a", json(r#"{"n":3}"#)).unwrap();
        assert_eq!(db.count("a", &json("{}")).unwrap(), 1);
        assert!(!db.collections["a"].read().unwrap().has_index("n"));
        assert!(db.drop_collection("a").unwrap());
    }

    for compact in [false, true] {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        if compact {
            db.compact().unwrap();
            drop(db);
            db = Database::open(&path, SyncPolicy::Always).unwrap();
        }
        assert_eq!(db.collection_names(), vec!["b"]);
        assert_eq!(db.count("a", &json("{}")).unwrap(), 0);
        assert_eq!(db.live.load(Ordering::Relaxed), 1);
    }
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_log_from_before_the_databases_still_opens_and_its_users_are_left_out() {
    let path = temp_log("old_log");
    {
        let (mut log, _) = Log::open_all(&path, SyncPolicy::Always).unwrap();
        let alice = User::new("a long enough password", Role::Admin).unwrap();
        log.append(&(Entry::PutUser { name: String::from("alice"), user: alice })).unwrap();
        log.append(
            &(Entry::Insert { collection: String::from("a"), doc: json(r#"{"n":1}"#) })
        ).unwrap();
        log.append(&Entry::DropDatabase).unwrap();
        log.append(
            &(Entry::Insert { collection: String::from("c"), doc: json(r#"{"n":3}"#) })
        ).unwrap();
    }

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(db.collection_names(), vec!["c"]);
    db.compact().unwrap();
    drop(db);
    let (_, entries) = Log::open_all(&path, SyncPolicy::Always).unwrap();
    assert!(entries.iter().all(|entry| matches!(entry, Entry::Insert { .. })));
    assert_eq!(entries.len(), 1);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_closed_database_lets_go_of_its_log_and_takes_no_more_writes() {
    let path = temp_log("closed");
    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    db.create_index("a", "n").unwrap();
    db.insert("a", json(r#"{"n":1}"#)).unwrap();
    db.insert("b", json(r#"{"n":2}"#)).unwrap();
    assert_eq!(db.close(), 2);
    assert!(db.is_closed());
    assert!(db.collection_names().is_empty());
    assert_eq!(db.live.load(Ordering::Relaxed), 0);
    assert_eq!(db.insert_in("b", json(r#"{"n":3}"#)).unwrap_err().code(), "invalid");

    // the file is not locked any more, so it can be opened again
    let again = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(again.collection_names(), vec!["a", "b"]);
    fs::remove_file(&path).unwrap();
}

#[test]
fn an_empty_collection_is_not_listed() {
    let mut db = Database::new();
    let id = db.insert("a", Document::new()).unwrap();
    db.ensure_collection("b");
    assert_eq!(db.collection_names(), vec!["a"]);
    db.delete("a", &id).unwrap();
    assert!(db.collection_names().is_empty());
    assert!(!db.drop_collection("a").unwrap());
    assert!(!db.has_collection("a"));
}

#[test]
fn many_inserts_are_all_or_nothing_and_one_log_append() {
    let path = temp_log("insert_many");
    let ids = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.create_index("c", "n").unwrap();
        let taken = db.insert("c", json(r#"{"n":0}"#)).unwrap();
        let logged = db.log_len();

        let mut clash = vec![json(r#"{"n":1}"#), json(r#"{"n":2}"#)];
        clash.push(Document::from_pairs(vec![("_id", Value::ObjectId(taken))]));
        assert_eq!(db.insert_many_in("c", clash).unwrap_err().code(), "duplicate");
        assert_eq!(db.count("c", &json("{}")).unwrap(), 1);
        assert_eq!(db.count("c", &json(r#"{"n":1}"#)).unwrap(), 0);
        assert_eq!(db.log_len(), logged);

        assert!(db.insert_many_in("c", vec![json(r#"{"a":1}"#), json(r#"{"$a":1}"#)]).is_err());
        assert_eq!(db.count("c", &json("{}")).unwrap(), 1);

        let ids = db.insert_many_in("c", vec![json(r#"{"n":1}"#), json(r#"{"n":2}"#)]).unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(db.log_len(), logged + 2);
        assert_eq!(db.live.load(Ordering::Relaxed), 3 + 1);
        ids
    };

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(db.count("c", &json("{}")).unwrap(), 3);
    assert_eq!(ids_of(&db, r#"{"n":2}"#), vec![ids[1]]);
    fs::remove_file(&path).unwrap();
}

#[test]
fn distinct_gives_each_value_once_in_order_and_takes_array_elements() {
    let mut db = Database::new();
    for text in [
        r#"{"c":"b","t":["x","y"],"k":{"a":1}}"#,
        r#"{"c":"a","t":["y","z"],"k":{"a":1}}"#,
        r#"{"c":"b","t":[],"k":{"a":2}}"#,
        r#"{"c":3,"k":null}"#,
        r#"{"other":1}"#,
    ] {
        db.insert("c", json(text)).unwrap();
    }
    let show = |field: &str, filter: &str| {
        let values = db.distinct("c", field, &json(filter)).unwrap();
        crate::document::json::to_json(&Value::Array(values))
    };
    assert_eq!(show("c", "{}"), r#"[3,"a","b"]"#);
    assert_eq!(show("t", "{}"), r#"["x","y","z"]"#);
    assert_eq!(show("k.a", "{}"), "[1,2]");
    assert_eq!(show("k", r#"{"k.a":{"$gt":1}}"#), r#"[{"a":2}]"#);
    assert_eq!(show("c", r#"{"c":"b"}"#), r#"["b"]"#);
    assert_eq!(show("missing", "{}"), "[]");
    db.insert("c", json(r#"{"c":3.0}"#)).unwrap();
    assert_eq!(db.distinct("c", "c", &json("{}")).unwrap().len(), 3);
    assert!(db.distinct("c", "c", &json(r#"{"$bad":1}"#)).is_err());
    assert!(db.distinct("nothing", "c", &json(r#"{"$bad":1}"#)).is_err());
    assert!(db.distinct("nothing", "c", &json("{}")).unwrap().is_empty());
}

#[test]
fn a_log_of_the_entries_from_before_the_new_ones_still_replays() {
    let path = temp_log("old_entries");
    let id = ObjectId::new();
    let gone = ObjectId::new();
    {
        let (mut log, _) = Log::open_all(&path, SyncPolicy::Always).unwrap();
        let c = || String::from("c");
        let doc = |id: ObjectId, n: i64| {
            Document::from_pairs(vec![("_id", Value::ObjectId(id)), ("n", Value::Int(n))])
        };
        log.append(
            &(Entry::CreateIndex {
                collection: c(),
                fields: vec![String::from("n")],
                unique: false,
            })
        ).unwrap();
        log.append(&(Entry::Insert { collection: c(), doc: doc(id, 1) })).unwrap();
        log.append(&(Entry::Insert { collection: c(), doc: doc(gone, 2) })).unwrap();
        let update = Entry::Update {
            collection: c(),
            filter: json(r#"{"n":1}"#),
            update: json(r#"{"$inc":{"n":5}}"#),
        };
        log.append(&update).unwrap();
        log.append(&(Entry::Delete { collection: c(), id: gone })).unwrap();
        log.append(&(Entry::DeleteMany { collection: c(), ids: vec![] })).unwrap();
    }

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(ids_of(&db, r#"{"n":6}"#), vec![id]);
    assert_eq!(db.count("c", &json("{}")).unwrap(), 1);
    assert!(db.collections["c"].read().unwrap().has_index("n"));
    fs::remove_file(&path).unwrap();
}

fn fields(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .map(|name| name.to_string())
        .collect()
}

fn row(a: i64, b: i64) -> Document {
    Document::from_pairs(vec![("a", Value::Int(a)), ("b", Value::Int(b))])
}

fn made(db: &Database, names: &[&str], unique: bool) -> bool {
    db.create_index_in("c", &fields(names), unique).unwrap()
}

#[test]
fn unique_and_compound_indexes_survive_a_restart_and_a_compaction() {
    let path = temp_log("index_kinds");

    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.ensure_collection("c");
        assert!(made(&db, &["a"], true));
        assert!(made(&db, &["b"], false));
        assert!(made(&db, &["a", "b"], false));
        assert!(made(&db, &["b", "a"], true));
        assert!(made(&db, &["a", "b", "x"], false));
        assert!(db.drop_index_in("c", &fields(&["a", "b", "x"])).unwrap());
        assert!(!db.drop_index_in("c", &fields(&["a", "b", "x"])).unwrap());
        assert!(db.drop_index_in("c", &fields(&["b"])).unwrap());
        db.insert("c", row(1, 1)).unwrap();
        db.insert("c", row(2, 1)).unwrap();
        assert!(db.insert("c", row(1, 5)).is_err());
    }

    let expected = vec![
        (fields(&["a"]), true),
        (fields(&["a", "b"]), false),
        (fields(&["b", "a"]), true)
    ];
    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(db.list_indexes("c"), expected);
    assert_eq!(db.insert("c", row(1, 9)).unwrap_err().code(), "duplicate_key");
    db.insert("c", row(3, 1)).unwrap();
    assert_eq!(count(&db, "c"), 3);

    db.compact().unwrap();
    assert_eq!(db.list_indexes("c"), expected);
    drop(db);

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(db.list_indexes("c"), expected);
    assert_eq!(db.insert("c", row(3, 2)).unwrap_err().code(), "duplicate_key");
    assert_eq!(count(&db, "c"), 3);
    assert!(db.drop_index_in("c", &fields(&["a"])).unwrap());
    db.insert("c", row(3, 7)).unwrap();
    db.compact().unwrap();
    drop(db);

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(
        db.list_indexes("c"),
        vec![(fields(&["a", "b"]), false), (fields(&["b", "a"]), true)]
    );
    assert_eq!(count(&db, "c"), 4);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_refused_write_is_not_logged() {
    let path = temp_log("refused");
    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    db.ensure_collection("c");
    made(&db, &["a"], true);
    db.insert("c", row(1, 1)).unwrap();
    db.insert("c", row(2, 1)).unwrap();
    let logged = db.log_len();

    assert!(db.insert("c", row(1, 2)).is_err());
    let set = |a: i64| {
        let set = Document::from_pairs(vec![("a", Value::Int(a))]);
        Document::from_pairs(vec![("$set", Value::Document(set))])
    };
    assert_eq!(
        db.update("c", &Document::new(), &set(5), None).unwrap_err().code(),
        "duplicate_key"
    );
    let upsert = Document::from_pairs(vec![("a", Value::Int(1))]);
    assert!(db.upsert("c", &upsert, &set(2)).is_err());
    assert!(db.upsert("c", &Document::from_pairs(vec![("a", Value::Int(7))]), &set(2)).is_err());
    assert_eq!(db.log_len(), logged);
    assert!(db.create_index("c", "a").is_err());
    assert!(!db.create_index("c", "b").is_err());
    drop(db);

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(count(&db, "c"), 2);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_unique_index_over_duplicates_in_the_log_still_opens() {
    let path = temp_log("replay_duplicates");

    {
        let (mut log, _) = Log::open_all(&path, SyncPolicy::Always).unwrap();
        let create = |names: &[&str]| Entry::CreateIndex {
            collection: String::from("c"),
            fields: fields(names),
            unique: true,
        };
        let insert = |a: i64| Entry::Insert { collection: String::from("c"), doc: row(a, 1) };
        log.append(&create(&["a"])).unwrap();
        log.append(&create(&["b", "a"])).unwrap();
        log.append(&insert(1)).unwrap();
        log.append(&insert(1)).unwrap();
        log.append(&insert(2)).unwrap();
        log.append(&create(&["a", "b"])).unwrap();
        let update = Entry::Update {
            collection: String::from("c"),
            filter: Document::new(),
            update: Document::from_pairs(
                vec![("$set", Value::Document(Document::from_pairs(vec![("a", Value::Int(7))])))]
            ),
        };
        log.append(&update).unwrap();
    }

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(count(&db, "c"), 3);
    assert_eq!(db.list_indexes("c").len(), 3);
    assert_eq!(db.insert("c", row(7, 1)).unwrap_err().code(), "duplicate_key");
    db.insert("c", row(8, 1)).unwrap();
    db.compact().unwrap();
    drop(db);

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(count(&db, "c"), 4);
    fs::remove_file(&path).unwrap();
}

#[test]
fn indexes_are_counted_as_live_entries_for_compaction() {
    let mut db = Database::new();
    db.ensure_collection("c");
    made(&db, &["a"], true);
    made(&db, &["a", "b"], false);
    db.insert("c", row(1, 1)).unwrap();
    assert_eq!(db.live.load(Ordering::Relaxed), 3);
    db.drop_index_in("c", &fields(&["a"])).unwrap();
    assert_eq!(db.live.load(Ordering::Relaxed), 2);
    db.count_live();
    assert_eq!(db.live.load(Ordering::Relaxed), 2);
}

#[test]
fn bad_index_fields_are_refused() {
    let db = Database::new();
    let mut db = db;
    db.ensure_collection("c");
    for bad in [vec![], fields(&["a", "a"]), fields(&["a", "$b"]), fields(&["a", ""])] {
        assert!(db.create_index_in("c", &bad, false).is_err());
        assert!(db.drop_index_in("c", &bad).is_err());
    }
    let many: Vec<String> = (0..33).map(|n| format!("f{}", n)).collect();
    assert!(db.create_index_in("c", &many, false).is_err());
    assert!(!db.drop_index_in("nope", &fields(&["a"])).unwrap());
}

#[test]
fn replacing_and_inserting_many_keep_a_unique_index_true() {
    let path = temp_log("unique_many");
    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    db.ensure_collection("c");
    made(&db, &["a"], true);
    made(&db, &["a", "b"], true);
    let first = db.insert("c", row(1, 1)).unwrap();
    let second = db.insert("c", row(2, 2)).unwrap();
    let logged = db.log_len();

    let batch = vec![row(3, 3), row(4, 4), row(3, 9)];
    assert_eq!(db.insert_many_in("c", batch).unwrap_err().code(), "duplicate_key");
    assert_eq!(count(&db, "c"), 2);
    assert_eq!(
        db
            .insert_many_in("c", vec![row(5, 5), row(2, 7)])
            .unwrap_err()
            .code(),
        "duplicate_key"
    );
    assert_eq!(count(&db, "c"), 2);
    assert_eq!(db.log_len(), logged);
    db.insert_many_in("c", vec![row(5, 5), row(6, 6)]).unwrap();

    let by_a = |a: i64| Document::from_pairs(vec![("a", Value::Int(a))]);
    let mut replacement = row(2, 2);
    replacement.fields.insert("_id", Value::ObjectId(first));
    let error = db
        .replace_in("c", &by_a(1), replacement, &FindOptions::default(), false)
        .unwrap_err();
    assert_eq!(error.code(), "duplicate_key");
    assert!(db.get("c", &first).unwrap().fields.get("a") == Some(&Value::Int(1)));
    assert_eq!(db.log_len(), logged + 2);

    let mut same_key = row(2, 2);
    same_key.fields.insert("b", Value::Int(22));
    let replaced = db.replace_in("c", &by_a(2), same_key, &FindOptions::default(), false).unwrap();
    assert_eq!(replaced.0, 1);
    assert!(db.get("c", &second).unwrap().fields.get("b") == Some(&Value::Int(22)));
    drop(db);

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(count(&db, "c"), 4);
    assert!(db.get("c", &second).unwrap().fields.get("b") == Some(&Value::Int(22)));
    assert_eq!(db.insert("c", row(2, 1)).unwrap_err().code(), "duplicate_key");
    fs::remove_file(&path).unwrap();
}

#[test]
fn what_was_replayed_and_what_it_left_is_counted() {
    let path = temp_log("recovered");
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        assert_eq!(db.recovered(), (0, 0));
        for i in 0..5 {
            db.insert("c", json(&format!(r#"{{"n":{}}}"#, i))).unwrap();
        }
        db.insert("other", json(r#"{"n":9}"#)).unwrap();
        db.delete_many("c", &json(r#"{"n":{"$lt":2}}"#), None).unwrap();
    }
    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(db.recovered(), (7, 4));
    fs::remove_file(&path).unwrap();
}

fn drained(subscription: &Subscription) -> Vec<Arc<Event>> {
    match subscription.wait(Duration::ZERO) {
        Wait::Events(events) => events,
        _ => Vec::new(),
    }
}

fn text_of(event: &Event, name: &str) -> String {
    match event.doc.fields.get(name) {
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    }
}

fn ops(events: &[Arc<Event>]) -> Vec<String> {
    events
        .iter()
        .map(|event| format!("{}:{}", text_of(event, "op"), text_of(event, "coll")))
        .collect()
}

fn doc_of(event: &Event) -> &Document {
    match event.doc.fields.get("doc") {
        Some(Value::Document(doc)) => doc,
        _ => panic!("no doc in the event"),
    }
}

#[test]
fn every_kind_of_change_is_published_in_the_order_it_was_logged() {
    let path = temp_log("feed_order");
    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    let subscription = db.feed().watch(None).unwrap();

    let first = db.insert("users", person(1)).unwrap();
    db.insert_many_in("users", vec![person(2), person(3)]).unwrap();
    db.update("users", &age_over(2), &add_to_age(10), None).unwrap();
    db.replace_in("users", &json(r#"{"age":1}"#), person(5), &FindOptions::default(), false)
        .unwrap();
    db.delete("users", &first).unwrap();
    db.create_index("users", "age").unwrap();
    db.delete_many("users", &Document::new(), None).unwrap();
    db.insert("users", person(7)).unwrap();
    db.drop_collection("users").unwrap();

    let events = drained(&subscription);
    assert_eq!(
        ops(&events),
        [
            "insert:users",
            "insert:users",
            "insert:users",
            "update:users",
            "replace:users",
            "delete:users",
            "createIndex:users",
            "delete:users",
            "delete:users",
            "insert:users",
            "drop:users",
        ]
    );
    let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1), "{:?}", seqs);

    assert_eq!(text_of(&events[0], "db"), "");
    assert!(events[0].doc.fields.get("id") == Some(&Value::ObjectId(first)));
    assert!(doc_of(&events[0]).fields.get("age") == Some(&Value::Int(1)));
    // the whole document after the update, not what the update said
    assert!(doc_of(&events[3]).fields.get("age") == Some(&Value::Int(13)));
    assert!(doc_of(&events[4]).fields.get("age") == Some(&Value::Int(5)));
    assert!(events[5].doc.fields.get("id") == Some(&Value::ObjectId(first)));
    assert!(events[5].doc.fields.get("doc").is_none());
    assert!(events[10].doc.fields.get("id").is_none());
    let Some(Value::Array(fields)) = events[6].doc.fields.get("fields") else {
        panic!("no fields on createIndex")
    };
    assert!(fields == &vec![Value::String(String::from("age"))]);
    for event in &events {
        assert!(matches!(event.doc.fields.get("token"), Some(Value::String(_))));
    }
    fs::remove_file(&path).unwrap();
}

#[test]
fn the_other_write_paths_publish_too() {
    let mut db = Database::new();
    let subscription = db.feed().watch(None).unwrap();
    db.ensure_collection("c");
    let by_a = |a: i64| json(&format!(r#"{{"a":{}}}"#, a));
    let set_b = json(r#"{"$set":{"b":1}}"#);

    db.upsert_in("c", &by_a(1), &set_b, None).unwrap();
    db.upsert_in("c", &by_a(1), &json(r#"{"$set":{"b":2}}"#), None).unwrap();
    let updated = db
        .find_one_and_update_in("c", &by_a(1), &set_b, &FindOptions::default(), false, true)
        .unwrap();
    assert!(updated.is_some());
    db.find_one_and_delete_in("c", &by_a(1), &FindOptions::default()).unwrap();
    db.replace_all_in("c", vec![row(1, 1), row(2, 2)]).unwrap();

    let events = drained(&subscription);
    assert_eq!(
        ops(&events),
        ["insert:c", "update:c", "update:c", "delete:c", "drop:c", "insert:c", "insert:c"]
    );
    assert!(doc_of(&events[1]).fields.get("b") == Some(&Value::Int(2)));
    assert!(doc_of(&events[2]).fields.get("b") == Some(&Value::Int(1)));
}

#[test]
fn a_change_that_fails_publishes_nothing() {
    let path = temp_log("feed_failed");
    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    db.ensure_collection("c");
    assert!(made(&db, &["a"], true));
    db.insert("c", row(1, 1)).unwrap();
    let subscription = db.feed().watch(None).unwrap();

    assert_eq!(db.insert("c", row(1, 2)).unwrap_err().code(), "duplicate_key");
    db.insert("c", row(2, 2)).unwrap();
    let clash = json(r#"{"$set":{"a":1}}"#);
    assert!(db.update("c", &json(r#"{"a":2}"#), &clash, None).is_err());
    assert!(db.update("c", &json(r#"{"a":{"$bogus":1}}"#), &clash, None).is_err());
    assert_eq!(db.update("c", &json(r#"{"a":99}"#), &clash, None).unwrap(), 0);
    assert!(!db.delete("c", &ObjectId::new()).unwrap());

    assert_eq!(ops(&drained(&subscription)), ["insert:c"]);

    db.log_mut().fail_next_write_after(9);
    assert!(matches!(db.insert("c", row(3, 3)).unwrap_err(), Error::Storage(_)));
    assert!(drained(&subscription).is_empty());
    fs::remove_file(&path).unwrap();
}

#[test]
fn nothing_is_built_or_numbered_while_nobody_watches() {
    let mut db = Database::new();
    let feed = db.feed();
    let before = feed.token();
    assert!(!feed.recording());

    let id = db.insert("c", row(1, 1)).unwrap();
    db.update("c", &Document::new(), &json(r#"{"$set":{"b":2}}"#), None).unwrap();
    db.delete("c", &id).unwrap();

    assert_eq!(feed.token(), before);
    assert!(!feed.recording());
}

#[test]
fn a_watcher_that_starts_late_sees_only_what_comes_after() {
    let mut db = Database::new();
    db.insert("c", row(1, 1)).unwrap();
    let subscription = db.feed().watch(None).unwrap();
    assert!(drained(&subscription).is_empty());
    db.insert("c", row(2, 2)).unwrap();
    assert_eq!(drained(&subscription).len(), 1);
}

#[test]
fn closing_the_database_publishes_the_drop_and_ends_the_watchers() {
    let mut db = Database::new();
    let subscription = db.feed().watch(None).unwrap();
    db.insert("c", row(1, 1)).unwrap();
    db.close();

    let Wait::Events(events) = subscription.wait(Duration::ZERO) else { panic!("no events") };
    assert_eq!(ops(&events), ["insert:c", "dropDatabase:"]);
    assert!(matches!(subscription.wait(Duration::ZERO), Wait::Ended(_)));
    assert!(db.feed().watch(None).is_err());
}

fn with_id(n: i64) -> Document {
    Document::from_pairs(vec![("_id", Value::ObjectId(ObjectId::new())), ("n", Value::Int(n))])
}

#[test]
fn an_out_is_all_or_nothing_after_a_crash_at_any_byte() {
    let path = temp_log("out_torn");
    let before;
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.insert("users", person(0)).unwrap();
        before = fs::metadata(&path).unwrap().len() as usize;
        db.replace_all_in("users", (1..6).map(person).collect()).unwrap();
    }
    let whole = fs::read(&path).unwrap();

    let torn = temp_log("out_torn_copy");
    for cut in before..=whole.len() {
        fs::write(&torn, &whole[..cut]).unwrap();
        let db = Database::open(&torn, SyncPolicy::Always).unwrap();
        let expected = if cut == whole.len() { 5 } else { 1 };
        assert_eq!(count(&db, "users"), expected, "cut at {} of {}", cut, whole.len());
    }
    fs::remove_file(&path).unwrap();
    fs::remove_file(&torn).unwrap();
}

#[test]
fn a_merge_is_all_or_nothing_after_a_crash_at_any_byte() {
    let path = temp_log("merge_torn");
    let before;
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.insert("users", person(0)).unwrap();
        before = fs::metadata(&path).unwrap().len() as usize;
        db.merge_in("users", (1..6).map(with_id).collect(), &Merge::default()).unwrap();
    }
    let whole = fs::read(&path).unwrap();

    let torn = temp_log("merge_torn_copy");
    for cut in before..=whole.len() {
        fs::write(&torn, &whole[..cut]).unwrap();
        let db = Database::open(&torn, SyncPolicy::Always).unwrap();
        let expected = if cut == whole.len() { 6 } else { 1 };
        assert_eq!(count(&db, "users"), expected, "cut at {} of {}", cut, whole.len());
    }
    fs::remove_file(&path).unwrap();
    fs::remove_file(&torn).unwrap();
}

#[test]
fn an_insert_of_many_is_all_or_nothing_after_a_crash_at_any_byte() {
    let path = temp_log("many_torn");
    let before;
    {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        db.insert("users", person(0)).unwrap();
        before = fs::metadata(&path).unwrap().len() as usize;
        let docs = (1..6).map(person).collect();
        db.insert_many_in("users", docs).unwrap();
    }
    let whole = fs::read(&path).unwrap();

    let torn = temp_log("many_torn_copy");
    for cut in before..=whole.len() {
        fs::write(&torn, &whole[..cut]).unwrap();
        let db = Database::open(&torn, SyncPolicy::Always).unwrap();
        let expected = if cut == whole.len() { 6 } else { 1 };
        assert_eq!(count(&db, "users"), expected, "cut at {} of {}", cut, whole.len());
    }
    fs::remove_file(&path).unwrap();
    fs::remove_file(&torn).unwrap();
}

#[test]
fn an_out_leaves_the_bodies_out_of_events_past_the_budget() {
    let mut db = Database::new();
    let doc = |n: i64| {
        Document::from_pairs(vec![("n", Value::Int(n)), ("text", Value::String("x".repeat(5000)))])
    };
    let cost = crate::query::aggregate::document_cost(&doc(1));
    db.feed = Arc::new(Feed::with_limits("t", 100, 100, cost * 5, Duration::from_secs(3600)));
    let subscription = db.feed().watch(None).unwrap();
    db.ensure_collection("c");

    db.replace_all_in("c", (1..=5).map(doc).collect()).unwrap();

    let events = drained(&subscription);
    assert_eq!(events.len(), 6);
    let with_body = events.iter().filter(|event| event.doc.fields.contains_key("doc")).count();
    let left_out = events.iter().filter(|event| event.doc.fields.contains_key("truncated")).count();
    assert_eq!((with_body, left_out), (2, 3));
    assert!(events[3].doc.fields.get("op") == Some(&Value::String(String::from("insert"))));
}

#[test]
fn a_replica_that_fails_halfway_still_publishes_what_it_applied() {
    let (from, to) = (temp_log("half_leader"), temp_log("half_replica"));
    let id = ObjectId::new();
    let with = |id: &ObjectId, n: i64| {
        Document::from_pairs(vec![("_id", Value::ObjectId(*id)), ("n", Value::Int(n))])
    };
    let bytes = {
        let mut leader = Database::open(&from, SyncPolicy::Always).unwrap();
        leader.insert("c", with(&ObjectId::new(), 1)).unwrap();
        leader.insert("c", with(&id, 2)).unwrap();
        let (_, end) = leader.mark().unwrap().read();
        log::read_records_at(&mut fs::File::open(&from).unwrap(), 8, end, 1 << 20).unwrap()
    };
    let mut replica = Database::open_replica(&to, SyncPolicy::Always).unwrap();
    replica.insert("c", with(&id, 9)).unwrap();
    let subscription = replica.feed().watch(None).unwrap();

    assert!(replica.apply_raw(&bytes).is_err());
    assert_eq!(ops(&drained(&subscription)), ["insert:c"]);
    fs::remove_file(&from).unwrap();
    fs::remove_file(&to).unwrap();
}

#[test]
fn a_replica_applies_the_leaders_records_with_the_same_events_and_the_same_bytes() {
    let (from, to) = (temp_log("replica_leader"), temp_log("replica_copy"));
    let mut leader = Database::open(&from, SyncPolicy::Always).unwrap();
    let mut replica = Database::open_replica(&to, SyncPolicy::Always).unwrap();
    let (watching_leader, watching_replica) = (
        leader.feed().watch(None).unwrap(),
        replica.feed().watch(None).unwrap(),
    );

    leader.insert("users", person(1)).unwrap();
    leader.insert_many_in("users", vec![person(2), person(3)]).unwrap();
    leader.update("users", &age_over(2), &add_to_age(10), None).unwrap();
    leader.create_index("users", "age").unwrap();
    leader.delete_many("users", &age_over(5), None).unwrap();
    leader.log_group(vec![
        Entry::Insert { collection: String::from("more"), doc: person(8) },
        Entry::Insert { collection: String::from("more"), doc: person(9) },
    ]).unwrap();

    let (_, end) = leader.mark().unwrap().read();
    let bytes = log::read_records_at(&mut fs::File::open(&from).unwrap(), 8, end, 1 << 20).unwrap();
    replica.apply_raw(&bytes).unwrap();

    assert_eq!(count(&replica, "users"), count(&leader, "users"));
    assert_eq!(count(&replica, "more"), 2);
    assert_eq!(ops(&drained(&watching_replica)), ops(&drained(&watching_leader)));
    assert_eq!(replica.mark().unwrap().read().1, end);
    drop((leader, replica));
    assert_eq!(fs::read(&from).unwrap(), fs::read(&to).unwrap());

    // what is not whole is refused before anything is changed
    let mut replica = Database::open_replica(&temp_log("replica_cut"), SyncPolicy::Always).unwrap();
    assert!(replica.apply_raw(&bytes[..bytes.len() - 1]).is_err());
    assert_eq!(count(&replica, "users"), 0);
    assert_eq!(replica.mark().unwrap().read().1, 8);
    fs::remove_file(&from).unwrap();
    fs::remove_file(&to).unwrap();
}
