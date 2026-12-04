use std::fs;

use super::*;
use crate::storage::log::SyncPolicy;

fn write(db: &mut Database, collection: &str, pipeline: &str) -> Result<usize, Error> {
    let pipeline = Pipeline::parse(Some(&parse(pipeline)))?;
    let output = pipeline.output().expect("the pipeline has no $out or $merge");
    db.ensure_collection(output.collection());
    output.write(db, collect(db, collection, &pipeline)?)
}

fn written_fails(db: &mut Database, collection: &str, pipeline: &str, needle: &str) {
    match write(db, collection, pipeline) {
        Err(e) => assert!(e.message().contains(needle), "{}: {} does not say {}", pipeline, e, needle),
        Ok(count) => panic!("{} should fail, wrote {}", pipeline, count),
    }
}

fn stored(db: &Database, collection: &str) -> Vec<String> {
    aggregate(db, collection, r#"[{"$sort": {"_id": 1}}]"#)
        .unwrap()
        .iter()
        .map(crate::document::json::to_json)
        .collect()
}

fn temp_log(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("ferrite_agg_{}_{}.log", std::process::id(), name));
    let _ = fs::remove_file(&path);
    path
}

#[test]
fn out_writes_the_result_and_replaces_what_was_there() {
    let mut db = people();
    let pipeline =
        r#"[{"$match": {"city": "oslo"}}, {"$project": {"_id": 0, "name": 1}}, {"$out": "copy"}]"#;
    assert_eq!(write(&mut db, "people", pipeline).unwrap(), 2);
    let names = names_in(&db, "copy");
    assert_eq!(names, ["ann", "cyd"]);

    let kiev = r#"[{"$match": {"city": "kiev"}}, {"$out": "copy"}]"#;
    assert_eq!(write(&mut db, "people", kiev).unwrap(), 1);
    assert_eq!(stored(&db, "copy"), stored(&db, "people").into_iter().filter(|doc| doc.contains("kiev")).collect::<Vec<_>>());

    let nothing = r#"[{"$match": {"city": "nowhere"}}, {"$out": "copy"}]"#;
    assert_eq!(write(&mut db, "people", nothing).unwrap(), 0);
    assert!(stored(&db, "copy").is_empty());
}

