use super::*;

#[test]
fn match_can_compare_fields_with_expr() {
    let db = people();
    gives(
        &db,
        "people",
        r#"[{"$match": {"$expr": {"$gt": ["$age", 30]}}}, {"$count": "n"}]"#,
        r#"[{"n":2}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$match": {"city": "oslo", "$expr": {"$gt": ["$age", 30]}}}, {"$project": {"_id": 0, "name": 1}}]"#,
        r#"[{"name":"cyd"}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$match": {"$expr": {"$gt": ["$score", {"$divide": ["$age", 3]}]}}}, {"$count": "n"}]"#,
        r#"[{"n":1}]"#
    );
    fails(
        &db,
        "people",
        r#"[{"$match": {"$expr": {"$divide": ["$age", 0]}}}]"#,
        "$match: "
    );
    fails(&db, "people", r#"[{"$match": {"$expr": {"$nope": 1}}}]"#, "$match: unknown");
}

#[test]
fn facet_runs_each_pipeline_on_the_same_input() {
    let db = people();
    let pipeline =
        r#"[{"$match": {"age": {"$gte": 30}}}, {"$facet": {
            "n": [{"$count": "n"}],
            "names": [{"$sort": {"name": -1}}, {"$project": {"_id": 0, "name": 1}}],
            "none": [{"$match": {"age": 1}}],
            "byCity": [{"$group": {"_id": "$city", "n": {"$sum": 1}}}, {"$sort": {"_id": 1}}]
        }}]"#;
    let expected =
        r#"[{
            "byCity": [{"_id": "kiev", "n": 1}, {"_id": "oslo", "n": 2}],
            "n": [{"n": 3}],
            "names": [{"name": "eve"}, {"name": "cyd"}, {"name": "ann"}],
            "none": []
        }]"#;
    gives(&db, "people", pipeline, expected);
    gives(
        &db,
        "people",
        r#"[{"$match": {"age": 1}}, {"$facet": {"a": [{"$count": "n"}]}}]"#,
        r#"[{"a":[]}]"#
    );
    gives(&db, "people", r#"[{"$facet": {"a": []}}, {"$project": {"n": {"$size": "$a"}}}]"#, r#"[{"n":5}]"#);
}

