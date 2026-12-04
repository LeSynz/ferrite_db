use std::borrow::Cow;
use std::sync::Arc;
use std::thread;

use super::*;
use crate::document::json::from_json;
use crate::document::object_id::ObjectId;

fn parse(text: &str) -> Value {
    from_json(text).unwrap()
}

fn id(n: u8) -> String {
    format!(r#"{{"$oid":"{:024x}"}}"#, n)
}

fn seed(db: &mut Database, collection: &str, docs: &[&str]) {
    for (i, text) in docs.iter().enumerate() {
        let Value::Document(mut doc) = parse(text) else { panic!("not a document: {}", text) };
        let mut bytes = [0u8; 12];
        bytes[10..].copy_from_slice(&((i as u16) + 1).to_be_bytes());
        doc.fields.insert("_id", Value::ObjectId(ObjectId::from_bytes(bytes)));
        db.insert(collection, doc).unwrap();
    }
}

fn people() -> Database {
    let mut db = Database::new();
    seed(
        &mut db,
        "people",
        &[
            r#"{"name":"ann","age":30,"city":"oslo","tags":["a","b"],"score":10}"#,
            r#"{"name":"bob","age":25,"city":"rome","tags":["b"],"score":20.5}"#,
            r#"{"name":"cyd","age":35,"city":"oslo","tags":[],"score":null}"#,
            r#"{"name":"dee","age":25,"city":"rome"}"#,
            r#"{"name":"eve","age":40,"city":"kiev","tags":["c","a","b"],"score":5}"#,
        ]
    );
    db
}

fn aggregate(db: &Database, collection: &str, pipeline: &str) -> Result<Vec<Value>, Error> {
    let pipeline = Pipeline::parse(Some(&parse(pipeline)))?;
    run(db, collection, &pipeline, |docs| {
        docs.map(|doc| doc.map(|doc| Value::Document(doc.into_owned()))).collect::<
            Result<Vec<_>, _>
        >()
    })?
}

fn gives(db: &Database, collection: &str, pipeline: &str, expected: &str) {
    let found = aggregate(db, collection, pipeline).unwrap_or_else(|e|
        panic!("{}: {}", pipeline, e)
    );
    let Value::Array(expected) = parse(expected) else { panic!("expected a list") };
    let show = |docs: &[Value]| docs.iter().map(crate::document::json::to_json).collect::<Vec<_>>();
    assert_eq!(show(&found), show(&expected), "{}", pipeline);
    assert!(
        found == expected,
        "{} gave other types of numbers than {:?}",
        pipeline,
        show(&expected)
    );
}

fn fails(db: &Database, collection: &str, pipeline: &str, needle: &str) {
    match aggregate(db, collection, pipeline) {
        Err(e) =>
            assert!(e.message().contains(needle), "{}: {} does not say {}", pipeline, e, needle),
        Ok(found) => panic!("{} should fail, gave {} documents", pipeline, found.len()),
    }
}

fn names(db: &Database, pipeline: &str) -> Vec<String> {
    let found = aggregate(db, "people", pipeline).unwrap();
    found
        .iter()
        .map(|doc| {
            match doc {
                Value::Document(doc) => doc.text_field("name").unwrap_or_default(),
                _ => String::new(),
            }
        })
        .collect()
}

#[test]
fn an_empty_pipeline_gives_every_document() {
    let db = people();
    assert_eq!(aggregate(&db, "people", "[]").unwrap().len(), 5);
    assert!(aggregate(&Database::new(), "people", "[]").unwrap().is_empty());
    assert!(
        aggregate(&db, "nothing", r#"[{"$match": {}}, {"$sort": {"a": 1}}]"#).unwrap().is_empty()
    );
}

#[test]
fn a_bad_pipeline_is_an_error_that_names_the_stage() {
    let db = people();
    let bad_request = |text: &str|
        Pipeline::parse(Some(&parse(text)))
            .err()
            .map(|e| e.code());
    assert_eq!(bad_request("5"), Some("bad_request"));
    assert_eq!(bad_request(r#"["$match"]"#), Some("bad_request"));
    assert_eq!(bad_request(r#"[{}]"#), Some("bad_request"));
    assert_eq!(bad_request(r#"[{"$match": {}, "$limit": 1}]"#), Some("bad_request"));
    assert_eq!(
        Pipeline::parse(None)
            .err()
            .map(|e| e.code()),
        Some("bad_request")
    );

    fails(&db, "people", r#"[{"$nope": 1}]"#, "$nope is not a supported pipeline stage");
    fails(&db, "people", r#"[{"$collStats": {}}]"#, "$collStats is not a supported");
    fails(&db, "people", r#"[{"$match": 5}]"#, "$match: ");
    fails(&db, "people", r#"[{"$match": {"$bad": 1}}]"#, "$match: unknown operator");
    fails(&db, "people", r#"[{"$project": 5}]"#, "$project: ");
    fails(&db, "people", r#"[{"$group": 5}]"#, "$group: ");
    fails(&db, "people", r#"[{"$sort": 5}]"#, "$sort: ");
    fails(&db, "people", r#"[{"$unwind": 5}]"#, "$unwind: ");
    fails(&db, "people", r#"[{"$lookup": 5}]"#, "$lookup: ");
    fails(
        &db,
        "people",
        r#"[{"$addFields": {"a": {"$nope": 1}}}]"#,
        "$addFields: unknown expression operator $nope"
    );
}

#[test]
fn at_most_a_hundred_stages() {
    let stage = r#"{"$skip": 0}"#;
    let pipeline = |n: usize| format!("[{}]", vec![stage; n].join(","));
    assert!(Pipeline::parse(Some(&parse(&pipeline(100)))).is_ok());
    let error = Pipeline::parse(Some(&parse(&pipeline(101))))
        .err()
        .unwrap();
    assert_eq!(error.code(), "limit");
    assert!(aggregate(&people(), "people", &pipeline(100)).is_ok());
}

#[test]
fn match_filters_like_find() {
    let db = people();
    let mut found = names(&db, r#"[{"$match": {"age": {"$gte": 30}}}]"#);
    found.sort();
    assert_eq!(found, ["ann", "cyd", "eve"]);
    assert_eq!(names(&db, r#"[{"$match": {"tags": "c"}}]"#), ["eve"]);
    assert_eq!(names(&db, r#"[{"$match": {"city": "oslo", "age": 35}}]"#), ["cyd"]);
    assert_eq!(
        names(
            &db,
            r#"[{"$match": {"$or": [{"name": "ann"}, {"name": "dee"}]}}, {"$sort": {"name": -1}}]"#
        ),
        ["dee", "ann"]
    );
    assert!(names(&db, r#"[{"$match": {"age": 99}}]"#).is_empty());
    assert_eq!(names(&db, r#"[{"$match": {}}]"#).len(), 5);
}

#[test]
fn a_match_after_other_stages_runs_on_what_they_made() {
    let db = people();
    let pipeline =
        r#"[
        {"$addFields": {"decade": {"$multiply": [{"$round": [{"$divide": ["$age", 10]}, 0]}, 10]}}},
        {"$match": {"decade": {"$gte": 40}}},
        {"$sort": {"name": 1}},
        {"$project": {"name": 1, "decade": 1, "_id": 0}}
    ]"#;
    gives(
        &db,
        "people",
        pipeline,
        r#"[{"name":"cyd","decade":40.0},{"name":"eve","decade":40.0}]"#
    );
    let pipeline =
        r#"[{"$project": {"name": 1, "_id": 0}}, {"$match": {"name": {"$regex": "^[ab]"}}}, {"$sort": {"name": 1}}]"#;
    gives(&db, "people", pipeline, r#"[{"name":"ann"},{"name":"bob"}]"#);
    fails(&db, "people", r#"[{"$limit": 1}, {"$match": {"$bad": 1}}]"#, "$match: unknown operator");
}

#[test]
fn a_leading_match_uses_the_index_and_gives_the_same_answer() {
    let mut db = Database::new();
    let docs: Vec<String> = (0..300)
        .map(|i| format!(r#"{{"k":{},"g":{}}}"#, i % 50, i % 7))
        .collect();
    let docs: Vec<&str> = docs.iter().map(String::as_str).collect();
    seed(&mut db, "c", &docs);
    let pipeline =
        r#"[{"$match": {"k": {"$gte": 10, "$lt": 13}}}, {"$group": {"_id": "$k", "n": {"$sum": 1}, "g": {"$sum": "$g"}}}, {"$sort": {"_id": 1}}]"#;
    let scanned = aggregate(&db, "c", pipeline).unwrap();
    db.create_index("c", "k").unwrap();
    let indexed = aggregate(&db, "c", pipeline).unwrap();
    assert_eq!(scanned.len(), 3);
    assert!(scanned == indexed);

    let limited =
        r#"[{"$match": {"k": 3}}, {"$sort": {"_id": -1}}, {"$limit": 2}, {"$project": {"_id": 0, "k": 1}}]"#;
    gives(&db, "c", limited, r#"[{"k":3},{"k":3}]"#);
}

#[test]
fn project_includes_excludes_and_computes() {
    let db = people();
    let run = |spec: &str| {
        format!(r#"[{{"$match": {{"name": "ann"}}}}, {{"$project": {}}}]"#, spec)
    };
    gives(
        &db,
        "people",
        &run(r#"{"name": 1, "age": 1}"#),
        &format!(r#"[{{"name":"ann","age":30,"_id":{}}}]"#, id(1))
    );
    gives(&db, "people", &run(r#"{"name": 1, "_id": 0}"#), r#"[{"name":"ann"}]"#);
    gives(
        &db,
        "people",
        &run(r#"{"tags": 0, "score": 0, "_id": 0, "city": 0}"#),
        r#"[{"name":"ann","age":30}]"#
    );
    gives(
        &db,
        "people",
        &run(r#"{"_id": 0, "who": "$name", "next": {"$add": ["$age", 1]}}"#),
        r#"[{"who":"ann","next":31}]"#
    );
    gives(
        &db,
        "people",
        &run(r#"{"_id": 0, "name": 1, "t": {"$size": "$tags"}}"#),
        r#"[{"name":"ann","t":2}]"#
    );
    gives(
        &db,
        "people",
        &run(r#"{"x": {"$literal": 1}}"#),
        &format!(r#"[{{"_id":{},"x":1}}]"#, id(1))
    );
    gives(
        &db,
        "people",
        &run(r#"{"_id": 0, "a.b": "$age", "c": {"d": "$name"}}"#),
        r#"[{"a":{"b":30},"c":{"d":"ann"}}]"#
    );
    gives(
        &db,
        "people",
        &run(r#"{"_id": 0, "name": 1, "x": "constant"}"#),
        r#"[{"name":"ann","x":"constant"}]"#
    );
}

#[test]
fn project_leaves_out_what_is_missing() {
    let db = people();
    let pipeline =
        r#"[{"$match": {"name": "dee"}}, {"$project": {"_id": 0, "name": 1, "t": "$tags", "s": {"$ifNull": ["$score", "none"]}, "up": {"$arrayElemAt": ["$tags", 0]}}}]"#;
    gives(&db, "people", pipeline, r#"[{"name":"dee","s":"none","up":null}]"#);
}

#[test]
fn what_one_expression_builds_has_a_size_limit() {
    let mut db = Database::new();
    seed(&mut db, "c", &[&format!(r#"{{"s":"{}"}}"#, "x".repeat(1 << 20))]);
    let refs = |n: usize| vec![r#""$s""#; n].join(",");
    let pipeline = |expr: String|
        format!(r#"[{{"$project": {{"x": {}}}}}, {{"$count": "n"}}]"#, expr);
    gives(&db, "c", &pipeline(format!(r#"{{"$concat": [{}]}}"#, refs(10))), r#"[{"n":1}]"#);
    for expr in [
        format!(r#"{{"$concat": [{}]}}"#, refs(20)),
        format!("[{}]", refs(20)),
        format!(r#"{{"a": [{}]}}"#, refs(20)),
    ] {
        fails(&db, "c", &pipeline(expr.clone()), "$project: a value would be bigger than 16 MiB");
    }
    let many: Vec<String> = (0..20).map(|i| format!(r#""f{}": "$s""#, i)).collect();
    let pipeline = format!(r#"[{{"$addFields": {{{}}}}}]"#, many.join(","));
    fails(&db, "c", &pipeline, "$addFields: a value would be bigger than 16 MiB");
    let pipeline = format!(r#"[{{"$project": {{{}}}}}]"#, many.join(","));
    fails(&db, "c", &pipeline, "$project: a value would be bigger than 16 MiB");
}

#[test]
fn project_refuses_mixed_specs() {
    let db = people();
    fails(&db, "people", r#"[{"$project": {"a": 1, "b": 0}}]"#, "$project: ");
    fails(
        &db,
        "people",
        r#"[{"$project": {"a": 0, "b": "$x"}}]"#,
        "$project: $project can't leave fields out and compute"
    );
    fails(&db, "people", r#"[{"$project": {"a..b": "$x"}}]"#, "$project: ");
    fails(
        &db,
        "people",
        r#"[{"$project": {"a": {"$nope": 1}}}]"#,
        "$project: unknown expression operator"
    );
    fails(
        &db,
        "people",
        r#"[{"$project": {"x": {"$divide": [1, 0]}}}]"#,
        "$project: $divide can't divide by zero"
    );
}

#[test]
fn project_with_only_exclusions_keeps_the_rest() {
    let db = people();
    let pipeline =
        r#"[{"$match": {"name": "bob"}}, {"$project": {"_id": 0, "tags": 0, "score": 0}}]"#;
    gives(&db, "people", pipeline, r#"[{"name":"bob","age":25,"city":"rome"}]"#);
    fails(
        &db,
        "people",
        r#"[{"$project": {"_id": 0, "name": 1, "age": true, "city": false}}]"#,
        "$project: "
    );
}

#[test]
fn add_fields_and_set() {
    let db = people();
    let one = |stage: &str, spec: &str|
        format!(
            r#"[{{"$match": {{"name": "ann"}}}}, {{"{}": {}}}, {{"$unset": ["_id", "tags", "score", "city"]}}]"#,
            stage,
            spec
        );
    gives(
        &db,
        "people",
        &one("$addFields", r#"{"older": {"$add": ["$age", 5]}}"#),
        r#"[{"name":"ann","age":30,"older":35}]"#
    );
    gives(
        &db,
        "people",
        &one("$set", r#"{"older": {"$add": ["$age", 5]}}"#),
        r#"[{"name":"ann","age":30,"older":35}]"#
    );
    gives(
        &db,
        "people",
        &one("$set", r#"{"age": {"$multiply": ["$age", 2]}}"#),
        r#"[{"name":"ann","age":60}]"#
    );
    gives(
        &db,
        "people",
        &one("$set", r#"{"a.b.c": "$name"}"#),
        r#"[{"name":"ann","age":30,"a":{"b":{"c":"ann"}}}]"#
    );
    gives(
        &db,
        "people",
        &one("$set", r#"{"name": "$age", "age": "$name"}"#),
        r#"[{"name":30,"age":"ann"}]"#
    );
    gives(&db, "people", &one("$set", r#"{"x": "$missing"}"#), r#"[{"name":"ann","age":30}]"#);
    gives(&db, "people", &one("$set", r#"{"age": "$missing"}"#), r#"[{"name":"ann","age":30}]"#);
    gives(
        &db,
        "people",
        &one("$set", r#"{"n": {"$size": "$$ROOT.tags"}}"#),
        r#"[{"name":"ann","age":30,"n":2}]"#
    );
    gives(&db, "people", &one("$set", "{}"), r#"[{"name":"ann","age":30}]"#);
    fails(&db, "people", &one("$addFields", r#"{"name.x": 1}"#), "$addFields: ");
    fails(&db, "people", &one("$addFields", r#"{"$bad": 1}"#), "$addFields: ");
    fails(&db, "people", &one("$addFields", r#"{"": 1}"#), "$addFields: ");
    fails(&db, "people", &one("$addFields", "5"), "$addFields takes a document");
    fails(
        &db,
        "people",
        &one("$addFields", r#"{"x": {"$divide": [1, 0]}}"#),
        "$addFields: $divide"
    );
    fails(&db, "people", &one("$set", "5"), "$set: ");
}

#[test]
fn unset_removes_paths() {
    let db = people();
    let one = |spec: &str|
        format!(r#"[{{"$match": {{"name": "ann"}}}}, {{"$set": {{"a": {{"b": 1, "c": 2}}}}}}, {{"$unset": {}}}, {{"$unset": ["_id", "tags", "score", "city"]}}]"#, spec);
    gives(&db, "people", &one(r#""age""#), r#"[{"name":"ann","a":{"b":1,"c":2}}]"#);
    gives(&db, "people", &one(r#"["age", "name"]"#), r#"[{"a":{"b":1,"c":2}}]"#);
    gives(&db, "people", &one(r#""a.b""#), r#"[{"name":"ann","age":30,"a":{"c":2}}]"#);
    gives(
        &db,
        "people",
        &one(r#""nothing.here""#),
        r#"[{"name":"ann","age":30,"a":{"b":1,"c":2}}]"#
    );
    fails(&db, "people", &one("[]"), "$unset: ");
    fails(&db, "people", &one("5"), "$unset: ");
    fails(&db, "people", &one("[1]"), "$unset: ");
    fails(&db, "people", &one(r#""$bad""#), "$unset: ");
    fails(&db, "people", &one(r#""a..b""#), "$unset: ");
}

#[test]
fn sort_orders_like_find() {
    let db = people();
    assert_eq!(names(&db, r#"[{"$sort": {"age": 1}}]"#), ["bob", "dee", "ann", "cyd", "eve"]);
    assert_eq!(names(&db, r#"[{"$sort": {"age": -1}}]"#), ["eve", "cyd", "ann", "bob", "dee"]);
    assert_eq!(names(&db, r#"[{"$sort": [["age", 1], ["name", -1]]}]"#), [
        "dee",
        "bob",
        "ann",
        "cyd",
        "eve",
    ]);
    assert_eq!(names(&db, r#"[{"$sort": [["city", 1], ["age", -1]]}]"#), [
        "eve",
        "cyd",
        "ann",
        "bob",
        "dee",
    ]);
    assert_eq!(names(&db, r#"[{"$sort": {"score": 1}}]"#), ["cyd", "dee", "eve", "ann", "bob"]);
    assert_eq!(names(&db, r#"[{"$sort": {"score": -1}}]"#), ["bob", "ann", "eve", "cyd", "dee"]);
    assert_eq!(names(&db, r#"[{"$sort": {"tags": 1}}]"#), ["cyd", "dee", "ann", "eve", "bob"]);
    assert_eq!(names(&db, r#"[{"$sort": {"tags": -1}}]"#), ["eve", "ann", "bob", "dee", "cyd"]);
}

#[test]
fn sort_after_other_stages_gives_the_same_order() {
    let db = people();
    let after = |sort: &str|
        names(
            &db,
            &format!(r#"[{{"$project": {{"name": 1, "age": 1, "score": 1, "tags": 1}}}}, {{"$sort": {}}}]"#, sort)
        );
    for sort in [
        r#"[["age", 1], ["_id", 1]]"#,
        r#"[["age", -1], ["_id", 1]]"#,
        r#"[["score", -1], ["_id", 1]]"#,
        r#"[["tags", 1], ["_id", 1]]"#,
        r#"[["age", 1], ["name", -1]]"#,
    ] {
        assert_eq!(after(sort), names(&db, &format!(r#"[{{"$sort": {}}}]"#, sort)), "{}", sort);
    }
    assert_eq!(
        names(
            &db,
            r#"[{"$addFields": {"k": {"$subtract": [100, "$age"]}}}, {"$sort": [["k", 1], ["name", 1]]}]"#
        ),
        ["eve", "cyd", "ann", "bob", "dee"]
    );
    assert_eq!(names(&db, r#"[{"$sort": {"city": 1}}, {"$sort": {"age": 1}}]"#), [
        "bob",
        "dee",
        "ann",
        "cyd",
        "eve",
    ]);
}

#[test]
fn sort_with_a_limit_and_skip() {
    let db = people();
    assert_eq!(names(&db, r#"[{"$sort": {"age": 1}}, {"$limit": 2}]"#), ["bob", "dee"]);
    assert_eq!(names(&db, r#"[{"$sort": {"age": -1}}, {"$skip": 1}, {"$limit": 2}]"#), [
        "cyd",
        "ann",
    ]);
    assert_eq!(
        names(
            &db,
            r#"[{"$project": {"name": 1, "age": 1}}, {"$sort": {"age": -1}}, {"$skip": 1}, {"$limit": 2}]"#
        ),
        ["cyd", "ann"]
    );
    assert_eq!(
        names(
            &db,
            r#"[{"$project": {"name": 1, "age": 1}}, {"$sort": {"age": 1}}, {"$limit": 100}]"#
        ).len(),
        5
    );
    assert_eq!(
        names(
            &db,
            r#"[{"$project": {"name": 1, "age": 1}}, {"$sort": {"age": 1}}, {"$skip": 4}, {"$limit": 3}]"#
        ),
        ["eve"]
    );
    assert_eq!(
        names(
            &db,
            r#"[{"$project": {"name": 1, "age": 1}}, {"$sort": {"age": 1}}, {"$limit": 1}, {"$skip": 1}]"#
        ),
        Vec::<String>::new()
    );
}

#[test]
fn sort_ties_keep_the_order_they_came_in() {
    let mut db = Database::new();
    let docs: Vec<String> = (0..40).map(|i| format!(r#"{{"k":{},"i":{}}}"#, i % 3, i)).collect();
    seed(&mut db, "c", &docs.iter().map(String::as_str).collect::<Vec<_>>());
    let found = aggregate(
        &db,
        "c",
        r#"[{"$project": {"_id": 0, "k": 1, "i": 1}}, {"$sort": {"i": -1}}, {"$sort": {"k": 1}}]"#
    ).unwrap();
    let mut last = (0, i64::MAX);
    for doc in found {
        let Value::Document(doc) = doc else { panic!() };
        let (Some(Value::Int(k)), Some(Value::Int(i))) = (
            doc.fields.get("k"),
            doc.fields.get("i"),
        ) else {
            panic!()
        };
        assert!(*k > last.0 || (*k == last.0 && *i < last.1), "{} {} after {:?}", k, i, last);
        last = (*k, *i);
    }
}

#[test]
fn a_sort_spec_is_checked() {
    let db = people();
    fails(&db, "people", r#"[{"$sort": {"a": 1, "b": 1}}]"#, "takes a list");
    fails(&db, "people", r#"[{"$sort": {"a": 2}}]"#, "1 or -1");
    fails(&db, "people", r#"[{"$sort": {"a": "x"}}]"#, "1 or -1");
    fails(&db, "people", r#"[{"$sort": {}}]"#, "takes a list");
    fails(&db, "people", r#"[{"$sort": []}]"#, "at least one field");
    fails(&db, "people", r#"[{"$sort": [["a"]]}]"#, "[field, direction]");
    fails(&db, "people", r#"[{"$sort": ["a"]}]"#, "[field, direction]");
    fails(&db, "people", r#"[{"$sort": {"$a": 1}}]"#, "$sort: ");
}

#[test]
fn skip_and_limit() {
    let db = people();
    let by_age = r#"{"$sort": [["age", 1], ["name", 1]]}"#;
    assert_eq!(names(&db, &format!(r#"[{}, {{"$skip": 3}}]"#, by_age)), ["cyd", "eve"]);
    assert_eq!(names(&db, &format!(r#"[{}, {{"$skip": 0}}]"#, by_age)).len(), 5);
    assert_eq!(names(&db, &format!(r#"[{}, {{"$skip": 9}}]"#, by_age)).len(), 0);
    assert_eq!(names(&db, &format!(r#"[{}, {{"$limit": 2}}]"#, by_age)), ["bob", "dee"]);
    assert_eq!(names(&db, &format!(r#"[{}, {{"$skip": 1}}, {{"$limit": 2}}]"#, by_age)), [
        "dee",
        "ann",
    ]);
    assert_eq!(names(&db, &format!(r#"[{}, {{"$limit": 3}}, {{"$skip": 2}}]"#, by_age)), ["ann"]);
    assert_eq!(names(&db, r#"[{"$limit": 2}]"#).len(), 2);
    assert_eq!(names(&db, r#"[{"$skip": 2}]"#).len(), 3);
    assert_eq!(names(&db, r#"[{"$skip": 2}, {"$limit": 2}]"#).len(), 2);
    assert_eq!(names(&db, r#"[{"$limit": 4}, {"$limit": 2}, {"$skip": 1}]"#).len(), 1);
    assert_eq!(names(&db, r#"[{"$match": {"city": "rome"}}, {"$limit": 1}]"#).len(), 1);
    assert_eq!(
        names(
            &db,
            r#"[{"$project": {"name": 1}}, {"$skip": 1}, {"$skip": 1}, {"$limit": 10}]"#
        ).len(),
        3
    );
    fails(&db, "people", r#"[{"$limit": 0}]"#, "$limit: $limit takes a whole number of at least 1");
    fails(&db, "people", r#"[{"$limit": -1}]"#, "$limit: ");
    fails(&db, "people", r#"[{"$limit": 1.5}]"#, "$limit: ");
    fails(&db, "people", r#"[{"$limit": "2"}]"#, "$limit: ");
    fails(&db, "people", r#"[{"$skip": -1}]"#, "$skip: ");
    fails(&db, "people", r#"[{"$skip": null}]"#, "$skip: ");
}

#[test]
fn a_limit_stops_the_stages_before_it() {
    let mut db = Database::new();
    seed(&mut db, "c", &[r#"{"n":1,"z":1}"#, r#"{"n":2,"z":1}"#, r#"{"n":3,"z":0}"#]);
    let pipeline = |limit: u32|
        format!(r#"[{{"$sort": {{"n": 1}}}}, {{"$addFields": {{"x": {{"$divide": [1, "$z"]}}}}}}, {{"$limit": {}}}]"#, limit);
    assert_eq!(aggregate(&db, "c", &pipeline(2)).unwrap().len(), 2);
    fails(&db, "c", &pipeline(3), "$divide");
    let pipeline = |limit: u32|
        format!(r#"[{{"$project": {{"n": 1, "x": {{"$divide": [1, "$z"]}}}}}}, {{"$match": {{"n": {{"$lt": 3}}}}}}, {{"$limit": {}}}]"#, limit);
    fails(&db, "c", &pipeline(3), "$divide");
}

#[test]
fn count_counts_what_reaches_it() {
    let db = people();
    gives(&db, "people", r#"[{"$count": "n"}]"#, r#"[{"n":5}]"#);
    gives(
        &db,
        "people",
        r#"[{"$match": {"city": "oslo"}}, {"$count": "total"}]"#,
        r#"[{"total":2}]"#
    );
    gives(&db, "people", r#"[{"$match": {"age": 99}}, {"$count": "n"}]"#, "[]");
    gives(&db, "people", r#"[{"$skip": 1}, {"$limit": 3}, {"$count": "n"}]"#, r#"[{"n":3}]"#);
    gives(&db, "people", r#"[{"$count": "n"}, {"$count": "again"}]"#, r#"[{"again":1}]"#);
    gives(&db, "nothing", r#"[{"$count": "n"}]"#, "[]");
    fails(&db, "people", r#"[{"$count": ""}]"#, "$count: ");
    fails(&db, "people", r#"[{"$count": "a.b"}]"#, "$count: ");
    fails(&db, "people", r#"[{"$count": "$a"}]"#, "$count: ");
    fails(&db, "people", r#"[{"$count": 1}]"#, "$count: ");
    fails(
        &db,
        "people",
        r#"[{"$addFields": {"x": {"$divide": [1, 0]}}}, {"$count": "n"}]"#,
        "$divide"
    );
}

#[test]
fn group_with_every_accumulator() {
    let db = people();
    let pipeline =
        r#"[
        {"$sort": {"age": 1}},
        {"$group": {"_id": "$city", "n": {"$sum": 1}, "total": {"$sum": "$age"}, "avg": {"$avg": "$age"},
            "min": {"$min": "$age"}, "max": {"$max": "$age"}, "first": {"$first": "$name"}, "last": {"$last": "$name"},
            "names": {"$push": "$name"}, "ages": {"$addToSet": "$age"}, "count": {"$count": {}}}},
        {"$sort": {"_id": 1}}
    ]"#;
    gives(
        &db,
        "people",
        pipeline,
        r#"[
        {"_id":"kiev","n":1,"total":40,"avg":40.0,"min":40,"max":40,"first":"eve","last":"eve","names":["eve"],"ages":[40],"count":1},
        {"_id":"oslo","n":2,"total":65,"avg":32.5,"min":30,"max":35,"first":"ann","last":"cyd","names":["ann","cyd"],"ages":[30,35],"count":2},
        {"_id":"rome","n":2,"total":50,"avg":25.0,"min":25,"max":25,"first":"bob","last":"dee","names":["bob","dee"],"ages":[25],"count":2}
    ]"#
    );
}

#[test]
fn group_ids_can_be_null_a_path_an_expression_or_a_document() {
    let db = people();
    gives(
        &db,
        "people",
        r#"[{"$group": {"_id": null, "n": {"$sum": 1}, "top": {"$max": "$age"}}}]"#,
        r#"[{"_id":null,"n":5,"top":40}]"#
    );
    gives(&db, "people", r#"[{"$group": {"_id": 7}}]"#, r#"[{"_id":7}]"#);
    gives(
        &db,
        "people",
        r#"[{"$group": {"_id": {"$gte": ["$age", 30]}, "n": {"$sum": 1}}}, {"$sort": {"_id": 1}}]"#,
        r#"[{"_id":false,"n":2},{"_id":true,"n":3}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$group": {"_id": {"city": "$city", "old": {"$gte": ["$age", 30]}}, "n": {"$sum": 1}}}, {"$sort": [["_id.city", 1], ["_id.old", 1]]}]"#,
        r#"[{"_id":{"city":"kiev","old":true},"n":1},{"_id":{"city":"oslo","old":true},"n":2},{"_id":{"city":"rome","old":false},"n":2}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$group": {"_id": "$score", "n": {"$sum": 1}}}, {"$sort": {"_id": 1}}]"#,
        r#"[{"_id":null,"n":2},{"_id":5,"n":1},{"_id":10,"n":1},{"_id":20.5,"n":1}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$group": {"_id": "$tags", "n": {"$sum": 1}}}, {"$count": "groups"}]"#,
        r#"[{"groups":5}]"#
    );
}

#[test]
fn group_puts_equal_numbers_together() {
    let mut db = Database::new();
    seed(
        &mut db,
        "c",
        &[
            r#"{"k":1}"#,
            r#"{"k":1.0}"#,
            r#"{"k":2}"#,
            r#"{"k":{"a":1,"b":2}}"#,
            r#"{"k":{"b":2,"a":1.0}}"#,
        ]
    );
    let found = aggregate(
        &db,
        "c",
        r#"[{"$sort": {"_id": 1}}, {"$group": {"_id": "$k", "n": {"$sum": 1}}}]"#
    ).unwrap();
    assert_eq!(found.len(), 3);
    gives(
        &db,
        "c",
        r#"[{"$sort": {"_id": 1}}, {"$group": {"_id": "$k", "n": {"$sum": 1}}}, {"$sort": {"n": -1}}, {"$limit": 2}]"#,
        r#"[{"_id":1,"n":2},{"_id":{"a":1,"b":2},"n":2}]"#
    );
}

#[test]
fn sum_and_avg_follow_the_numbers_they_see() {
    let mut db = Database::new();
    seed(
        &mut db,
        "c",
        &[
            r#"{"a":1,"g":1}"#,
            r#"{"a":2.5,"g":1}"#,
            r#"{"a":"x","g":1}"#,
            r#"{"a":null,"g":1}"#,
            r#"{"g":1}"#,
            r#"{"a":4,"g":2}"#,
            r#"{"a":5,"g":2}"#,
            r#"{"a":"x","g":3}"#,
        ]
    );
    let pipeline =
        r#"[{"$group": {"_id": "$g", "sum": {"$sum": "$a"}, "avg": {"$avg": "$a"}}}, {"$sort": {"_id": 1}}]"#;
    gives(
        &db,
        "c",
        pipeline,
        r#"[{"_id":1,"sum":3.5,"avg":1.75},{"_id":2,"sum":9,"avg":4.5},{"_id":3,"sum":0,"avg":null}]"#
    );
    gives(
        &db,
        "c",
        r#"[{"$group": {"_id": null, "sum": {"$sum": 2}, "also": {"$sum": {"$literal": 1.5}}, "text": {"$sum": "a"}}}]"#,
        r#"[{"_id":null,"sum":16,"also":12.0,"text":0}]"#
    );
}

#[test]
fn sum_turns_to_a_float_instead_of_overflowing() {
    let mut db = Database::new();
    seed(&mut db, "c", &[r#"{"a":9223372036854775807}"#, r#"{"a":9223372036854775807}"#]);
    let found = aggregate(
        &db,
        "c",
        r#"[{"$group": {"_id": null, "sum": {"$sum": "$a"}}}]"#
    ).unwrap();
    let Value::Document(doc) = &found[0] else { panic!() };
    assert!(matches!(doc.fields.get("sum"), Some(Value::Float(f)) if *f > 1.8e19));

    seed(&mut db, "huge", &[r#"{"a":1e308}"#, r#"{"a":1e308}"#]);
    fails(
        &db,
        "huge",
        r#"[{"$group": {"_id": null, "sum": {"$sum": "$a"}}}]"#,
        "$group: $sum gave a number that is not finite"
    );
}

#[test]
fn min_and_max_ignore_null_and_compare_any_types() {
    let mut db = Database::new();
    seed(
        &mut db,
        "c",
        &[
            r#"{"a":3}"#,
            r#"{"a":null}"#,
            r#"{"a":"z"}"#,
            r#"{"a":1.5}"#,
            r#"{}"#,
            r#"{"a":[1,2]}"#,
            r#"{"g":1}"#,
        ]
    );
    gives(
        &db,
        "c",
        r#"[{"$sort": {"_id": 1}}, {"$group": {"_id": null, "min": {"$min": "$a"}, "max": {"$max": "$a"}}}]"#,
        r#"[{"_id":null,"min":1.5,"max":[1,2]}]"#
    );
    gives(
        &db,
        "c",
        r#"[{"$match": {"g": 1}}, {"$group": {"_id": null, "min": {"$min": "$a"}, "max": {"$max": "$a"}}}]"#,
        r#"[{"_id":null,"min":null,"max":null}]"#
    );
}

#[test]
fn first_and_last_take_what_the_documents_have() {
    let mut db = Database::new();
    seed(&mut db, "c", &[r#"{"a":1}"#, r#"{}"#, r#"{"a":3}"#, r#"{"a":null}"#]);
    let group = |accumulators: &str|
        format!(r#"[{{"$sort": {{"_id": 1}}}}, {{"$group": {{"_id": null, {}}}}}]"#, accumulators);
    gives(
        &db,
        "c",
        &group(r#""f": {"$first": "$a"}, "l": {"$last": "$a"}"#),
        r#"[{"_id":null,"f":1,"l":null}]"#
    );
    gives(&db, "c", &group(r#""f": {"$first": "$nothing"}"#), r#"[{"_id":null,"f":null}]"#);
    gives(
        &db,
        "c",
        r#"[{"$sort": {"_id": -1}}, {"$group": {"_id": null, "f": {"$first": "$a"}, "l": {"$last": "$a"}}}]"#,
        r#"[{"_id":null,"f":null,"l":1}]"#
    );
}

#[test]
fn push_and_add_to_set() {
    let mut db = Database::new();
    seed(
        &mut db,
        "c",
        &[
            r#"{"a":1}"#,
            r#"{"a":1.0}"#,
            r#"{}"#,
            r#"{"a":[1]}"#,
            r#"{"a":[1.0]}"#,
            r#"{"a":{"x":1,"y":2}}"#,
            r#"{"a":{"y":2,"x":1}}"#,
            r#"{"a":null}"#,
            r#"{"a":null}"#,
        ]
    );
    let pipeline =
        r#"[{"$sort": {"_id": 1}}, {"$group": {"_id": null, "all": {"$push": "$a"}, "set": {"$addToSet": "$a"}}}]"#;
    gives(
        &db,
        "c",
        pipeline,
        r#"[{"_id":null,"all":[1,1.0,[1],[1.0],{"x":1,"y":2},{"y":2,"x":1},null,null],"set":[1,[1],{"x":1,"y":2},null]}]"#
    );
    gives(
        &db,
        "c",
        r#"[{"$sort": {"_id": 1}}, {"$limit": 2}, {"$group": {"_id": null, "x": {"$push": {"v": "$a", "w": {"$type": "$a"}}}}}]"#,
        r#"[{"_id":null,"x":[{"v":1,"w":"int"},{"v":1.0,"w":"double"}]}]"#
    );
    gives(
        &db,
        "c",
        r#"[{"$limit": 1}, {"$group": {"_id": null, "x": {"$push": "$$ROOT"}}}, {"$project": {"n": {"$size": "$x"}, "_id": 0}}]"#,
        r#"[{"n":1}]"#
    );
}

#[test]
fn group_on_an_empty_input_gives_nothing() {
    let db = people();
    gives(
        &db,
        "people",
        r#"[{"$match": {"age": 99}}, {"$group": {"_id": null, "n": {"$sum": 1}}}]"#,
        "[]"
    );
    gives(&db, "nothing", r#"[{"$group": {"_id": null, "n": {"$sum": 1}}}]"#, "[]");
    gives(&db, "people", r#"[{"$match": {"age": 99}}, {"$sortByCount": "$city"}]"#, "[]");
}

#[test]
fn group_specs_are_checked() {
    let db = people();
    fails(&db, "people", r#"[{"$group": {"n": {"$sum": 1}}}]"#, "$group needs an _id");
    fails(&db, "people", r#"[{"$group": {"_id": null, "n": 5}}]"#, "needs one accumulator");
    fails(
        &db,
        "people",
        r#"[{"$group": {"_id": null, "n": {"$sum": 1, "$avg": 1}}}]"#,
        "needs one accumulator"
    );
    fails(&db, "people", r#"[{"$group": {"_id": null, "n": {}}}]"#, "needs one accumulator");
    fails(
        &db,
        "people",
        r#"[{"$group": {"_id": null, "n": {"$median": 1}}}]"#,
        "unknown accumulator $median"
    );
    fails(&db, "people", r#"[{"$group": {"_id": null, "n": {"$count": 1}}}]"#, "takes {}");
    fails(
        &db,
        "people",
        r#"[{"$group": {"_id": null, "a.b": {"$sum": 1}}}]"#,
        "not allowed as a field name"
    );
    fails(
        &db,
        "people",
        r#"[{"$group": {"_id": null, "$a": {"$sum": 1}}}]"#,
        "not allowed as a field name"
    );
    fails(&db, "people", r#"[{"$group": {"_id": {"$nope": 1}}}]"#, "unknown expression operator");
    fails(
        &db,
        "people",
        r#"[{"$group": {"_id": null, "n": {"$sum": {"$nope": 1}}}}]"#,
        "unknown expression operator"
    );
    fails(&db, "people", r#"[{"$group": {"_id": {"$divide": [1, 0]}}}]"#, "$group: $divide");
}

#[test]
fn a_group_that_would_hold_too_much_is_refused_when_the_server_is_full() {
    let mut db = Database::new();
    let long = "x".repeat(1000);
    let docs: Vec<String> = (0..2000).map(|i| format!(r#"{{"i":{},"s":"{}"}}"#, i, long)).collect();
    seed(&mut db, "c", &docs.iter().map(String::as_str).collect::<Vec<_>>());
    let pipeline =
        r#"[{"$group": {"_id": null, "all": {"$push": "$s"}}}, {"$project": {"n": {"$size": "$all"}, "_id": 0}}]"#;
    gives(&db, "c", pipeline, r#"[{"n":2000}]"#);

    db.full_flag().store(true, std::sync::atomic::Ordering::Relaxed);
    fails(&db, "c", pipeline, "$group: the server is at its memory limit");
    fails(
        &db,
        "c",
        r#"[{"$project": {"s": 1}}, {"$sort": {"i": 1}}]"#,
        "$sort: the server is at its memory limit"
    );
    gives(
        &db,
        "c",
        r#"[{"$group": {"_id": null, "n": {"$sum": 1}}}]"#,
        r#"[{"_id":null,"n":2000}]"#
    );
    assert_eq!(aggregate(&db, "c", r#"[{"$limit": 5}]"#).unwrap().len(), 5);
}

#[test]
fn a_blow_up_in_unwind_is_stopped_by_the_stage_that_holds_it() {
    let mut db = Database::new();
    let items: Vec<String> = (0..1000).map(|i| i.to_string()).collect();
    let big = format!(
        r#"{{"a":[{}],"b":[{}],"pad":"{}"}}"#,
        items.join(","),
        items.join(","),
        "p".repeat(2000)
    );
    let docs = vec![big.as_str(); 150];
    seed(&mut db, "c", &docs);
    let streamed = r#"[{"$unwind": "$a"}, {"$unwind": "$b"}, {"$limit": 5}, {"$count": "n"}]"#;
    gives(&db, "c", streamed, r#"[{"n":5}]"#);
    let held = r#"[{"$unwind": "$a"}, {"$unwind": "$b"}, {"$sort": {"pad": 1}}, {"$limit": 1}]"#;
    fails(&db, "c", held, "$sort: would hold more than 100 MiB");
    let grouped =
        r#"[{"$unwind": "$a"}, {"$unwind": "$b"}, {"$group": {"_id": null, "all": {"$push": "$pad"}}}]"#;
    fails(&db, "c", grouped, "$group: would hold more than 100 MiB");
    let counted =
        r#"[{"$unwind": "$a"}, {"$unwind": "$b"}, {"$limit": 3000}, {"$group": {"_id": "$a", "n": {"$sum": 1}}}, {"$count": "groups"}]"#;
    gives(&db, "c", counted, r#"[{"groups":3}]"#);
}

#[test]
fn unwind_gives_a_document_for_each_element() {
    let db = people();
    let by_name = |unwind: &str|
        format!(r#"[{{"$unwind": {}}}, {{"$sort": [["name", 1], ["tags", 1]]}}, {{"$project": {{"name": 1, "tags": 1, "_id": 0}}}}]"#, unwind);
    let expected =
        r#"[{"name":"ann","tags":"a"},{"name":"ann","tags":"b"},{"name":"bob","tags":"b"},{"name":"eve","tags":"a"},{"name":"eve","tags":"b"},{"name":"eve","tags":"c"}]"#;
    gives(&db, "people", &by_name(r#""$tags""#), expected);
    gives(&db, "people", &by_name(r#"{"path": "$tags"}"#), expected);
    gives(
        &db,
        "people",
        &by_name(r#"{"path": "$tags", "preserveNullAndEmptyArrays": false}"#),
        expected
    );
}

#[test]
fn unwind_can_keep_empty_missing_and_null() {
    let db = people();
    let pipeline =
        r#"[{"$unwind": {"path": "$tags", "preserveNullAndEmptyArrays": true}}, {"$sort": [["name", 1], ["tags", 1]]}, {"$project": {"name": 1, "tags": 1, "_id": 0}}]"#;
    gives(
        &db,
        "people",
        pipeline,
        r#"[{"name":"ann","tags":"a"},{"name":"ann","tags":"b"},{"name":"bob","tags":"b"},{"name":"cyd"},{"name":"dee"},{"name":"eve","tags":"a"},{"name":"eve","tags":"b"},{"name":"eve","tags":"c"}]"#
    );
    let pipeline =
        r#"[{"$unwind": {"path": "$score", "preserveNullAndEmptyArrays": true}}, {"$sort": {"name": 1}}, {"$project": {"name": 1, "score": 1, "_id": 0}}]"#;
    gives(
        &db,
        "people",
        pipeline,
        r#"[{"name":"ann","score":10},{"name":"bob","score":20.5},{"name":"cyd","score":null},{"name":"dee"},{"name":"eve","score":5}]"#
    );
    let pipeline =
        r#"[{"$unwind": "$score"}, {"$sort": {"name": 1}}, {"$project": {"name": 1, "_id": 0}}]"#;
    gives(&db, "people", pipeline, r#"[{"name":"ann"},{"name":"bob"},{"name":"eve"}]"#);
}

#[test]
fn unwind_numbers_the_elements() {
    let db = people();
    let pipeline =
        r#"[{"$match": {"name": "eve"}}, {"$unwind": {"path": "$tags", "includeArrayIndex": "pos"}}, {"$sort": {"pos": 1}}, {"$project": {"tags": 1, "pos": 1, "_id": 0}}]"#;
    gives(
        &db,
        "people",
        pipeline,
        r#"[{"tags":"c","pos":0},{"tags":"a","pos":1},{"tags":"b","pos":2}]"#
    );
    let pipeline =
        r#"[{"$unwind": {"path": "$tags", "includeArrayIndex": "at.i", "preserveNullAndEmptyArrays": true}}, {"$match": {"name": {"$in": ["cyd", "dee", "bob"]}}}, {"$sort": {"name": 1}}, {"$project": {"name": 1, "at": 1, "_id": 0}}]"#;
    gives(
        &db,
        "people",
        pipeline,
        r#"[{"name":"bob","at":{"i":0}},{"name":"cyd","at":{"i":null}},{"name":"dee","at":{"i":null}}]"#
    );
    let pipeline =
        r#"[{"$match": {"name": "ann"}}, {"$unwind": {"path": "$age", "includeArrayIndex": "pos"}}, {"$project": {"age": 1, "pos": 1, "_id": 0}}]"#;
    gives(&db, "people", pipeline, r#"[{"age":30,"pos":null}]"#);
}

#[test]
fn unwind_nested_paths_and_two_in_a_row() {
    let mut db = Database::new();
    seed(
        &mut db,
        "c",
        &[
            r#"{"o":{"items":[1,2]},"c":["x","y"]}"#,
            r#"{"o":{"items":[]},"c":["z"]}"#,
            r#"{"o":5,"c":[]}"#,
        ]
    );
    let pipeline =
        r#"[{"$unwind": "$o.items"}, {"$unwind": "$c"}, {"$sort": [["o.items", 1], ["c", 1]]}, {"$project": {"o": 1, "c": 1, "_id": 0}}]"#;
    gives(
        &db,
        "c",
        pipeline,
        r#"[{"o":{"items":1},"c":"x"},{"o":{"items":1},"c":"y"},{"o":{"items":2},"c":"x"},{"o":{"items":2},"c":"y"}]"#
    );
    gives(&db, "c", r#"[{"$unwind": "$o.items.deeper"}]"#, "[]");
    let one = r#"[{"$unwind": "$o"}, {"$project": {"o": 1, "_id": 0}}, {"$sort": {"o": 1}}]"#;
    gives(&db, "c", one, r#"[{"o":5},{"o":{"items":[]}},{"o":{"items":[1,2]}}]"#);
}

#[test]
fn unwind_specs_are_checked() {
    let db = people();
    fails(&db, "people", r#"[{"$unwind": "tags"}]"#, "$unwind needs path as a field path");
    fails(&db, "people", r#"[{"$unwind": "$"}]"#, "$unwind: ");
    fails(&db, "people", r#"[{"$unwind": {}}]"#, "$unwind needs a path");
    fails(
        &db,
        "people",
        r#"[{"$unwind": {"path": "$a", "other": 1}}]"#,
        "not an option of $unwind"
    );
    fails(
        &db,
        "people",
        r#"[{"$unwind": {"path": "$a", "preserveNullAndEmptyArrays": 1}}]"#,
        "not an option of $unwind"
    );
    fails(
        &db,
        "people",
        r#"[{"$unwind": {"path": "$a", "includeArrayIndex": "$i"}}]"#,
        "$unwind: "
    );
    fails(&db, "people", r#"[{"$unwind": {"path": "$a..b"}}]"#, "$unwind: ");
}

fn shop() -> Database {
    let mut db = Database::new();
    seed(
        &mut db,
        "orders",
        &[
            r#"{"cust":"c1","item":"pen","qty":2,"price":3}"#,
            r#"{"cust":"c2","item":"ink","qty":1,"price":10}"#,
            r#"{"cust":"c1","item":"ink","qty":3,"price":10}"#,
            r#"{"cust":"c3","item":"pen","qty":10,"price":3}"#,
            r#"{"cust":"c9","item":"cap","qty":1,"price":7.5}"#,
            r#"{"item":"pen","qty":4,"price":3}"#,
        ]
    );
    seed(
        &mut db,
        "custs",
        &[
            r#"{"cid":"c1","name":"ann","vip":true}"#,
            r#"{"cid":"c2","name":"bob","vip":false}"#,
            r#"{"cid":"c3","name":"cyd"}"#,
            r#"{"cid":"c1","name":"ann again"}"#,
            r#"{"name":"nobody"}"#,
        ]
    );
    db
}

const JOIN: &str =
    r#"{"$lookup": {"from": "custs", "localField": "cust", "foreignField": "cid", "as": "who"}}"#;

fn joined(db: &Database, extra: &str) -> Vec<Value> {
    let pipeline = format!(r#"[{}, {{"$sort": {{"_id": 1}}}}{}]"#, JOIN, extra);
    aggregate(db, "orders", &pipeline).unwrap()
}

#[test]
fn lookup_joins_without_an_index_and_with_one_alike() {
    let mut db = shop();
    let project = r#", {"$project": {"item": 1, "who.name": 1, "_id": 0}}"#;
    let without = joined(&db, project);
    assert!(db.create_index("custs", "cid").unwrap());
    let with = joined(&db, project);
    assert!(without == with);
    let expected = parse(
        r#"[
        {"item":"pen","who":[{"name":"ann"},{"name":"ann again"}]},
        {"item":"ink","who":[{"name":"bob"}]},
        {"item":"ink","who":[{"name":"ann"},{"name":"ann again"}]},
        {"item":"pen","who":[{"name":"cyd"}]},
        {"item":"cap","who":[]},
        {"item":"pen","who":[{"name":"nobody"}]}
    ]"#
    );
    assert!(Value::Array(with) == expected);
}

#[test]
fn lookup_matches_null_with_missing() {
    let db = shop();
    let found = joined(
        &db,
        r#", {"$match": {"cust": {"$exists": false}}}, {"$project": {"who.name": 1, "_id": 0}}"#
    );
    assert!(Value::Array(found) == parse(r#"[{"who":[{"name":"nobody"}]}]"#));
}

#[test]
fn lookup_keeps_the_documents_it_got_and_the_collection_it_reads() {
    let db = shop();
    let found = joined(
        &db,
        ", {\"$project\": {\"cust\": 1, \"n\": {\"$size\": \"$who\"}, \"_id\": 0}}"
    );
    assert!(
        Value::Array(found) ==
            parse(
                r#"[{"cust":"c1","n":2},{"cust":"c2","n":1},{"cust":"c1","n":2},{"cust":"c3","n":1},{"cust":"c9","n":0},{"n":1}]"#
            )
    );
    assert_eq!(aggregate(&db, "custs", "[]").unwrap().len(), 5);
}

#[test]
fn lookup_with_arrays_a_missing_collection_and_a_nested_as() {
    let mut db = Database::new();
    seed(&mut db, "a", &[r#"{"k":[1,2]}"#, r#"{"k":3}"#, r#"{"k":[]}"#, r#"{"k":[7,8]}"#]);
    seed(
        &mut db,
        "b",
        &[
            r#"{"v":1,"t":"one"}"#,
            r#"{"v":[2,3],"t":"twothree"}"#,
            r#"{"v":3,"t":"three"}"#,
            r#"{"t":"none"}"#,
        ]
    );
    let pipeline =
        r#"[{"$lookup": {"from": "b", "localField": "k", "foreignField": "v", "as": "m.hits"}}, {"$sort": {"_id": 1}}, {"$project": {"_id": 0, "k": 1, "t": "$m.hits.t"}}]"#;
    let expected =
        r#"[{"k":[1,2],"t":["one","twothree"]},{"k":3,"t":["twothree","three"]},{"k":[],"t":["none"]},{"k":[7,8],"t":[]}]"#;
    gives(&db, "a", pipeline, expected);
    db.create_index("b", "v").unwrap();
    gives(&db, "a", pipeline, expected);
    gives(
        &db,
        "a",
        r#"[{"$match": {"k": 3}}, {"$lookup": {"from": "ghost", "localField": "k", "foreignField": "v", "as": "x"}}, {"$project": {"_id": 0, "x": 1}}]"#,
        r#"[{"x":[]}]"#
    );
}

#[test]
fn lookup_finds_a_document_by_its_id() {
    let mut db = Database::new();
    seed(
        &mut db,
        "child",
        &[
            r#"{"parent":{"$oid":"000000000000000000000002"}}"#,
            r#"{"parent":{"$oid":"000000000000000000000003"}}"#,
            r#"{"parent":null}"#,
        ]
    );
    seed(&mut db, "parent", &[r#"{"name":"p1"}"#, r#"{"name":"p2"}"#]);
    let pipeline =
        r#"[{"$sort": {"_id": 1}}, {"$lookup": {"from": "parent", "localField": "parent", "foreignField": "_id", "as": "p"}}, {"$project": {"_id": 0, "names": "$p.name"}}]"#;
    gives(&db, "child", pipeline, r#"[{"names":["p2"]},{"names":[]},{"names":[]}]"#);
}

#[test]
fn lookup_reads_its_own_collection_too() {
    let mut db = Database::new();
    seed(
        &mut db,
        "emp",
        &[r#"{"n":"boss"}"#, r#"{"n":"a","boss":"boss"}"#, r#"{"n":"b","boss":"boss"}"#]
    );
    let pipeline =
        r#"[{"$lookup": {"from": "emp", "localField": "n", "foreignField": "boss", "as": "team"}}, {"$project": {"_id": 0, "n": 1, "team": {"$size": "$team"}}}, {"$sort": {"team": -1}}, {"$limit": 1}]"#;
    gives(&db, "emp", pipeline, r#"[{"n":"boss","team":2}]"#);
}

#[test]
fn lookup_then_unwind_and_group() {
    let db = shop();
    let pipeline =
        format!(r#"[{}, {{"$unwind": "$who"}}, {{"$group": {{"_id": "$who.name", "spent": {{"$sum": {{"$multiply": ["$qty", "$price"]}}}}}}}}, {{"$sort": {{"_id": 1}}}}]"#, JOIN);
    gives(
        &db,
        "orders",
        &pipeline,
        r#"[{"_id":"ann","spent":36},{"_id":"ann again","spent":36},{"_id":"bob","spent":10},{"_id":"cyd","spent":30},{"_id":"nobody","spent":12}]"#
    );
}

#[test]
fn lookup_specs_are_checked() {
    let db = shop();
    let with = |spec: &str| format!(r#"[{{"$lookup": {}}}]"#, spec);
    fails(
        &db,
        "orders",
        &with(r#"{"from": "custs", "localField": "a", "foreignField": "b"}"#),
        "$lookup needs as"
    );
    fails(
        &db,
        "orders",
        &with(r#"{"from": "custs", "localField": "a", "as": "x"}"#),
        "$lookup needs foreignField"
    );
    fails(
        &db,
        "orders",
        &with(r#"{"localField": "a", "foreignField": "b", "as": "x"}"#),
        "$lookup needs from"
    );
    fails(
        &db,
        "orders",
        &with(r#"{"from": 1, "localField": "a", "foreignField": "b", "as": "x"}"#),
        "$lookup needs from"
    );
    fails(
        &db,
        "orders",
        &with(
            r#"{"from": "custs", "localField": "a", "foreignField": "b", "as": "x", "pipeline": []}"#
        ),
        "\"localField\" is not supported in $lookup with a pipeline"
    );
    fails(
        &db,
        "orders",
        &with(r#"{"from": "custs", "localField": "a", "foreignField": "b", "as": "x", "let": {}}"#),
        "not supported in $lookup"
    );
    fails(
        &db,
        "orders",
        &with(r#"{"from": "custs", "localField": "$a", "foreignField": "b", "as": "x"}"#),
        "$lookup: "
    );
    fails(
        &db,
        "orders",
        &with(r#"{"from": "custs", "localField": "a", "foreignField": "b", "as": ""}"#),
        "$lookup needs as"
    );
}

#[test]
fn lookup_of_many_documents_builds_a_table_and_answers_as_a_scan_does() {
    let mut db = Database::new();
    let locals: Vec<String> = (0..40)
        .map(|i| format!(r#"{{"k":{},"tags":[{},{}]}}"#, i % 12, i % 5, (i + 1) % 5))
        .collect();
    seed(&mut db, "a", &locals.iter().map(String::as_str).collect::<Vec<_>>());
    let mut foreigns: Vec<String> = (0..60)
        .map(|i| format!(r#"{{"v":{},"w":[{},{}],"i":{}}}"#, i % 10, i % 4, i % 7, i))
        .collect();
    foreigns.push(String::from(r#"{"w":null,"i":100}"#));
    foreigns.push(String::from(r#"{"i":101}"#));
    seed(&mut db, "b", &foreigns.iter().map(String::as_str).collect::<Vec<_>>());
    let by = |local: &str, foreign: &str| {
        format!(
            r#"[{{"$sort": {{"_id": 1}}}}, {{"$lookup": {{"from": "b", "localField": "{}", "foreignField": "{}", "as": "m"}}}}, {{"$project": {{"_id": 0, "ids": "$m.i"}}}}]"#,
            local,
            foreign
        )
    };
    let cases = [by("k", "v"), by("tags", "w"), by("nothing", "w"), by("k", "i")];
    let table: Vec<_> = cases
        .iter()
        .map(|case| aggregate(&db, "a", case).unwrap())
        .collect();
    assert!(table[0].len() == 40 && table[1].len() == 40);
    let hits = |at: usize| {
        match &table[at][0] {
            Value::Document(doc) =>
                match doc.fields.get("ids") {
                    Some(Value::Array(ids)) => ids.len(),
                    _ => 0,
                }
            _ => 0,
        }
    };
    assert_eq!(hits(0), 6);
    assert!(hits(1) > 0);
    assert_eq!(hits(2), 2);

    db.create_index("b", "v").unwrap();
    db.create_index("b", "w").unwrap();
    db.create_index("b", "i").unwrap();
    let indexed: Vec<_> = cases
        .iter()
        .map(|case| aggregate(&db, "a", case).unwrap())
        .collect();
    assert!(table == indexed);
}

#[test]
fn a_table_is_built_only_after_a_few_documents() {
    let mut db = Database::new();
    seed(&mut db, "a", &(0..20).map(|_| r#"{"k":1}"#).collect::<Vec<_>>());
    seed(&mut db, "b", &[r#"{"v":1}"#]);
    let pipeline =
        r#"[{"$lookup": {"from": "b", "localField": "k", "foreignField": "v", "as": "m"}}, {"$unwind": "$m"}, {"$count": "n"}]"#;
    gives(&db, "a", pipeline, r#"[{"n":20}]"#);
    let pipeline =
        r#"[{"$limit": 3}, {"$lookup": {"from": "b", "localField": "k", "foreignField": "v", "as": "m"}}, {"$unwind": "$m"}, {"$count": "n"}]"#;
    gives(&db, "a", pipeline, r#"[{"n":3}]"#);
}

#[test]
fn replace_root_and_replace_with() {
    let mut db = Database::new();
    seed(&mut db, "c", &[r#"{"a":{"x":1,"y":2},"n":5}"#, r#"{"a":{"x":3},"n":6}"#]);
    let unset = r#"{"$sort": {"n": 1}}"#;
    gives(
        &db,
        "c",
        &format!(r#"[{}, {{"$replaceRoot": {{"newRoot": "$a"}}}}]"#, unset),
        r#"[{"x":1,"y":2},{"x":3}]"#
    );
    gives(
        &db,
        "c",
        &format!(r#"[{}, {{"$replaceWith": "$a"}}]"#, unset),
        r#"[{"x":1,"y":2},{"x":3}]"#
    );
    gives(
        &db,
        "c",
        &format!(r#"[{}, {{"$replaceWith": {{"n": "$n", "x": "$a.x", "twice": {{"$multiply": ["$n", 2]}}}}}}]"#, unset),
        r#"[{"n":5,"x":1,"twice":10},{"n":6,"x":3,"twice":12}]"#
    );
    gives(
        &db,
        "c",
        &format!(r#"[{}, {{"$replaceRoot": {{"newRoot": {{"k": {{"$literal": 1}}}}}}}}]"#, unset),
        r#"[{"k":1},{"k":1}]"#
    );
    gives(
        &db,
        "c",
        &format!(r#"[{}, {{"$replaceWith": "$$ROOT"}}, {{"$project": {{"_id": 0, "n": 1}}}}]"#, unset),
        r#"[{"n":5},{"n":6}]"#
    );
    fails(
        &db,
        "c",
        r#"[{"$replaceWith": "$missing"}]"#,
        "$replaceRoot: $replaceWith needs a document, the expression gave null"
    );
    fails(
        &db,
        "c",
        r#"[{"$replaceRoot": {"newRoot": "$n"}}]"#,
        "$replaceRoot needs a document, the expression gave int"
    );
    fails(&db, "c", r#"[{"$replaceRoot": "$a"}]"#, "$replaceRoot takes {newRoot: expression}");
    fails(&db, "c", r#"[{"$replaceRoot": {}}]"#, "$replaceRoot takes {newRoot: expression}");
    fails(
        &db,
        "c",
        r#"[{"$replaceRoot": {"newRoot": "$a", "x": 1}}]"#,
        "$replaceRoot takes {newRoot: expression}"
    );
    fails(
        &db,
        "c",
        r#"[{"$replaceWith": {"$nope": 1}}]"#,
        "$replaceWith: unknown expression operator"
    );
}

#[test]
fn sort_by_count_counts_each_value_and_sorts_by_it() {
    let db = people();
    let found = aggregate(&db, "people", r#"[{"$sortByCount": "$city"}]"#).unwrap();
    assert_eq!(found.len(), 3);
    let Value::Document(top) = &found[2] else { panic!() };
    assert!(top.fields.get("count") == Some(&Value::Int(1)));
    assert!(top.fields.get("_id") == Some(&Value::String("kiev".into())));
    let counts: Vec<_> = found
        .iter()
        .map(|doc| {
            match doc {
                Value::Document(doc) => doc.fields.get("count").cloned(),
                _ => None,
            }
        })
        .collect();
    assert!(counts == [Some(Value::Int(2)), Some(Value::Int(2)), Some(Value::Int(1))]);
    gives(
        &db,
        "people",
        r#"[{"$sortByCount": {"$gte": ["$age", 30]}}]"#,
        r#"[{"_id":true,"count":3},{"_id":false,"count":2}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$unwind": "$tags"}, {"$sortByCount": "$tags"}, {"$limit": 1}]"#,
        r#"[{"_id":"b","count":3}]"#
    );
    fails(&db, "people", r#"[{"$sortByCount": {"$nope": 1}}]"#, "$sortByCount: unknown expression");
}

#[test]
fn a_match_and_limit_in_front_use_find_and_stop_early() {
    let mut db = Database::new();
    let docs: Vec<String> = (0..2000).map(|i| format!(r#"{{"n":{}}}"#, i)).collect();
    seed(&mut db, "c", &docs.iter().map(String::as_str).collect::<Vec<_>>());
    db.create_index("c", "n").unwrap();
    let found = aggregate(
        &db,
        "c",
        r#"[{"$match": {"n": {"$gte": 0}}}, {"$sort": {"n": -1}}, {"$limit": 3}, {"$project": {"_id": 0}}]"#
    ).unwrap();
    assert!(Value::Array(found) == parse(r#"[{"n":1999},{"n":1998},{"n":1997}]"#));
    let found = aggregate(
        &db,
        "c",
        r#"[{"$sort": {"n": 1}}, {"$skip": 10}, {"$limit": 2}, {"$project": {"_id": 0}}]"#
    ).unwrap();
    assert!(Value::Array(found) == parse(r#"[{"n":10},{"n":11}]"#));
}

#[test]
fn a_realistic_report() {
    let db = shop();
    let pipeline = format!(
        r#"[
        {{"$match": {{"qty": {{"$gte": 1}}}}}},
        {{"$addFields": {{"total": {{"$multiply": ["$qty", "$price"]}}}}}},
        {JOIN},
        {{"$unwind": {{"path": "$who", "preserveNullAndEmptyArrays": true}}}},
        {{"$group": {{"_id": "$item", "revenue": {{"$sum": "$total"}}, "buyers": {{"$addToSet": "$who.name"}}, "orders": {{"$sum": 1}}}}}},
        {{"$project": {{"item": "$_id", "_id": 0, "revenue": 1, "orders": 1, "buyers": {{"$size": "$buyers"}}, "avg": {{"$round": [{{"$divide": ["$revenue", "$orders"]}}, 1]}}}}}},
        {{"$sort": {{"revenue": -1}}}}
    ]"#,
        JOIN = JOIN
    );
    gives(
        &db,
        "orders",
        &pipeline,
        r#"[
        {"revenue":70,"orders":3,"buyers":3,"item":"ink","avg":23.3},
        {"revenue":54,"orders":4,"buyers":4,"item":"pen","avg":13.5},
        {"revenue":7.5,"orders":1,"buyers":0,"item":"cap","avg":7.5}
    ]"#
    );
}

#[test]
fn a_pipeline_works_under_a_read_role_request() {
    let db = people();
    let line =
        r#"{"cmd":"aggregate","collection":"people","pipeline":[{"$match":{"city":"oslo"}},{"$count":"n"}]}"#;
    let request = crate::protocol::request::Request::parse(line).unwrap();
    assert_eq!(request.needs(), crate::users::Role::Read);
    assert!(!request.is_write());
    let reply = crate::protocol::request::read(&db, &request);
    assert!(crate::document::json::document_to_json(&reply).contains(r#""docs":[{"n":2}]"#));
}

#[test]
fn readers_and_writers_of_two_collections_do_not_deadlock() {
    let mut db = Database::new();
    seed(&mut db, "a", &[r#"{"k":1}"#, r#"{"k":2}"#]);
    seed(&mut db, "b", &[r#"{"k":1}"#, r#"{"k":2}"#]);
    let db = Arc::new(db);
    let mut threads = Vec::new();
    for (from, to) in [
        ("a", "b"),
        ("b", "a"),
        ("a", "a"),
        ("b", "b"),
    ] {
        let db = db.clone();
        threads.push(
            thread::spawn(move || {
                let pipeline =
                    format!(r#"[{{"$lookup": {{"from": "{}", "localField": "k", "foreignField": "k", "as": "m"}}}}, {{"$count": "n"}}]"#, to);
                for _ in 0..60 {
                    aggregate(&db, from, &pipeline).unwrap();
                }
            })
        );
    }
    for name in ["a", "b"] {
        let db = db.clone();
        threads.push(
            thread::spawn(move || {
                for i in 0..120 {
                    let doc = Document::from_pairs(vec![("k", Value::Int(i % 3))]);
                    db.insert_in(name, doc).unwrap();
                }
            })
        );
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn documents_with_a_dollar_name_in_a_join_value_do_not_act_as_operators() {
    let mut db = Database::new();
    seed(&mut db, "a", &[r#"{"k":1}"#]);
    seed(&mut db, "b", &[r#"{"v":1}"#, r#"{"v":2}"#]);
    db.create_index("b", "v").unwrap();
    let pipeline =
        r#"[{"$set": {"k": {"$literal": {"$gt": 0}}}}, {"$lookup": {"from": "b", "localField": "k", "foreignField": "v", "as": "m"}}, {"$project": {"_id": 0, "m": {"$size": "$m"}}}]"#;
    gives(&db, "a", pipeline, r#"[{"m":0}]"#);
}

#[test]
fn borrowed_documents_are_copied_only_when_changed() {
    let db = people();
    let pipeline = Pipeline::parse(
        Some(&parse(r#"[{"$match": {"age": {"$gt": 20}}}, {"$sort": {"age": 1}}, {"$limit": 2}]"#))
    ).unwrap();
    let owned = run(&db, "people", &pipeline, |docs| {
        docs.map(|doc| matches!(doc.unwrap(), Cow::Owned(_))).collect::<Vec<_>>()
    }).unwrap();
    assert_eq!(owned, [false, false]);
}

mod stages;
mod writes;