fn names_in(db: &Database, collection: &str) -> Vec<String> {
    let found = aggregate(db, collection, r#"[{"$sort": {"name": 1}}]"#).unwrap();
    found
        .iter()
        .map(|doc| {
            match doc {
                Value::Document(doc) => doc.text_field("name").unwrap(),
                _ => panic!("not a document"),
            }
        })
        .collect()
}

#[test]
fn out_can_write_to_the_collection_it_reads() {
    let mut db = people();
    assert_eq!(write(&mut db, "people", r#"[{"$match": {"city": "oslo"}}, {"$out": "people"}]"#).unwrap(), 2);
    assert_eq!(names_in(&db, "people"), ["ann", "cyd"]);
}

#[test]
fn out_keeps_the_indexes_and_a_clash_on_a_unique_one_changes_nothing() {
    let mut db = people();
    db.ensure_collection("copy");
    db.create_index_in("copy", &[String::from("name")], true).unwrap();
    assert_eq!(write(&mut db, "people", r#"[{"$out": "copy"}]"#).unwrap(), 5);
    assert_eq!(db.list_indexes("copy"), [(vec![String::from("name")], true)]);

    let clash = r#"[{"$match": {"city": "oslo"}}, {"$project": {"_id": 0, "name": "same"}}, {"$out": "copy"}]"#;
    written_fails(&mut db, "people", clash, "$out: ");
    assert_eq!(names_in(&db, "copy"), ["ann", "bob", "cyd", "dee", "eve"]);
}

#[test]
fn out_makes_ids_for_documents_without_and_refuses_ids_that_are_not_object_ids() {
    let mut db = people();
    let without = r#"[{"$project": {"_id": 0, "name": 1}}, {"$out": "plain"}]"#;
    assert_eq!(write(&mut db, "people", without).unwrap(), 5);
    assert_eq!(names_in(&db, "plain").len(), 5);

    let grouped = r#"[{"$group": {"_id": "$city", "n": {"$sum": 1}}}, {"$out": "cities"}]"#;
    written_fails(&mut db, "people", grouped, "$out: _id must be an ObjectId");
    let fixed = r#"[{"$group": {"_id": "$city", "n": {"$sum": 1}}}, {"$unset": "_id"}, {"$out": "cities"}]"#;
    assert_eq!(write(&mut db, "people", fixed).unwrap(), 3);
}

#[test]
fn out_and_merge_are_checked_when_the_pipeline_is_read() {
    let parse_error = |pipeline: &str| {
        Pipeline::parse(Some(&parse(pipeline))).err().map(|e| e.message().to_string())
    };
    for pipeline in [
        r#"[{"$out": "x"}, {"$limit": 1}]"#,
        r#"[{"$merge": "x"}, {"$limit": 1}]"#,
        r#"[{"$out": "x"}, {"$out": "y"}]"#,
    ] {
        let message = parse_error(pipeline).unwrap();
        assert!(message.contains("must be the last stage"), "{}", message);
    }
    for pipeline in [
        r#"[{"$out": 1}]"#,
        r#"[{"$out": ""}]"#,
        r#"[{"$out": {"db": "x"}}]"#,
        r#"[{"$out": {"coll": "x"}}]"#,
        r#"[{"$out": {"db": "x", "coll": "y", "more": 1}}]"#,
        r#"[{"$out": {"db": "admin", "coll": "y"}}]"#,
        r#"[{"$out": {"db": "a b", "coll": "y"}}]"#,
        r#"[{"$merge": 1}]"#,
        r#"[{"$merge": {}}]"#,
        r#"[{"$merge": {"into": "x", "whenMatched": "nope"}}]"#,
        r#"[{"$merge": {"into": "x", "whenMatched": 1}}]"#,
        r#"[{"$merge": {"into": "x", "whenMatched": [{"$set": {"a": 1}}]}}]"#,
        r#"[{"$merge": {"into": "x", "whenNotMatched": "nope"}}]"#,
        r#"[{"$merge": {"into": "x", "on": 1}}]"#,
        r#"[{"$merge": {"into": "x", "on": []}}]"#,
        r#"[{"$merge": {"into": "x", "on": ["a", "a"]}}]"#,
        r#"[{"$merge": {"into": "x", "on": "$a"}}]"#,
        r#"[{"$merge": {"into": "x", "let": {"a": 1}}}]"#,
        r#"[{"$merge": {"into": "x", "other": 1}}]"#,
    ] {
        assert!(parse_error(pipeline).is_some(), "{} should not parse", pipeline);
    }
    let pipeline = Pipeline::parse(Some(&parse(r#"[{"$out": {"db": "other", "coll": "x"}}]"#))).unwrap();
    let output = pipeline.output().unwrap();
    assert_eq!((output.database(), output.collection()), (Some("other"), "x"));
    let pipeline = Pipeline::parse(Some(&parse(r#"[{"$merge": {"into": {"db": "d", "coll": "c"}}}]"#))).unwrap();
    assert_eq!(pipeline.output().unwrap().database(), Some("d"));
    assert_eq!(pipeline.output().unwrap().name(), "$merge");
}

#[test]
fn merge_adds_documents_and_merges_into_those_with_the_same_id() {
    let mut db = people();
    let first = r#"[{"$project": {"name": 1, "age": 1}}, {"$merge": "totals"}]"#;
    assert_eq!(write(&mut db, "people", first).unwrap(), 5);
    assert_eq!(stored(&db, "totals").len(), 5);

    let second = r#"[{"$project": {"age": {"$add": ["$age", 1]}, "extra": {"$literal": true}}}, {"$merge": "totals"}]"#;
    assert_eq!(write(&mut db, "people", second).unwrap(), 5);
    let found = aggregate(&db, "totals", r#"[{"$match": {"name": "ann"}}, {"$project": {"_id": 0}}]"#).unwrap();
    assert!(Value::Array(found) == parse(r#"[{"name":"ann","age":31,"extra":true}]"#));
    assert_eq!(stored(&db, "totals").len(), 5);
}

#[test]
fn merge_replace_keep_existing_and_fail() {
    let mut db = people();
    write(&mut db, "people", r#"[{"$project": {"name": 1, "age": 1}}, {"$merge": "t"}]"#).unwrap();
    let before = stored(&db, "t");

    let keep = r#"[{"$project": {"age": {"$literal": 99}}}, {"$merge": {"into": "t", "whenMatched": "keepExisting"}}]"#;
    assert_eq!(write(&mut db, "people", keep).unwrap(), 0);
    assert_eq!(stored(&db, "t"), before);

    let replace = r#"[{"$project": {"age": {"$literal": 99}}}, {"$merge": {"into": "t", "whenMatched": "replace"}}]"#;
    assert_eq!(write(&mut db, "people", replace).unwrap(), 5);
    let found = aggregate(&db, "t", r#"[{"$match": {"name": {"$exists": true}}}]"#).unwrap();
    assert!(found.is_empty());
    assert_eq!(aggregate(&db, "t", r#"[{"$match": {"age": 99}}, {"$count": "n"}]"#).unwrap().len(), 1);

    let fail = r#"[{"$merge": {"into": "t", "whenMatched": "fail"}}]"#;
    let error = write(&mut db, "people", fail).err().unwrap();
    assert_eq!(error.code(), "duplicate_key");
}

#[test]
fn a_merge_that_fails_part_way_changes_nothing() {
    let mut db = people();
    let one = r#"[{"$match": {"name": "bob"}}, {"$project": {"name": 1}}, {"$merge": "t"}]"#;
    write(&mut db, "people", one).unwrap();
    let before = stored(&db, "t");

    let all = r#"[{"$sort": {"name": 1}}, {"$project": {"age": 1}}, {"$merge": {"into": "t", "whenMatched": "fail"}}]"#;
    assert!(write(&mut db, "people", all).is_err());
    assert_eq!(stored(&db, "t"), before);

    let strict = r#"[{"$sort": {"name": 1}}, {"$project": {"age": 1}}, {"$merge": {"into": "t", "whenNotMatched": "fail"}}]"#;
    written_fails(&mut db, "people", strict, "no document in the target matches");
    assert_eq!(stored(&db, "t"), before);
}

#[test]
fn merge_can_discard_what_has_no_match() {
    let mut db = people();
    let one = r#"[{"$match": {"name": "bob"}}, {"$project": {"name": 1}}, {"$merge": "t"}]"#;
    write(&mut db, "people", one).unwrap();
    let only = r#"[{"$project": {"age": 1}}, {"$merge": {"into": "t", "whenNotMatched": "discard"}}]"#;
    assert_eq!(write(&mut db, "people", only).unwrap(), 1);
    let found = aggregate(&db, "t", r#"[{"$project": {"_id": 0}}]"#).unwrap();
    assert!(Value::Array(found) == parse(r#"[{"name":"bob","age":25}]"#));
}

#[test]
fn merge_on_other_fields_needs_a_unique_index_and_keeps_the_id_it_finds() {
    let mut db = people();
    let by_name = r#"[{"$project": {"_id": 0, "name": 1, "age": 1}}, {"$merge": {"into": "t", "on": "name"}}]"#;
    db.ensure_collection("t");
    written_fails(&mut db, "people", by_name, "on needs a unique index on name");

    db.create_index_in("t", &[String::from("name")], true).unwrap();
    let old = Document::from_pairs(vec![("name", Value::String(String::from("ann"))), ("old", Value::Int(1))]);
    let old_id = db.insert_in("t", old).unwrap();
    assert_eq!(write(&mut db, "people", by_name).unwrap(), 5);
    assert_eq!(stored(&db, "t").len(), 5);
    let ann = db.get("t", &old_id).unwrap();
    assert!(matches!(ann.fields.get("age"), Some(Value::Int(30))));
    assert!(matches!(ann.fields.get("old"), Some(Value::Int(1))));

    let replaced = r#"[{"$project": {"_id": 0, "name": 1}}, {"$merge": {"into": "t", "on": ["name"], "whenMatched": "replace"}}]"#;
    assert_eq!(write(&mut db, "people", replaced).unwrap(), 5);
    let ann = db.get("t", &old_id).unwrap();
    assert!(ann.fields.get("old").is_none() && ann.fields.get("age").is_none());
}

#[test]
fn merge_on_a_field_compares_a_stored_regex_by_equality_and_not_as_a_pattern() {
    let mut db = Database::new();
    let keyed = |value: Value, note: i64| {
        Document::from_pairs(vec![("k", value), ("note", Value::Int(note))])
    };
    let regex = || Value::regex("^ab", "").unwrap();
    db.ensure_collection("src");
    db.ensure_collection("t");
    db.create_index_in("t", &[String::from("k")], true).unwrap();
    db.insert_in("src", keyed(regex(), 1)).unwrap();
    db.insert_in("t", keyed(Value::String(String::from("abc")), 2)).unwrap();
    let merge = r#"[{"$project": {"_id": 0, "k": 1, "note": 1}}, {"$merge": {"into": "t", "on": "k"}}]"#;

    // a regex stored in the source is not a pattern for the strings of the target
    assert_eq!(write(&mut db, "src", merge).unwrap(), 1);
    assert_eq!(stored(&db, "t").len(), 2);
    // and the same regex found again is the same document
    assert_eq!(write(&mut db, "src", merge).unwrap(), 1);
    assert_eq!(stored(&db, "t").len(), 2);
    let by_k = Document::from_pairs(vec![("k", Value::String(String::from("abc")))]);
    let abc = db.find("t", &by_k, &FindOptions::default()).unwrap();
    assert!(matches!(abc[0].fields.get("note"), Some(Value::Int(2))));
}

#[test]
fn merge_on_two_fields_uses_a_compound_unique_index() {
    let mut db = people();
    db.ensure_collection("t");
    db.create_index_in("t", &[String::from("city"), String::from("age")], true).unwrap();
    let pipeline = r#"[{"$sort": {"name": 1}}, {"$project": {"_id": 0, "city": 1, "age": 1, "name": 1}}, {"$merge": {"into": "t", "on": ["age", "city"]}}]"#;
    assert_eq!(write(&mut db, "people", pipeline).unwrap(), 5);
    assert_eq!(stored(&db, "t").len(), 4);
}

#[test]
fn merge_on_fields_the_documents_lack_or_an_id_it_would_change_is_an_error() {
    let mut db = people();
    db.ensure_collection("t");
    db.create_index_in("t", &[String::from("score")], true).unwrap();
    let by_score = r#"[{"$project": {"_id": 0, "score": 1}}, {"$merge": {"into": "t", "on": "score"}}]"#;
    written_fails(&mut db, "people", by_score, "score must be in every document, and not null or an array");
    assert!(stored(&db, "t").is_empty());

    db.ensure_collection("u");
    db.create_index_in("u", &[String::from("name")], true).unwrap();
    let ann = Document::from_pairs(vec![("name", Value::String(String::from("ann")))]);
    db.insert_in("u", ann).unwrap();
    let moved = r#"[{"$project": {"name": 1}}, {"$merge": {"into": "u", "on": "name"}}]"#;
    written_fails(&mut db, "people", moved, "can't be changed");

    let no_id = r#"[{"$project": {"_id": 0, "name": 1}}, {"$merge": "u"}]"#;
    written_fails(&mut db, "people", no_id, "on _id needs an _id");
}

#[test]
fn documents_that_the_log_could_not_read_back_are_refused() {
    let mut db = people();
    let path = vec!["a"; 99].join(".");
    let deeper = format!(
        r#"[{{"$limit": 1}}, {{"$set": {{"{}": 1}}}}, {{"$replaceWith": {{"w": "$$ROOT"}}}}, {{"$out": "deep"}}]"#,
        path
    );
    written_fails(&mut db, "people", &deeper, "nested more than");
    let fits = format!(r#"[{{"$limit": 1}}, {{"$set": {{"{}": 1}}}}, {{"$out": "deep"}}]"#, path);
    assert_eq!(write(&mut db, "people", &fits).unwrap(), 1);
    let named = r#"[{"$limit": 1}, {"$set": {"x": {"$literal": {"$a": 1}}}}, {"$out": "named"}]"#;
    assert!(write(&mut db, "people", named).is_err());
}

#[test]
fn a_full_server_refuses_to_write() {
    let mut db = people();
    db.full_flag().store(true, std::sync::atomic::Ordering::Relaxed);
    let error = write(&mut db, "people", r#"[{"$out": "x"}]"#).err().unwrap();
    assert_eq!(error.code(), "limit");
    let error = write(&mut db, "people", r#"[{"$merge": "x"}]"#).err().unwrap();
    assert_eq!(error.code(), "limit");
}

#[test]
fn what_out_and_merge_wrote_is_there_after_a_restart_and_a_compaction() {
    let path = temp_log("restart");
    let (copy, totals) = {
        let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
        for text in [r#"{"name":"ann","age":30}"#, r#"{"name":"bob","age":25}"#, r#"{"name":"cyd","age":35}"#] {
            let Value::Document(doc) = parse(text) else { panic!("not a document") };
            db.insert("people", doc).unwrap();
        }
        db.ensure_collection("copy");
        db.create_index_in("copy", &[String::from("name")], true).unwrap();
        for old in ["x", "y", "z", "w"] {
            let doc = Document::from_pairs(vec![("name", Value::String(old.to_string()))]);
            db.insert_in("copy", doc).unwrap();
        }
        assert_eq!(write(&mut db, "people", r#"[{"$match": {"age": {"$gte": 30}}}, {"$out": "copy"}]"#).unwrap(), 2);
        assert_eq!(write(&mut db, "people", r#"[{"$project": {"name": 1}}, {"$merge": "totals"}]"#).unwrap(), 3);
        let more = r#"[{"$project": {"age": 1, "seen": {"$literal": 1}}}, {"$merge": {"into": "totals", "whenNotMatched": "discard"}}]"#;
        assert_eq!(write(&mut db, "people", more).unwrap(), 3);
        let one = r#"[{"$match": {"name": "bob"}}, {"$project": {"name": 1, "age": 1}}, {"$merge": {"into": "totals", "whenMatched": "replace"}}]"#;
        assert_eq!(write(&mut db, "people", one).unwrap(), 1);
        (stored(&db, "copy"), stored(&db, "totals"))
    };

    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(stored(&db, "copy"), copy);
    assert_eq!(stored(&db, "totals"), totals);
    assert_eq!(copy.len(), 2);
    assert_eq!(db.list_indexes("copy"), [(vec![String::from("name")], true)]);
    db.compact().unwrap();
    drop(db);

    let db = Database::open(&path, SyncPolicy::Always).unwrap();
    assert_eq!(stored(&db, "copy"), copy);
    assert_eq!(stored(&db, "totals"), totals);
    fs::remove_file(&path).unwrap();
}

#[test]
fn an_out_that_changes_nothing_writes_nothing_to_the_log() {
    let path = temp_log("quiet");
    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    let before = db.log_len();
    assert_eq!(write(&mut db, "nothing", r#"[{"$out": "empty"}]"#).unwrap(), 0);
    assert_eq!(write(&mut db, "nothing", r#"[{"$merge": "empty"}]"#).unwrap(), 0);
    assert_eq!(db.log_len(), before);
    drop(db);
    fs::remove_file(&path).unwrap();
}