#[test]
fn facet_specs_are_checked() {
    let db = people();
    fails(&db, "people", r#"[{"$facet": 1}]"#, "$facet: ");
    fails(&db, "people", r#"[{"$facet": {}}]"#, "$facet: $facet needs at least one");
    fails(&db, "people", r#"[{"$facet": {"a": 1}}]"#, "needs a list of stages");
    fails(&db, "people", r#"[{"$facet": {"a.b": []}}]"#, "not allowed as a field name");
    fails(&db, "people", r#"[{"$facet": {"$a": []}}]"#, "not allowed as a field name");
    fails(&db, "people", r#"[{"$facet": {"a": [{"$facet": {"b": []}}]}}]"#, "can't be inside a $facet");
    fails(&db, "people", r#"[{"$facet": {"a": [{"$out": "x"}]}}]"#, "can't be used inside");
    fails(&db, "people", r#"[{"$facet": {"a": [{"$nope": 1}]}}]"#, "$nope is not a supported");
}

#[test]
fn a_facet_output_is_limited_like_one_document() {
    let mut db = Database::new();
    let big = format!(r#"{{"s":"{}"}}"#, "x".repeat(1 << 20));
    seed(&mut db, "c", &vec![big.as_str(); 20]);
    fails(&db, "c", r#"[{"$facet": {"all": []}}]"#, "$facet: a value would be bigger than 16 MiB");
    gives(&db, "c", r#"[{"$facet": {"n": [{"$count": "n"}]}}]"#, r#"[{"n":[{"n":20}]}]"#);
}

#[test]
fn a_facet_with_a_lookup_reads_the_other_collection_without_holding_this_one() {
    let db = shop();
    let pipeline = format!(
        r#"[{{"$facet": {{"joined": [{}, {{"$match": {{"who": {{"$size": 0}}}}}}], "all": [{{"$count": "n"}}]}}}}, {{"$project": {{"all": 1, "n": {{"$size": "$joined"}}}}}}]"#,
        JOIN
    );
    let found = aggregate(&db, "orders", &pipeline).unwrap();
    assert_eq!(found.len(), 1);
    let json = crate::document::json::to_json(&found[0]);
    assert!(json.contains(r#""all":[{"n":6}]"#), "{}", json);
}

#[test]
fn bucket_counts_documents_between_boundaries() {
    let db = people();
    gives(
        &db,
        "people",
        r#"[{"$bucket": {"groupBy": "$age", "boundaries": [20, 30, 40], "default": "other"}}]"#,
        r#"[{"_id":20,"count":2},{"_id":30,"count":2},{"_id":"other","count":1}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$bucket": {"groupBy": "$age", "boundaries": [30, 50], "default": -1}}]"#,
        r#"[{"_id":-1,"count":2},{"_id":30,"count":3}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$bucket": {"groupBy": "$score", "boundaries": [0, 10, 100], "default": "none"}}]"#,
        r#"[{"_id":0,"count":1},{"_id":10,"count":2},{"_id":"none","count":2}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$match": {"age": 1}}, {"$bucket": {"groupBy": "$age", "boundaries": [0, 10]}}]"#,
        "[]"
    );
}

#[test]
fn bucket_output_uses_the_accumulators_of_group() {
    let db = people();
    gives(
        &db,
        "people",
        r#"[{"$sort": {"name": 1}}, {"$bucket": {"groupBy": "$age", "boundaries": [0, 30, 100],
            "output": {"names": {"$push": "$name"}, "total": {"$sum": "$age"}}}}]"#,
        r#"[{"_id":0,"names":["bob","dee"],"total":50},{"_id":30,"names":["ann","cyd","eve"],"total":105}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$bucket": {"groupBy": "$city", "boundaries": ["a", "n", "z"], "output": {"n": {"$count": {}}}}}]"#,
        r#"[{"_id":"a","n":1},{"_id":"n","n":4}]"#
    );
}

#[test]
fn bucket_specs_are_checked() {
    let db = people();
    let with = |spec: &str| format!(r#"[{{"$bucket": {}}}]"#, spec);
    let cases = [
        (r#"{"boundaries": [1, 2]}"#, "needs groupBy"),
        (r#"{"groupBy": "$age"}"#, "needs boundaries"),
        (r#"{"groupBy": "$age", "boundaries": [1]}"#, "at least two boundaries"),
        (r#"{"groupBy": "$age", "boundaries": [2, 1]}"#, "ascending"),
        (r#"{"groupBy": "$age", "boundaries": [1, 1]}"#, "ascending"),
        (r#"{"groupBy": "$age", "boundaries": [1, "a"]}"#, "one type"),
        (r#"{"groupBy": "$age", "boundaries": [null, 1]}"#, "a boundary is"),
        (r#"{"groupBy": "$age", "boundaries": [1, 5], "default": 3}"#, "outside the boundaries"),
        (r#"{"groupBy": "$age", "boundaries": [1, 5], "default": 1}"#, "outside the boundaries"),
        (r#"{"groupBy": "$age", "boundaries": [1, 5], "other": 1}"#, "not an option"),
        (r#"{"groupBy": "$age", "boundaries": [1, 5], "output": 1}"#, "output takes a document"),
        (r#"{"groupBy": "$age", "boundaries": [1, 5], "output": {"_id": {"$sum": 1}}}"#, "no _id"),
        (r#"{"groupBy": "$age", "boundaries": [1, 5], "output": {"a": 1}}"#, "needs one accumulator"),
        (r#"{"groupBy": "$age", "boundaries": [1, 5]}"#, "$bucket: a value is outside the boundaries"),
    ];
    for (spec, needle) in cases {
        fails(&db, "people", &with(spec), needle);
    }
    fails(&db, "people", r#"[{"$bucket": 1}]"#, "$bucket: ");
}

#[test]
fn bucket_auto_cuts_the_sorted_values_into_even_buckets() {
    let db = people();
    gives(
        &db,
        "people",
        r#"[{"$bucketAuto": {"groupBy": "$age", "buckets": 2}}]"#,
        r#"[{"_id":{"max":30,"min":25},"count":2},{"_id":{"max":40,"min":30},"count":3}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$sort": {"name": 1}}, {"$bucketAuto": {"groupBy": "$age", "buckets": 2, "output": {"names": {"$push": "$name"}}}}]"#,
        r#"[{"_id":{"max":30,"min":25},"names":["bob","dee"]},{"_id":{"max":40,"min":30},"names":["ann","cyd","eve"]}]"#
    );
}

#[test]
fn bucket_auto_keeps_equal_values_together_and_gives_fewer_buckets_if_it_must() {
    let db = people();
    gives(
        &db,
        "people",
        r#"[{"$bucketAuto": {"groupBy": "$age", "buckets": 3}}]"#,
        r#"[{"_id":{"max":30,"min":25},"count":2},{"_id":{"max":35,"min":30},"count":1},{"_id":{"max":40,"min":35},"count":2}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$bucketAuto": {"groupBy": "$age", "buckets": 10}}]"#,
        r#"[{"_id":{"max":30,"min":25},"count":2},{"_id":{"max":35,"min":30},"count":1},{"_id":{"max":40,"min":35},"count":1},{"_id":{"max":40,"min":40},"count":1}]"#
    );
    gives(
        &db,
        "people",
        r#"[{"$bucketAuto": {"groupBy": "$city", "buckets": 1}}]"#,
        r#"[{"_id":{"max":"rome","min":"kiev"},"count":5}]"#
    );
    gives(&db, "people", r#"[{"$match": {"age": 1}}, {"$bucketAuto": {"groupBy": "$age", "buckets": 3}}]"#, "[]");
}

#[test]
fn bucket_auto_specs_are_checked() {
    let db = people();
    let with = |spec: &str| format!(r#"[{{"$bucketAuto": {}}}]"#, spec);
    let cases = [
        (r#"{"groupBy": "$age"}"#, "needs buckets"),
        (r#"{"groupBy": "$age", "buckets": 0}"#, "needs buckets"),
        (r#"{"groupBy": "$age", "buckets": "2"}"#, "needs buckets"),
        (r#"{"buckets": 2}"#, "needs groupBy"),
        (r#"{"groupBy": "$age", "buckets": 2, "granularity": "R5"}"#, "granularity is not supported"),
        (r#"{"groupBy": "$age", "buckets": 2, "other": 1}"#, "not an option"),
    ];
    for (spec, needle) in cases {
        fails(&db, "people", &with(spec), needle);
    }
}

#[test]
fn bucket_stages_hold_a_limited_amount() {
    let mut db = Database::new();
    let big = format!(r#"{{"n":1,"s":"{}"}}"#, "x".repeat(1 << 20));
    seed(&mut db, "c", &vec![big.as_str(); 120]);
    fails(
        &db,
        "c",
        r#"[{"$bucketAuto": {"groupBy": "$n", "buckets": 2}}]"#,
        "$bucketAuto: would hold more than 100 MiB"
    );
    gives(
        &db,
        "c",
        r#"[{"$bucket": {"groupBy": "$n", "boundaries": [0, 2]}}]"#,
        r#"[{"_id":0,"count":120}]"#
    );
}

fn staff() -> Database {
    let mut db = Database::new();
    seed(
        &mut db,
        "staff",
        &[
            r#"{"name":"ann"}"#,
            r#"{"name":"bob","boss":"ann"}"#,
            r#"{"name":"cyd","boss":"bob"}"#,
            r#"{"name":"dee","boss":"bob"}"#,
            r#"{"name":"eve","boss":"cyd"}"#,
            r#"{"name":"fay","boss":"zed"}"#,
        ]
    );
    db
}

const UP: &str =
    r#"{"$graphLookup": {"from": "staff", "startWith": "$boss", "connectFromField": "boss", "connectToField": "name", "as": "chain"}}"#;

fn chain(db: &Database, pipeline: &str) -> Vec<String> {
    let found = aggregate(db, "staff", pipeline).unwrap();
    let Some(Value::Document(doc)) = found.first() else { panic!("no document") };
    let Some(Value::Array(chain)) = doc.fields.get("chain") else { panic!("no chain") };
    chain
        .iter()
        .map(|item| {
            match item {
                Value::Document(doc) => doc.text_field("name").unwrap(),
                _ => panic!("not a document"),
            }
        })
        .collect()
}

fn from_eve(stage: &str) -> String {
    format!(r#"[{{"$match": {{"name": "eve"}}}}, {}]"#, stage)
}

#[test]
fn graph_lookup_follows_the_links_level_by_level() {
    let db = staff();
    assert_eq!(chain(&db, &from_eve(UP)), ["cyd", "bob", "ann"]);
    gives(
        &db,
        "staff",
        &format!(
            r#"[{{"$match": {{"name": "eve"}}}}, {}, {{"$project": {{"_id": 0, "chain.name": 1}}}}]"#,
            UP
        ),
        r#"[{"chain":[{"name":"cyd"},{"name":"bob"},{"name":"ann"}]}]"#
    );
    let down =
        r#"{"$graphLookup": {"from": "staff", "startWith": "$name", "connectFromField": "name", "connectToField": "boss", "as": "chain"}}"#;
    assert_eq!(chain(&db, &format!(r#"[{{"$match": {{"name": "ann"}}}}, {}]"#, down)), ["bob", "cyd", "dee", "eve"]);
    assert_eq!(chain(&db, &format!(r#"[{{"$match": {{"name": "fay"}}}}, {}]"#, UP)), Vec::<String>::new());
}

#[test]
fn graph_lookup_depth_and_the_depth_field() {
    let db = staff();
    let with = |extra: &str| from_eve(&UP.replace(r#""as": "chain""#, &format!(r#""as": "chain"{}"#, extra)));
    assert_eq!(chain(&db, &with(r#", "maxDepth": 0"#)), ["cyd"]);
    assert_eq!(chain(&db, &with(r#", "maxDepth": 1"#)), ["cyd", "bob"]);
    assert_eq!(chain(&db, &with(r#", "maxDepth": 50"#)), ["cyd", "bob", "ann"]);
    let pipeline = format!(
        r#"{}, {{"$project": {{"_id": 0, "chain.name": 1, "chain.level": 1}}}}"#,
        &with(r#", "depthField": "level""#).trim_end_matches(']')
    );
    gives(
        &db,
        "staff",
        &format!("{}]", pipeline),
        r#"[{"chain":[{"level":0,"name":"cyd"},{"level":1,"name":"bob"},{"level":2,"name":"ann"}]}]"#
    );
}

#[test]
fn graph_lookup_start_with_a_list_a_filter_a_cycle_and_a_missing_collection() {
    let mut db = staff();
    let start = |spec: &str| format!(r#"[{{"$match": {{"name": "eve"}}}}, {{"$set": {{"s": ["cyd", "dee"]}}}}, {}]"#, spec);
    let from_list = UP.replace(r#""$boss""#, r#""$s""#);
    assert_eq!(chain(&db, &start(&from_list)), ["cyd", "dee", "bob", "ann"]);

    let restricted = UP.replace(
        r#""as": "chain""#,
        r#""as": "chain", "restrictSearchWithMatch": {"name": {"$ne": "bob"}}"#
    );
    assert_eq!(chain(&db, &from_eve(&restricted)), ["cyd"]);

    seed(&mut db, "loop", &[r#"{"name":"a","next":"b"}"#, r#"{"name":"b","next":"a"}"#]);
    let around =
        r#"[{"$match": {"name": "a"}}, {"$graphLookup": {"from": "loop", "startWith": "$next", "connectFromField": "next", "connectToField": "name", "as": "chain"}}]"#;
    let found = aggregate(&db, "loop", around).unwrap();
    let json = crate::document::json::to_json(&found[0]);
    assert_eq!(json.matches(r#""name""#).count(), 3, "{}", json);

    let nowhere = UP.replace(r#""from": "staff""#, r#""from": "nothing""#);
    assert_eq!(chain(&db, &from_eve(&nowhere)), Vec::<String>::new());
}

#[test]
fn graph_lookup_gives_the_same_answer_with_an_index() {
    let mut db = staff();
    let without = chain(&db, &from_eve(UP));
    assert!(db.create_index("staff", "name").unwrap());
    assert_eq!(chain(&db, &from_eve(UP)), without);
}

#[test]
fn graph_lookup_is_limited_in_depth_and_in_size() {
    let mut db = Database::new();
    let links: Vec<String> = (0..150)
        .map(|i| format!(r#"{{"at":{},"to":{}}}"#, i, i + 1))
        .collect();
    seed(&mut db, "chain", &links.iter().map(String::as_str).collect::<Vec<_>>());
    let walk = |extra: &str|
        format!(
            r#"[{{"$match": {{"at": 0}}}}, {{"$graphLookup": {{"from": "chain", "startWith": "$to", "connectFromField": "to", "connectToField": "at", "as": "c"{}}}}}, {{"$project": {{"_id": 0, "n": {{"$size": "$c"}}}}}}]"#,
            extra
        );
    fails(&db, "chain", &walk(""), "$graphLookup: went more than 100 levels deep");
    gives(&db, "chain", &walk(r#", "maxDepth": 5"#), r#"[{"n":6}]"#);
    gives(&db, "chain", &walk(r#", "maxDepth": 100"#), r#"[{"n":101}]"#);
    fails(&db, "chain", &walk(r#", "maxDepth": 101"#), "maxDepth is a whole number from 0 to 100");

    let big = format!(r#"{{"k":1,"s":"{}"}}"#, "x".repeat(1 << 20));
    seed(&mut db, "big", &vec![big.as_str(); 20]);
    let pipeline =
        r#"[{"$limit": 1}, {"$graphLookup": {"from": "big", "startWith": 1, "connectFromField": "nope", "connectToField": "k", "as": "c"}}]"#;
    fails(&db, "big", pipeline, "$graphLookup: a value would be bigger than 16 MiB");
}

#[test]
fn graph_lookup_specs_are_checked() {
    let db = staff();
    let base = [
        r#""from": "staff""#,
        r#""startWith": "$boss""#,
        r#""connectFromField": "boss""#,
        r#""connectToField": "name""#,
        r#""as": "chain""#,
    ];
    for skipped in 0..base.len() {
        let kept: Vec<&str> = base
            .iter()
            .enumerate()
            .filter(|(at, _)| *at != skipped)
            .map(|(_, text)| *text)
            .collect();
        let pipeline = format!(r#"[{{"$graphLookup": {{{}}}}}]"#, kept.join(","));
        fails(&db, "staff", &pipeline, "$graphLookup");
    }
    for (extra, needle) in [
        (r#""maxDepth": -1"#, "maxDepth"),
        (r#""maxDepth": "3""#, "maxDepth"),
        (r#""maxDepth": 1.5"#, "maxDepth"),
        (r#""depthField": 1"#, "depthField"),
        (r#""depthField": "$a""#, "not a field path"),
        (r#""restrictSearchWithMatch": 1"#, "restrictSearchWithMatch"),
        (r#""restrictSearchWithMatch": {"$bad": 1}"#, "unknown operator"),
        (r#""other": 1"#, "not an option"),
    ] {
        let pipeline = format!(r#"[{{"$graphLookup": {{{},{}}}}}]"#, base.join(","), extra);
        fails(&db, "staff", &pipeline, needle);
    }
    fails(&db, "staff", r#"[{"$graphLookup": 1}]"#, "$graphLookup: ");
}

fn joined_by_pipeline(db: &Database, lookup: &str, extra: &str) -> Vec<Value> {
    let pipeline = format!(
        r#"[{{"$match": {{"cust": {{"$exists": true}}}}}}, {{"$sort": {{"_id": 1}}}}, {{"$lookup": {}}}{}]"#,
        lookup,
        extra
    );
    aggregate(db, "orders", &pipeline).unwrap()
}

#[test]
fn lookup_with_a_pipeline_and_let_joins_on_an_expression() {
    let db = shop();
    let lookup =
        r#"{"from": "custs", "let": {"c": "$cust"}, "pipeline": [{"$match": {"$expr": {"$eq": ["$cid", "$$c"]}}}, {"$sort": {"name": 1}}, {"$project": {"_id": 0, "name": 1}}], "as": "who"}"#;
    let found = joined_by_pipeline(&db, lookup, r#", {"$project": {"item": 1, "who": 1, "_id": 0}}"#);
    let expected = parse(
        r#"[
        {"item":"pen","who":[{"name":"ann"},{"name":"ann again"}]},
        {"item":"ink","who":[{"name":"bob"}]},
        {"item":"ink","who":[{"name":"ann"},{"name":"ann again"}]},
        {"item":"pen","who":[{"name":"cyd"}]},
        {"item":"cap","who":[]}
    ]"#
    );
    assert!(Value::Array(found) == expected);
}

#[test]
fn lookup_pipeline_variables_can_be_documents_and_are_values_not_paths() {
    let db = shop();
    let lookup =
        r#"{"from": "custs", "let": {"o": "$$ROOT"}, "pipeline": [{"$match": {"$expr": {"$eq": ["$cid", "$$o.cust"]}}}, {"$count": "n"}], "as": "n"}"#;
    let found = joined_by_pipeline(&db, lookup, r#", {"$project": {"_id": 0, "n": 1}}"#);
    let counts: Vec<String> = found.iter().map(crate::document::json::to_json).collect();
    assert_eq!(
        counts,
        [r#"{"n":[{"n":2}]}"#, r#"{"n":[{"n":1}]}"#, r#"{"n":[{"n":2}]}"#, r#"{"n":[{"n":1}]}"#, r#"{"n":[]}"#]
    );

    let mut db = Database::new();
    seed(&mut db, "a", &[r#"{"k":1}"#]);
    seed(&mut db, "b", &[r#"{"v":1}"#]);
    let pipeline =
        r#"[{"$set": {"s": {"$literal": "$notapath"}}}, {"$lookup": {"from": "b", "let": {"s": "$s"}, "pipeline": [{"$project": {"_id": 0, "got": "$$s", "twice": {"$concat": ["$$s", "!"]}}}], "as": "m"}}, {"$project": {"_id": 0, "m": 1}}]"#;
    gives(&db, "a", pipeline, r#"[{"m":[{"got":"$notapath","twice":"$notapath!"}]}]"#);
}

#[test]
fn a_variable_is_read_in_expressions_and_not_in_the_filter_of_a_match() {
    let db = shop();
    let plain =
        r#"{"from": "custs", "let": {"c": "$cust"}, "pipeline": [{"$match": {"name": "$$c"}}, {"$project": {"_id": 0, "name": 1}}], "as": "who"}"#;
    let found = joined_by_pipeline(&db, plain, r#", {"$project": {"who": 1, "_id": 0}}"#);
    assert!(Value::Array(found) == parse(r#"[{"who":[]},{"who":[]},{"who":[]},{"who":[]},{"who":[]}]"#));

    let mut db = Database::new();
    seed(&mut db, "a", &[r#"{"k":"$$k"}"#]);
    seed(&mut db, "b", &[r#"{"name":"$$k","other":1}"#, r#"{"name":"x","other":2}"#]);
    let literal =
        r#"[{"$lookup": {"from": "b", "let": {"k": "$k"}, "pipeline": [{"$match": {"name": "$$k"}}, {"$project": {"_id": 0, "other": 1}}], "as": "m"}}, {"$project": {"_id": 0, "m": 1}}]"#;
    gives(&db, "a", literal, r#"[{"m":[{"other":1}]}]"#);

    let nested =
        r#"[{"$lookup": {"from": "b", "let": {"k": "x"}, "pipeline": [{"$sort": {"name": 1}}, {"$lookup": {"from": "b", "let": {"k": "$name"}, "pipeline": [{"$match": {"$expr": {"$eq": ["$name", "$$k"]}}}, {"$project": {"_id": 0, "other": 1}}], "as": "in"}}, {"$project": {"_id": 0, "in": 1}}], "as": "m"}}, {"$project": {"_id": 0, "m": 1}}]"#;
    gives(&db, "a", nested, r#"[{"m":[{"in":[{"other":1}]},{"in":[{"other":2}]}]}]"#);
}

#[test]
fn lookup_with_a_pipeline_and_no_variables_is_the_same_for_every_document() {
    let db = shop();
    let lookup =
        r#"{"from": "custs", "pipeline": [{"$match": {"vip": true}}, {"$project": {"_id": 0, "name": 1}}], "as": "vips"}"#;
    let found = joined_by_pipeline(&db, lookup, r#", {"$limit": 2}, {"$project": {"vips": 1, "_id": 0}}"#);
    let expected = parse(r#"[{"vips":[{"name":"ann"}]},{"vips":[{"name":"ann"}]}]"#);
    assert!(Value::Array(found) == expected);
}

#[test]
fn lookup_pipelines_can_hold_lookups_and_the_variables_reach_into_them() {
    let db = shop();
    let lookup =
        r#"{"from": "custs", "let": {"c": "$cust"}, "pipeline": [{"$match": {"$expr": {"$eq": ["$cid", "$$c"]}}}, {"$lookup": {"from": "orders", "localField": "cid", "foreignField": "cust", "as": "o"}}, {"$project": {"_id": 0, "name": 1, "n": {"$size": "$o"}}}, {"$sort": {"name": 1}}], "as": "who"}"#;
    let found = joined_by_pipeline(&db, lookup, r#", {"$limit": 2}, {"$project": {"who": 1, "_id": 0}}"#);
    let expected = parse(
        r#"[{"who":[{"n":2,"name":"ann"},{"n":2,"name":"ann again"}]},{"who":[{"n":1,"name":"bob"}]}]"#
    );
    assert!(Value::Array(found) == expected);
}

#[test]
fn lookup_pipeline_specs_are_checked() {
    let db = shop();
    let with = |spec: &str| format!(r#"[{{"$lookup": {}}}]"#, spec);
    let cases = [
        (r#"{"pipeline": [], "as": "x"}"#, "$lookup needs from"),
        (r#"{"from": "custs", "pipeline": []}"#, "$lookup needs as"),
        (r#"{"from": "custs", "pipeline": 1, "as": "x"}"#, "a pipeline is a list of stages"),
        (r#"{"from": "custs", "pipeline": [1], "as": "x"}"#, "each stage is a document"),
        (r#"{"from": "custs", "pipeline": [{"$nope": 1}], "as": "x"}"#, "$nope is not a supported"),
        (r#"{"from": "custs", "pipeline": [{"$out": "x"}], "as": "x"}"#, "can't be used inside"),
        (r#"{"from": "custs", "pipeline": [{"$match": {"$expr": "$$zzz"}}], "as": "x"}"#, "unknown variable $$zzz"),
        (r#"{"from": "custs", "let": {"A": 1}, "pipeline": [], "as": "x"}"#, "not a variable name"),
        (r#"{"from": "custs", "let": {"a b": 1}, "pipeline": [], "as": "x"}"#, "not a variable name"),
        (r#"{"from": "custs", "let": 1, "pipeline": [], "as": "x"}"#, "let in $lookup takes a document"),
        (r#"{"from": "custs", "let": {"a": {"$nope": 1}}, "pipeline": [], "as": "x"}"#, "unknown expression operator"),
        (r#"{"from": "custs", "let": {"a": 1}, "as": "x"}"#, "needs a pipeline"),
        (r#"{"from": "custs", "pipeline": [], "as": "x", "other": 1}"#, "not supported in $lookup with a pipeline"),
    ];
    for (spec, needle) in cases {
        fails(&db, "orders", &with(spec), needle);
    }
}

#[test]
fn an_error_in_a_variable_expression_names_the_stage() {
    let db = shop();
    let lookup =
        r#"{"from": "custs", "let": {"c": {"$divide": ["$qty", 0]}}, "pipeline": [], "as": "x"}"#;
    fails(&db, "orders", &format!(r#"[{{"$lookup": {}}}]"#, lookup), "$lookup: ");
}

#[test]
fn the_new_stages_that_read_other_collections_do_not_deadlock_with_writers() {
    let mut db = Database::new();
    seed(&mut db, "a", &[r#"{"k":1,"n":2}"#, r#"{"k":2,"n":1}"#]);
    seed(&mut db, "b", &[r#"{"k":1,"n":2}"#, r#"{"k":2,"n":1}"#]);
    let db = Arc::new(db);
    let mut threads = Vec::new();
    for (from, to) in [("a", "b"), ("b", "a"), ("a", "a"), ("b", "b")] {
        let db = db.clone();
        threads.push(
            thread::spawn(move || {
                let pipelines = [
                    format!(
                        r#"[{{"$facet": {{"j": [{{"$lookup": {{"from": "{}", "localField": "k", "foreignField": "k", "as": "m"}}}}], "n": [{{"$count": "n"}}]}}}}]"#,
                        to
                    ),
                    format!(
                        r#"[{{"$lookup": {{"from": "{}", "let": {{"k": "$k"}}, "pipeline": [{{"$match": {{"$expr": {{"$eq": ["$k", "$$k"]}}}}}}], "as": "m"}}}}]"#,
                        to
                    ),
                    format!(
                        r#"[{{"$graphLookup": {{"from": "{}", "startWith": "$n", "connectFromField": "n", "connectToField": "k", "as": "g"}}}}]"#,
                        to
                    ),
                ];
                for _ in 0..30 {
                    for pipeline in &pipelines {
                        aggregate(&db, from, pipeline).unwrap();
                    }
                }
            })
        );
    }
    for name in ["a", "b"] {
        let db = db.clone();
        threads.push(
            thread::spawn(move || {
                for i in 0..120 {
                    let doc = Document::from_pairs(
                        vec![("k", Value::Int(i % 3)), ("n", Value::Int((i + 1) % 3))]
                    );
                    db.insert_in(name, doc).unwrap();
                }
            })
        );
    }
    for thread in threads {
        thread.join().unwrap();
    }
}
