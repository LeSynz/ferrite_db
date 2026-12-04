use super::filter::is_operator_doc;
use crate::document::document::Document;
use crate::document::value::Value;
use crate::error::Error;

// {"name": "a", "address.city": "b"} gives {"name": "a", "address": {"city": "b"}}
pub fn seed(filter: &Document) -> Result<Document, Error> {
    let mut doc = Document::new();
    add_equalities(&mut doc, filter)?;
    Ok(doc)
}

fn add_equalities(doc: &mut Document, filter: &Document) -> Result<(), Error> {
    for (key, condition) in &filter.fields {
        if key == "$and" || key == "$or" {
            if let Value::Array(subs) = condition {
                // with one filter in it a $or says the same as a $and
                if key == "$and" || subs.len() == 1 {
                    for sub in subs {
                        if let Value::Document(sub) = sub {
                            add_equalities(doc, sub)?;
                        }
                    }
                }
            }
            continue;
        }
        if key.starts_with('$') {
            continue;
        }
        let condition = match condition {
            Value::Document(ops) if is_operator_doc(ops) => {
                match ops.fields.get("$eq") {
                    Some(wanted) => wanted,
                    None => {
                        continue;
                    }
                }
            }
            // a pattern to match, so it says nothing about what the new document holds
            Value::Regex(_) => {
                continue;
            }
            plain => plain,
        };

        // the same thing asked twice is fine, two different things are not a document
        if let Some(existing) = doc.get_path(key) {
            if existing.equals(condition) {
                continue;
            }
            return Err(clash(key));
        }
        doc.set_path(key, condition.clone()).map_err(|_| clash(key))?;
    }
    Ok(())
}

fn clash(key: &str) -> Error {
    Error::invalid(
        format!("an upsert can't make a document from the filter, {} clashes with another condition", key)
    )
}

pub fn for_insert(update: &Document) -> Option<Document> {
    let Some(Value::Document(only)) = update.fields.get("$setOnInsert") else {
        return None;
    };
    let mut set = match update.fields.get("$set") {
        None => Document::new(),
        Some(Value::Document(set)) => set.clone(),
        Some(_) => {
            return None;
        }
    };
    for (name, value) in &only.fields {
        set.fields.insert(name, value.clone());
    }

    let mut insert = update.clone();
    insert.fields.remove("$setOnInsert");
    insert.fields.insert("$set", Value::Document(set));
    Some(insert)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::json::{ from_json, to_json };

    fn json(text: &str) -> Document {
        let Value::Document(doc) = from_json(text).unwrap() else { panic!("not a document") };
        doc
    }

    fn seeded(filter: &str) -> String {
        to_json(&Value::Document(seed(&json(filter)).unwrap()))
    }

    #[test]
    fn a_seed_is_the_equalities_of_the_filter() {
        assert_eq!(seeded(r#"{}"#), "{}");
        assert_eq!(seeded(r#"{"a":1,"b":"x"}"#), r#"{"a":1,"b":"x"}"#);
        assert_eq!(seeded(r#"{"a.b":1,"a.c":2}"#), r#"{"a":{"b":1,"c":2}}"#);
        assert_eq!(seeded(r#"{"a":{"b":1}}"#), r#"{"a":{"b":1}}"#);
        assert_eq!(seeded(r#"{"a":null,"t":[1,2]}"#), r#"{"a":null,"t":[1,2]}"#);
        assert_eq!(
            seeded(r#"{"$and":[{"a":1},{"b":2,"$and":[{"c":3}]}]}"#),
            r#"{"a":1,"b":2,"c":3}"#
        );
        assert_eq!(seeded(r#"{"a":{"$gt":1},"b":{"$in":[1,2]},"c":3}"#), r#"{"c":3}"#);
        assert_eq!(seeded(r#"{"$or":[{"a":1},{"b":2}],"c":3}"#), r#"{"c":3}"#);
        assert_eq!(seeded(r#"{"a":{"$not":{"$gt":1}}}"#), "{}");
        assert_eq!(seeded(r#"{"a":1,"$and":[{"a":1}]}"#), r#"{"a":1}"#);
    }

    #[test]
    fn eq_and_a_or_of_one_filter_are_seeded_too() {
        assert_eq!(seeded(r#"{"a":{"$eq":5}}"#), r#"{"a":5}"#);
        assert_eq!(seeded(r#"{"a":{"$eq":5,"$gt":1},"b":{"$gt":1}}"#), r#"{"a":5}"#);
        assert_eq!(seeded(r#"{"a.b":{"$eq":"x"}}"#), r#"{"a":{"b":"x"}}"#);
        assert_eq!(seeded(r#"{"$or":[{"a":1,"b":{"$eq":2}}]}"#), r#"{"a":1,"b":2}"#);
        assert_eq!(seeded(r#"{"$or":[{"$and":[{"a":1},{"b":2}]}]}"#), r#"{"a":1,"b":2}"#);
        assert_eq!(seeded(r#"{"$or":[{"a":1},{"b":2}]}"#), "{}");
        assert_eq!(seeded(r#"{"a":1,"$and":[{"a":{"$eq":1.0}}]}"#), r#"{"a":1}"#);
        assert!(seed(&json(r#"{"a":1,"$or":[{"a":{"$eq":2}}]}"#)).is_err());
    }

    #[test]
    fn a_regex_condition_is_a_pattern_and_seeds_nothing_but_an_eq_of_one_does() {
        let pattern = r#"{"$regularExpression":{"pattern":"^ab","options":""}}"#;
        assert_eq!(seeded(&format!(r#"{{"a":{},"b":1}}"#, pattern)), r#"{"b":1}"#);
        assert_eq!(
            seeded(&format!(r#"{{"a":{{"$eq":{}}}}}"#, pattern)),
            format!(r#"{{"a":{}}}"#, pattern)
        );
    }

    #[test]
    fn conditions_that_cannot_both_be_in_one_document_are_an_error() {
        for filter in [
            r#"{"a":1,"$and":[{"a":2}]}"#,
            r#"{"a":1,"a.b":2}"#,
            r#"{"a.b":2,"a":1}"#,
            r#"{"a":{"b":1},"a.b":2}"#,
            r#"{"a.$":1}"#,
        ] {
            assert!(seed(&json(filter)).is_err(), "{}", filter);
        }
    }

    #[test]
    fn set_on_insert_becomes_a_set_for_a_document_that_is_made() {
        let merged = for_insert(
            &json(r#"{"$setOnInsert":{"a":1,"b.c":2},"$inc":{"n":1}}"#)
        ).unwrap();
        assert_eq!(to_json(&Value::Document(merged)), r#"{"$inc":{"n":1},"$set":{"a":1,"b.c":2}}"#);
        let merged = for_insert(&json(r#"{"$setOnInsert":{"a":1},"$set":{"x":0}}"#)).unwrap();
        assert_eq!(to_json(&Value::Document(merged)), r#"{"$set":{"a":1,"x":0}}"#);
        assert!(for_insert(&json(r#"{"$set":{"a":1}}"#)).is_none());
    }
}
