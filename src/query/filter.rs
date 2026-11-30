use std::cmp::Ordering;

use crate::document::document::Document;
use crate::document::value::Value;

pub fn matches(doc: &Document, filter: &Document) -> Result<bool, String> {
    for (key, condition) in &filter.fields {
        let ok = match key.as_str() {
            "$and" => {
                let mut all = true;
                for sub in sub_filters("$and", condition)? {
                    if !matches(doc, sub)? {
                        all = false;
                        break;
                    }
                }
                all
            }
            "$or" => {
                let mut any = false;
                for sub in sub_filters("$or", condition)? {
                    if matches(doc, sub)? {
                        any = true;
                        break;
                    }
                }
                any
            }
            name if name.starts_with('$') => {
                return Err(format!("unknown operator {}", name));
            }
            name => field_matches(doc.get_path(name), condition)?,
        };

        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

// Checks the shape of a filter without a document, so a bad filter is an
// error even when an index says nothing can match.
pub fn validate(filter: &Document) -> Result<(), String> {
    for (key, condition) in &filter.fields {
        match key.as_str() {
            "$and" | "$or" => {
                for sub in sub_filters(key, condition)? {
                    validate(sub)?;
                }
            }
            name if name.starts_with('$') => {
                return Err(format!("unknown operator {}", name));
            }
            _ => {
                let Value::Document(ops) = condition else {
                    continue;
                };
                if !is_operator_doc(ops) {
                    continue;
                }
                for (op, arg) in &ops.fields {
                    match op.as_str() {
                        "$gt" | "$gte" | "$lt" | "$lte" | "$ne" => {}
                        "$in" if matches!(arg, Value::Array(_)) => {}
                        "$in" => {
                            return Err(String::from("$in needs an array"));
                        }
                        _ => {
                            return Err(format!("unknown operator {}", op));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn sub_filters<'a>(op: &str, condition: &'a Value) -> Result<Vec<&'a Document>, String> {
    let Value::Array(items) = condition else {
        return Err(format!("{} needs an array", op));
    };

    items
        .iter()
        .map(|item| {
            match item {
                Value::Document(doc) => Ok(doc),
                _ => Err(format!("{} items must be documents", op)),
            }
        })
        .collect()
}

fn field_matches(field: Option<&Value>, condition: &Value) -> Result<bool, String> {
    match condition {
        Value::Document(ops) if is_operator_doc(ops) => {
            for (op, arg) in &ops.fields {
                if !apply_operator(op, field, arg)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(field.is_some_and(|value| value.equals(condition))),
    }
}

pub fn is_operator_doc(doc: &Document) -> bool {
    !doc.fields.is_empty() && doc.fields.keys().all(|key| key.starts_with('$'))
}

fn apply_operator(op: &str, field: Option<&Value>, arg: &Value) -> Result<bool, String> {
    match op {
        "$gt" => Ok(compare_is(field, arg, |o| o == Ordering::Greater)),
        "$gte" => Ok(compare_is(field, arg, |o| o != Ordering::Less)),
        "$lt" => Ok(compare_is(field, arg, |o| o == Ordering::Less)),
        "$lte" => Ok(compare_is(field, arg, |o| o != Ordering::Greater)),
        "$ne" => Ok(!field.is_some_and(|value| value.equals(arg))),
        "$in" =>
            match arg {
                Value::Array(items) => {
                    Ok(field.is_some_and(|value| items.iter().any(|item| value.equals(item))))
                }
                _ => Err(String::from("$in needs an array")),
            }
        _ => Err(format!("unknown operator {}", op)),
    }
}

fn compare_is(field: Option<&Value>, arg: &Value, test: fn(Ordering) -> bool) -> bool {
    field.and_then(|value| value.compare(arg)).is_some_and(test)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn op(name: &str, value: Value) -> Value {
        Value::Document(Document::from_pairs(vec![(name, value)]))
    }

    fn person() -> Document {
        Document::from_pairs(vec![("name", s("Dylan")), ("age", Value::Int(25))])
    }

    fn check(filter: Vec<(&str, Value)>) -> bool {
        matches(&person(), &Document::from_pairs(filter)).unwrap()
    }

    #[test]
    fn empty_filter_matches_everything() {
        assert!(check(vec![]));
    }

    #[test]
    fn equality() {
        assert!(check(vec![("name", s("Dylan"))]));
        assert!(!check(vec![("name", s("Sam"))]));
        assert!(check(vec![("name", s("Dylan")), ("age", Value::Int(25))]));
        assert!(!check(vec![("name", s("Dylan")), ("age", Value::Int(26))]));
    }

    #[test]
    fn missing_field_never_matches() {
        assert!(!check(vec![("height", Value::Int(180))]));
        assert!(!check(vec![("height", op("$gt", Value::Int(1)))]));
        assert!(!check(vec![("height", op("$in", Value::Array(vec![Value::Int(1)])))]));
    }

    #[test]
    fn int_and_float_compare_as_numbers() {
        assert!(check(vec![("age", Value::Float(25.0))]));
        assert!(check(vec![("age", op("$gt", Value::Float(24.5)))]));
    }

    #[test]
    fn comparison_operators() {
        assert!(check(vec![("age", op("$gt", Value::Int(18)))]));
        assert!(!check(vec![("age", op("$gt", Value::Int(25)))]));
        assert!(check(vec![("age", op("$gte", Value::Int(25)))]));
        assert!(check(vec![("age", op("$lt", Value::Int(30)))]));
        assert!(!check(vec![("age", op("$lt", Value::Int(25)))]));
        assert!(check(vec![("age", op("$lte", Value::Int(25)))]));
        assert!(!check(vec![("age", op("$lte", Value::Int(24)))]));
    }

    #[test]
    fn several_operators_on_one_field_must_all_hold() {
        let range = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(18)), ("$lt", Value::Int(30))])
        );
        assert!(check(vec![("age", range)]));

        let too_narrow = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(18)), ("$lt", Value::Int(20))])
        );
        assert!(!check(vec![("age", too_narrow)]));
    }

    #[test]
    fn comparing_a_string_with_a_number_does_not_match() {
        assert!(!check(vec![("name", op("$gt", Value::Int(1)))]));
    }

    #[test]
    fn in_and_ne() {
        let ages = Value::Array(vec![Value::Int(20), Value::Int(25)]);
        assert!(check(vec![("age", op("$in", ages))]));

        let other_ages = Value::Array(vec![Value::Int(20), Value::Int(30)]);
        assert!(!check(vec![("age", op("$in", other_ages))]));

        assert!(check(vec![("name", op("$ne", s("Sam")))]));
        assert!(!check(vec![("name", op("$ne", s("Dylan")))]));
        assert!(check(vec![("height", op("$ne", Value::Int(1)))]));
    }

    #[test]
    fn and_or() {
        let young = Value::Document(Document::from_pairs(vec![("age", op("$lt", Value::Int(18)))]));
        let dylan = Value::Document(Document::from_pairs(vec![("name", s("Dylan"))]));
        let adult = Value::Document(
            Document::from_pairs(vec![("age", op("$gte", Value::Int(18)))])
        );

        assert!(check(vec![("$or", Value::Array(vec![young.clone(), dylan.clone()]))]));
        assert!(!check(vec![("$and", Value::Array(vec![young, dylan.clone()]))]));
        assert!(check(vec![("$and", Value::Array(vec![adult, dylan]))]));
    }

    #[test]
    fn bad_filters_are_errors() {
        let doc = person();

        let unknown = Document::from_pairs(vec![("age", op("$nope", Value::Int(1)))]);
        assert!(matches(&doc, &unknown).is_err());

        let top_level = Document::from_pairs(vec![("$nope", Value::Int(1))]);
        assert!(matches(&doc, &top_level).is_err());

        let not_array = Document::from_pairs(vec![("$and", Value::Int(1))]);
        assert!(matches(&doc, &not_array).is_err());

        let not_docs = Document::from_pairs(vec![("$or", Value::Array(vec![Value::Int(1)]))]);
        assert!(matches(&doc, &not_docs).is_err());

        let in_not_array = Document::from_pairs(vec![("age", op("$in", Value::Int(1)))]);
        assert!(matches(&doc, &in_not_array).is_err());
    }

    #[test]
    fn validate_accepts_good_filters_and_rejects_bad_ones() {
        let nested = Value::Array(
            vec![Value::Document(Document::from_pairs(vec![("age", op("$gt", Value::Int(1)))]))]
        );
        let good = Document::from_pairs(
            vec![("name", s("Dylan")), ("age", op("$in", Value::Array(vec![]))), ("$and", nested)]
        );
        assert!(validate(&good).is_ok());
        assert!(validate(&Document::new()).is_ok());

        let bad_nested = Value::Array(
            vec![Value::Document(Document::from_pairs(vec![("age", op("$nope", Value::Int(1)))]))]
        );
        let bad = [
            Document::from_pairs(vec![("$nope", Value::Int(1))]),
            Document::from_pairs(vec![("age", op("$nope", Value::Int(1)))]),
            Document::from_pairs(vec![("age", op("$in", Value::Int(1)))]),
            Document::from_pairs(vec![("$and", Value::Int(1))]),
            Document::from_pairs(vec![("$or", Value::Array(vec![Value::Int(1)]))]),
            Document::from_pairs(vec![("$or", bad_nested)]),
        ];
        for filter in &bad {
            assert!(validate(filter).is_err());
        }
    }

    fn address(city: &str, zip: i64) -> Value {
        let city = Document::from_pairs(vec![("name", s(city)), ("zip", Value::Int(zip))]);
        Value::Document(Document::from_pairs(vec![("city", Value::Document(city))]))
    }

    fn with_address() -> Document {
        Document::from_pairs(vec![("name", s("Dylan")), ("address", address("Leeds", 10))])
    }

    fn found(doc: &Document, filter: Vec<(&str, Value)>) -> bool {
        matches(doc, &Document::from_pairs(filter)).unwrap()
    }

    #[test]
    fn paths_in_filters() {
        let doc = with_address();
        assert!(found(&doc, vec![("address.city.name", s("Leeds"))]));
        assert!(!found(&doc, vec![("address.city.name", s("York"))]));
        assert!(found(&doc, vec![("address.city.zip", op("$gt", Value::Int(5)))]));
        assert!(!found(&doc, vec![("address.city.zip", op("$gt", Value::Int(10)))]));
        assert!(
            found(&doc, vec![("address.city.zip", op("$in", Value::Array(vec![Value::Int(10)])))])
        );
        assert!(found(&doc, vec![("address.city.name", op("$ne", s("York")))]));
        assert!(found(&doc, vec![("name", s("Dylan")), ("address.city.zip", Value::Int(10))]));
        assert!(!found(&doc, vec![("name", s("Sam")), ("address.city.zip", Value::Int(10))]));
    }

    #[test]
    fn a_path_that_leads_nowhere_never_matches() {
        let doc = with_address();
        assert!(!found(&doc, vec![("address.country", s("UK"))]));
        assert!(!found(&doc, vec![("name.first", s("Dylan"))]));
        assert!(!found(&doc, vec![("address.city.name.x", s("Leeds"))]));
        assert!(!found(&doc, vec![("address.country", op("$gt", Value::Int(0)))]));
        // $ne matches a missing field, as it does without a path
        assert!(found(&doc, vec![("address.country", op("$ne", s("UK")))]));
    }

    #[test]
    fn a_whole_document_still_matches_as_a_value() {
        let doc = with_address();
        assert!(found(&doc, vec![("address", address("Leeds", 10))]));
        assert!(!found(&doc, vec![("address", address("Leeds", 11))]));
    }

    #[test]
    fn paths_inside_and_or() {
        let doc = with_address();
        let leeds = Value::Document(Document::from_pairs(vec![("address.city.name", s("Leeds"))]));
        let york = Value::Document(Document::from_pairs(vec![("address.city.name", s("York"))]));
        assert!(found(&doc, vec![("$or", Value::Array(vec![york.clone(), leeds.clone()]))]));
        assert!(!found(&doc, vec![("$and", Value::Array(vec![york, leeds]))]));
    }
}
