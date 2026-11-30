use std::cmp::Ordering;

use crate::error::Error;
use crate::document::document::Document;
use crate::document::value::Value;
use std::sync::Arc;

use regex::Regex;

use super::pattern;

pub fn matches(doc: &Document, filter: &Document) -> Result<bool, Error> {
    for (key, condition) in &filter.fields {
        let ok = match key {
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
                return Err(Error::invalid(format!("unknown operator {}", name)));
            }
            name => doc.with_values(name, |values| field_matches(values, condition))?,
        };

        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

// Checks the shape of a filter without a document, so a bad filter is an
// error even when an index says nothing can match.
pub fn validate(filter: &Document) -> Result<(), Error> {
    for (key, condition) in &filter.fields {
        match key {
            "$and" | "$or" => {
                for sub in sub_filters(key, condition)? {
                    validate(sub)?;
                }
            }
            name if name.starts_with('$') => {
                return Err(Error::invalid(format!("unknown operator {}", name)));
            }
            _ => {
                if let Value::Document(ops) = condition {
                    if is_operator_doc(ops) {
                        validate_operators(ops)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_operators(ops: &Document) -> Result<(), Error> {
    for (op, arg) in &ops.fields {
        match (op, arg) {
            ("$gt" | "$gte" | "$lt" | "$lte" | "$ne", _) => {}
            ("$in" | "$nin", Value::Array(items)) => {
                for item in items {
                    regex_item(item)?;
                }
            }
            ("$all", Value::Array(_)) => {}
            ("$in" | "$nin" | "$all", _) => {
                return Err(Error::invalid(format!("{} needs an array", op)));
            }
            ("$exists", Value::Bool(_)) => {}
            ("$exists", _) => {
                return Err(Error::invalid("$exists needs true or false"));
            }
            ("$not", Value::Document(inner)) if is_operator_doc(inner) => {
                validate_operators(inner)?;
            }
            ("$not", _) => {
                return Err(Error::invalid("$not needs a document of operators"));
            }
            ("$mod", Value::Array(pair)) if
                matches!(pair.as_slice(), [Value::Int(d), Value::Int(_)] if *d != 0)
            => {}
            ("$mod", _) => {
                return Err(
                    Error::invalid("$mod needs [divisor, remainder], whole numbers, divisor not 0")
                );
            }
            ("$type", names) => {
                type_names(names)?;
            }
            ("$regex", Value::String(pattern)) => {
                pattern::compile(pattern, regex_options(ops)?)?;
            }
            ("$regex", _) => {
                return Err(Error::invalid("$regex needs a string"));
            }
            ("$options", _) if !ops.fields.contains_key("$regex") => {
                return Err(Error::invalid("$options is for $regex"));
            }
            ("$options", _) => {
                regex_options(ops)?;
            }
            ("$size", Value::Int(n)) if *n >= 0 => {}
            ("$size", _) => {
                return Err(Error::invalid("$size needs a whole number, 0 or more"));
            }
            ("$elemMatch", Value::Document(cond)) => {
                if is_operator_doc(cond) {
                    validate_operators(cond)?;
                } else {
                    validate(cond)?;
                }
            }
            ("$elemMatch", _) => {
                return Err(Error::invalid("$elemMatch needs a document"));
            }
            _ => {
                return Err(Error::invalid(format!("unknown operator {}", op)));
            }
        }
    }
    Ok(())
}

fn sub_filters<'a>(op: &str, condition: &'a Value) -> Result<Vec<&'a Document>, Error> {
    let Value::Array(items) = condition else {
        return Err(Error::invalid(format!("{} needs an array", op)));
    };
    // MongoDB refuses these as well, and what an empty one should mean is not clear
    if items.is_empty() {
        return Err(Error::invalid(format!("{} needs at least one filter", op)));
    }

    items
        .iter()
        .map(|item| {
            match item {
                Value::Document(doc) => Ok(doc),
                _ => Err(Error::invalid(format!("{} items must be documents", op))),
            }
        })
        .collect()
}

// `values` is what the field's path leads to, none if it leads nowhere. A value
// that is an array is also tried element by element, so {"tags": "red"} finds
// ["red", "blue"], and {"scores": {"$gt": 5}} finds [1, 9]. Only one level deep.
fn field_matches(values: &[&Value], condition: &Value) -> Result<bool, Error> {
    match condition {
        Value::Document(ops) if is_operator_doc(ops) => all_operators(values, ops, true),
        _ => Ok(any_value(values, true, |value| value.equals(condition))),
    }
}

// `expand` is whether an array in `values` is also tried element by element. Inside
// $elemMatch it is not: the elements are looked at one at a time, not the ones in them.
fn all_operators(values: &[&Value], ops: &Document, expand: bool) -> Result<bool, Error> {
    for (op, arg) in &ops.fields {
        let ok = match (op, arg) {
            // $options is read with the $regex it belongs to
            ("$options", _) => true,
            ("$regex", Value::String(pattern)) => {
                let re = pattern::compile(pattern, regex_options(ops)?)?;
                any_value(values, expand, |value| {
                    matches!(value, Value::String(text) if re.is_match(text))
                })
            }
            ("$regex", _) => {
                return Err(Error::invalid("$regex needs a string"));
            }
            _ => apply_operator(op, values, arg, expand)?,
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

// the $options that go with a $regex, or none
fn regex_options(ops: &Document) -> Result<&str, Error> {
    match ops.fields.get("$options") {
        None => Ok(""),
        Some(Value::String(options)) => {
            pattern::check_options(options)?;
            Ok(options)
        }
        Some(_) => Err(Error::invalid("$options needs a string")),
    }
}

// `expanded(values).any(test)`, without the iterator for the usual single plain value
fn any_value(values: &[&Value], expand: bool, test: impl Fn(&Value) -> bool) -> bool {
    match values {
        [] => false,
        [one] if !matches!(one, Value::Array(_)) => test(one),
        _ if !expand => values.iter().any(|value| test(value)),
        _ => expanded(values).any(test),
    }
}

fn expanded<'a>(values: &'a [&'a Value]) -> impl Iterator<Item = &'a Value> {
    values.iter().flat_map(|value| {
        let elements: &[Value] = match *value {
            Value::Array(items) => items,
            _ => &[],
        };
        std::iter::once(*value).chain(elements)
    })
}

pub fn is_operator_doc(doc: &Document) -> bool {
    !doc.fields.is_empty() && doc.fields.keys().all(|key| key.starts_with('$'))
}

fn apply_operator(op: &str, values: &[&Value], arg: &Value, expand: bool) -> Result<bool, Error> {
    match op {
        "$gt" => Ok(compare_is(values, expand, arg, false, |o| o == Ordering::Greater)),
        "$gte" => Ok(compare_is(values, expand, arg, true, |o| o != Ordering::Less)),
        "$lt" => Ok(compare_is(values, expand, arg, false, |o| o == Ordering::Less)),
        "$lte" => Ok(compare_is(values, expand, arg, true, |o| o != Ordering::Greater)),
        "$ne" => Ok(!any_value(values, expand, |value| value.equals(arg))),
        "$in" =>
            match arg {
                Value::Array(items) => in_list(values, expand, items),
                _ => Err(Error::invalid("$in needs an array")),
            }
        // an empty list matches nothing, as in MongoDB
        "$nin" =>
            match arg {
                Value::Array(items) => Ok(!in_list(values, expand, items)?),
                _ => Err(Error::invalid("$nin needs an array")),
            }
        "$exists" =>
            match arg {
                Value::Bool(wanted) => Ok(values.is_empty() != *wanted),
                _ => Err(Error::invalid("$exists needs true or false")),
            }
        "$not" =>
            match arg {
                Value::Document(ops) if is_operator_doc(ops) => {
                    Ok(!all_operators(values, ops, expand)?)
                }
                _ => Err(Error::invalid("$not needs a document of operators")),
            }
        "$mod" =>
            match arg {
                Value::Array(pair) =>
                    match pair.as_slice() {
                        [Value::Int(divisor), Value::Int(remainder)] if *divisor != 0 => {
                            Ok(
                                any_value(values, expand, |value|
                                    whole_part(value).is_some_and(
                                        |n| n.checked_rem(*divisor).unwrap_or(0) == *remainder
                                    )
                                )
                            )
                        }
                        _ =>
                            Err(
                                Error::invalid(
                                    "$mod needs [divisor, remainder], whole numbers, divisor not 0"
                                )
                            ),
                    }
                _ =>
                    Err(
                        Error::invalid(
                            "$mod needs [divisor, remainder], whole numbers, divisor not 0"
                        )
                    ),
            }
        "$type" => {
            let names = type_names(arg)?;
            Ok(any_value(values, expand, |value| names.iter().any(|name| is_type(value, name))))
        }
        "$all" =>
            match arg {
                Value::Array(items) if items.is_empty() => Ok(false),
                Value::Array(items) => {
                    Ok(
                        items
                            .iter()
                            .all(|item| any_value(values, expand, |value| value.equals(item)))
                    )
                }
                _ => Err(Error::invalid("$all needs an array")),
            }
        "$size" =>
            match arg {
                Value::Int(n) if *n >= 0 => {
                    Ok(
                        values
                            .iter()
                            .any(
                                |value|
                                    matches!(value, Value::Array(items) if items.len() as i64 == *n)
                            )
                    )
                }
                _ => Err(Error::invalid("$size needs a whole number, 0 or more")),
            }
        "$elemMatch" =>
            match arg {
                Value::Document(cond) => elem_match(values, cond),
                _ => Err(Error::invalid("$elemMatch needs a document")),
            }
        _ => Err(Error::invalid(format!("unknown operator {}", op))),
    }
}

// An item of $in or $nin that is {"$regex": ..., "$options": ...} is a pattern to match,
// as in MongoDB where it is a regular expression. Any other document is a value.
fn regex_item(item: &Value) -> Result<Option<Arc<Regex>>, Error> {
    let Value::Document(doc) = item else {
        return Ok(None);
    };
    let Some(Value::String(pattern)) = doc.fields.get("$regex") else {
        return Ok(None);
    };
    if doc.fields.keys().any(|key| key != "$regex" && key != "$options") {
        return Ok(None);
    }
    pattern::compile(pattern, regex_options(doc)?).map(Some)
}

// whether any of the values is in the list, where an item that is a pattern is
// matched and any other is compared
fn in_list(values: &[&Value], expand: bool, items: &[Value]) -> Result<bool, Error> {
    let mut patterns = Vec::new();
    for item in items {
        patterns.push(regex_item(item)?);
    }
    Ok(
        any_value(values, expand, |value| {
            items
                .iter()
                .zip(&patterns)
                .any(|(item, pattern)| {
                    match pattern {
                        Some(re) => matches!(value, Value::String(text) if re.is_match(text)),
                        None => value.equals(item),
                    }
                })
        })
    )
}

// The integer part of a number, for $mod. None for anything else, and for a float
// that is not a number or doesn't fit.
fn whole_part(value: &Value) -> Option<i64> {
    match value {
        Value::Int(n) => Some(*n),
        Value::Float(n) if n.abs() < 9.2e18 => Some(*n as i64),
        _ => None,
    }
}

const TYPE_NAMES: [&str; 10] = [
    "null",
    "bool",
    "int",
    "double",
    "number",
    "string",
    "objectId",
    "date",
    "array",
    "object",
];

// $type takes a name or a list of them
fn type_names(arg: &Value) -> Result<Vec<&str>, Error> {
    match arg {
        Value::Array(names) if !names.is_empty() => names.iter().map(type_name).collect(),
        other => Ok(vec![type_name(other)?]),
    }
}

fn type_name(value: &Value) -> Result<&str, Error> {
    match value {
        Value::String(name) if TYPE_NAMES.contains(&name.as_str()) => Ok(name),
        _ =>
            Err(
                Error::invalid(
                    format!("$type needs one of {}, or a list of them", TYPE_NAMES.join(", "))
                )
            ),
    }
}

fn is_type(value: &Value, name: &str) -> bool {
    match (value, name) {
        (Value::Null, "null") | (Value::Bool(_), "bool") | (Value::Int(_), "int") => true,
        (Value::Float(_), "double") | (Value::String(_), "string") => true,
        (Value::Int(_) | Value::Float(_), "number") => true,
        (Value::ObjectId(_), "objectId") | (Value::Array(_), "array") => true,
        (Value::Date(_), "date") => true,
        (Value::Document(_), "object") => true,
        _ => false,
    }
}

// For the positional operators: whether an element meets a condition on the array it is
// in. Operators are met by the element, and any other value is what it has to equal,
// a document too (unlike $pull, where a document is a filter).
pub fn element_test(item: &Value, condition: &Value) -> Result<bool, Error> {
    match condition {
        Value::Document(ops) if is_operator_doc(ops) => all_operators(&[item], ops, false),
        _ => Ok(item.equals(condition)),
    }
}

// The first element of an array that a condition on the array is about: for
// {"grades": {"$gte": 8}} the first one that is 8 or more, and for $elemMatch the first
// that meets all of it.
pub fn first_element(items: &[Value], condition: &Value) -> Result<Option<usize>, Error> {
    let elem_match = match condition {
        Value::Document(ops) if is_operator_doc(ops) =>
            match ops.fields.get("$elemMatch") {
                Some(Value::Document(inner)) => Some(inner),
                _ => None,
            }
        _ => None,
    };
    for (i, item) in items.iter().enumerate() {
        let hit = match elem_match {
            Some(inner) if is_operator_doc(inner) => all_operators(&[item], inner, false)?,
            Some(inner) =>
                match item {
                    Value::Document(doc) => matches(doc, inner)?,
                    _ => false,
                }
            None => element_test(item, condition)?,
        };
        if hit {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

// The same for a condition on a field of the elements: {"items.price": {"$gt": 5}}
pub fn first_element_with(
    items: &[Value],
    field: &str,
    condition: &Value
) -> Result<Option<usize>, Error> {
    let filter = Document::from_pairs(vec![(field, condition.clone())]);
    for (i, item) in items.iter().enumerate() {
        if let Value::Document(doc) = item {
            if matches(doc, &filter)? {
                return Ok(Some(i));
            }
        }
    }
    Ok(None)
}

// For $pull: whether one element of an array is what a condition says. A value is
// equal to it, a document of operators is met by it, and any other document is a
// filter that an element that is a document has to match.
pub fn element_matches(item: &Value, condition: &Value) -> Result<bool, Error> {
    match condition {
        Value::Document(ops) if is_operator_doc(ops) => all_operators(&[item], ops, false),
        Value::Document(filter) =>
            match item {
                Value::Document(doc) => matches(doc, filter),
                _ => Ok(false),
            }
        _ => Ok(item.equals(condition)),
    }
}

// the same checks as for the filter, without an element
pub fn validate_condition(condition: &Value) -> Result<(), Error> {
    match condition {
        Value::Document(ops) if is_operator_doc(ops) => validate_operators(ops),
        Value::Document(filter) => validate(filter),
        _ => Ok(()),
    }
}

// One element has to satisfy all of it: the operators for an element that is a
// plain value, or the filter for an element that is a document.
fn elem_match(values: &[&Value], cond: &Document) -> Result<bool, Error> {
    for value in values {
        let Value::Array(items) = value else {
            continue;
        };
        for item in items {
            let hit = if is_operator_doc(cond) {
                all_operators(&[item], cond, false)?
            } else {
                match item {
                    Value::Document(doc) => matches(doc, cond)?,
                    _ => false,
                }
            };
            if hit {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// `or_equal` is for $gte and $lte: values that have no order, true and true or two
// nulls, are not above or below each other but can be equal.
fn compare_is(
    values: &[&Value],
    expand: bool,
    arg: &Value,
    or_equal: bool,
    test: fn(Ordering) -> bool
) -> bool {
    any_value(values, expand, |value| {
        value.compare(arg).is_some_and(test) || (or_equal && value.equals(arg))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::object_id::ObjectId;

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

    fn list(items: Vec<Value>) -> Value {
        Value::Array(items)
    }

    fn ints(numbers: &[i64]) -> Value {
        list(
            numbers
                .iter()
                .map(|n| Value::Int(*n))
                .collect()
        )
    }

    fn with_lists() -> Document {
        let item = |name: &str, price: i64, qty: i64| {
            Value::Document(
                Document::from_pairs(
                    vec![("name", s(name)), ("price", Value::Int(price)), ("qty", Value::Int(qty))]
                )
            )
        };
        Document::from_pairs(
            vec![
                ("tags", list(vec![s("red"), s("blue")])),
                ("scores", ints(&[1, 9])),
                ("items", list(vec![item("a", 5, 1), item("b", 20, 3)])),
                ("grid", list(vec![ints(&[1, 2]), ints(&[3])])),
                ("empty", list(vec![])),
                ("one", s("red"))
            ]
        )
    }

    fn lists(filter: Vec<(&str, Value)>) -> bool {
        matches(&with_lists(), &Document::from_pairs(filter)).unwrap()
    }

    #[test]
    fn a_value_finds_the_arrays_that_have_it() {
        assert!(lists(vec![("tags", s("red"))]));
        assert!(lists(vec![("tags", s("blue"))]));
        assert!(!lists(vec![("tags", s("green"))]));
        assert!(lists(vec![("scores", Value::Float(9.0))]));
        assert!(!lists(vec![("scores", Value::Int(5))]));
        assert!(!lists(vec![("empty", Value::Int(1))]));
        // and a plain value is still found as before
        assert!(lists(vec![("one", s("red"))]));
    }

    #[test]
    fn a_whole_array_or_an_element_that_is_an_array_matches_by_equality() {
        assert!(lists(vec![("tags", list(vec![s("red"), s("blue")]))]));
        assert!(!lists(vec![("tags", list(vec![s("blue"), s("red")]))]));
        assert!(!lists(vec![("tags", list(vec![s("red")]))]));
        assert!(lists(vec![("empty", list(vec![]))]));
        // [[1, 2], [3]] has [1, 2] as an element, and a number inside that is two levels down
        assert!(lists(vec![("grid", ints(&[1, 2]))]));
        assert!(!lists(vec![("grid", Value::Int(1))]));
    }

    #[test]
    fn operators_look_at_every_element() {
        assert!(lists(vec![("scores", op("$gt", Value::Int(5)))]));
        assert!(lists(vec![("scores", op("$lt", Value::Int(5)))]));
        assert!(!lists(vec![("scores", op("$gt", Value::Int(9)))]));
        assert!(lists(vec![("scores", op("$gte", Value::Int(9)))]));
        assert!(!lists(vec![("scores", op("$lt", Value::Int(1)))]));
        assert!(!lists(vec![("empty", op("$gt", Value::Int(0)))]));
        // a string element is not above a number
        assert!(!lists(vec![("tags", op("$gt", Value::Int(0)))]));
        assert!(lists(vec![("tags", op("$gt", s("g")))]));
    }

    #[test]
    fn two_operators_can_be_met_by_different_elements() {
        // 9 is above 5 and 1 is below 5
        let both = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(5)), ("$lt", Value::Int(5))])
        );
        assert!(lists(vec![("scores", both)]));
        // $elemMatch needs one element to meet both
        let same = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(5)), ("$lt", Value::Int(5))])
        );
        assert!(!lists(vec![("scores", op("$elemMatch", same))]));
        let between = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(5)), ("$lt", Value::Int(10))])
        );
        assert!(lists(vec![("scores", op("$elemMatch", between))]));
    }

    #[test]
    fn in_and_ne_and_all() {
        assert!(lists(vec![("tags", op("$in", list(vec![s("green"), s("blue")])))]));
        assert!(!lists(vec![("tags", op("$in", list(vec![s("green")])))]));
        assert!(lists(vec![("tags", op("$in", list(vec![list(vec![s("red"), s("blue")])])))]));

        // $ne means none of the elements
        assert!(!lists(vec![("tags", op("$ne", s("red")))]));
        assert!(lists(vec![("tags", op("$ne", s("green")))]));
        assert!(lists(vec![("nope", op("$ne", s("red")))]));

        assert!(lists(vec![("tags", op("$all", list(vec![s("blue"), s("red")])))]));
        assert!(!lists(vec![("tags", op("$all", list(vec![s("blue"), s("green")])))]));
        assert!(lists(vec![("one", op("$all", list(vec![s("red")])))]));
        // an empty list matches nothing
        assert!(!lists(vec![("tags", op("$all", list(vec![])))]));
    }

    #[test]
    fn size_counts_an_array() {
        assert!(lists(vec![("tags", op("$size", Value::Int(2)))]));
        assert!(!lists(vec![("tags", op("$size", Value::Int(1)))]));
        assert!(lists(vec![("empty", op("$size", Value::Int(0)))]));
        // not an array, so no size
        assert!(!lists(vec![("one", op("$size", Value::Int(1)))]));
        assert!(!lists(vec![("nope", op("$size", Value::Int(0)))]));
        // only the array itself, not the arrays inside it
        assert!(lists(vec![("grid", op("$size", Value::Int(2)))]));
    }

    #[test]
    fn elem_match_on_documents() {
        let cheap_and_many = Value::Document(
            Document::from_pairs(
                vec![("price", op("$lt", Value::Int(10))), ("qty", op("$gt", Value::Int(2)))]
            )
        );
        // a is cheap with qty 1, b has qty 3 but is not cheap, so no one item does both
        assert!(!lists(vec![("items", op("$elemMatch", cheap_and_many))]));

        let cheap = Value::Document(
            Document::from_pairs(vec![("price", op("$lt", Value::Int(10)))])
        );
        assert!(lists(vec![("items", op("$elemMatch", cheap))]));
        let named = Value::Document(
            Document::from_pairs(vec![("name", s("b")), ("qty", Value::Int(3))])
        );
        assert!(lists(vec![("items", op("$elemMatch", named))]));

        // the same without $elemMatch can be met by different items
        assert!(
            lists(
                vec![
                    ("items.price", op("$lt", Value::Int(10))),
                    ("items.qty", op("$gt", Value::Int(2)))
                ]
            )
        );
    }

    #[test]
    fn elem_match_is_for_arrays_only() {
        let any = Value::Document(Document::from_pairs(vec![("$gte", Value::Int(0))]));
        assert!(!lists(vec![("one", op("$elemMatch", any.clone()))]));
        assert!(!lists(vec![("nope", op("$elemMatch", any.clone()))]));
        assert!(!lists(vec![("empty", op("$elemMatch", any))]));
    }

    #[test]
    fn paths_go_through_arrays() {
        assert!(lists(vec![("items.price", Value::Int(5))]));
        assert!(lists(vec![("items.price", Value::Int(20))]));
        assert!(!lists(vec![("items.price", Value::Int(6))]));
        assert!(lists(vec![("items.price", op("$gt", Value::Int(10)))]));
        assert!(lists(vec![("items.name", op("$in", list(vec![s("z"), s("b")])))]));
        assert!(lists(vec![("items.name", op("$ne", s("c")))]));
        assert!(!lists(vec![("items.name", op("$ne", s("a")))]));

        // a number goes to that position
        assert!(lists(vec![("scores.0", Value::Int(1))]));
        assert!(!lists(vec![("scores.0", Value::Int(9))]));
        assert!(lists(vec![("scores.1", op("$gt", Value::Int(5)))]));
        assert!(lists(vec![("items.1.name", s("b"))]));
        assert!(!lists(vec![("items.0.name", s("b"))]));
        assert!(!lists(vec![("scores.2", Value::Int(1))]));
        assert!(lists(vec![("grid.0.1", Value::Int(2))]));
    }

    #[test]
    fn the_new_operators_are_checked_for_their_arguments() {
        let good = [
            Document::from_pairs(vec![("a", op("$all", list(vec![])))]),
            Document::from_pairs(vec![("a", op("$size", Value::Int(0)))]),
            Document::from_pairs(vec![("a", op("$elemMatch", op("$gt", Value::Int(1))))]),
            Document::from_pairs(
                vec![(
                    "a",
                    op(
                        "$elemMatch",
                        Value::Document(Document::from_pairs(vec![("b", Value::Int(1))]))
                    ),
                )]
            ),
        ];
        for filter in &good {
            assert!(validate(filter).is_ok());
        }

        let bad = [
            Document::from_pairs(vec![("a", op("$all", Value::Int(1)))]),
            Document::from_pairs(vec![("a", op("$size", Value::Int(-1)))]),
            Document::from_pairs(vec![("a", op("$size", Value::Float(1.0)))]),
            Document::from_pairs(vec![("a", op("$size", s("1")))]),
            Document::from_pairs(vec![("a", op("$elemMatch", Value::Int(1)))]),
            Document::from_pairs(vec![("a", op("$elemMatch", op("$nope", Value::Int(1))))]),
            Document::from_pairs(
                vec![(
                    "a",
                    op(
                        "$elemMatch",
                        Value::Document(
                            Document::from_pairs(vec![("b", op("$nope", Value::Int(1)))])
                        )
                    ),
                )]
            ),
            Document::from_pairs(
                vec![(
                    "a",
                    op(
                        "$elemMatch",
                        Value::Document(Document::from_pairs(vec![("$nope", Value::Int(1))]))
                    ),
                )]
            ),
        ];
        for filter in &bad {
            // `matches` can skip a bad operator when nothing is there to test, `validate` can't
            assert!(validate(filter).is_err());
        }
    }

    #[test]
    fn elem_match_looks_at_elements_not_at_the_ones_inside_them() {
        let nested = Document::from_pairs(vec![("a", list(vec![ints(&[5])]))]);
        let spread = Document::from_pairs(vec![("a", list(vec![ints(&[0, 5])]))]);
        let flat = Document::from_pairs(vec![("a", ints(&[0, 5]))]);
        let wide = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(1)), ("$lt", Value::Int(3))])
        );
        let gt1 = Value::Document(Document::from_pairs(vec![("$gt", Value::Int(1))]));
        let check = |doc: &Document, cond: &Value| {
            matches(
                doc,
                &Document::from_pairs(vec![("a", op("$elemMatch", cond.clone()))])
            ).unwrap()
        };

        // [[5]]: the only element is [5], and an array is not above 1
        assert!(!check(&nested, &gt1));
        // [[0, 5]]: the same, and 5 and 0 can't make up for each other through it
        assert!(!check(&spread, &wide));
        assert!(!check(&spread, &gt1));
        // [0, 5]: no one element is between 1 and 3
        assert!(!check(&flat, &wide));
        assert!(check(&flat, &gt1));
        // without $elemMatch the whole array is still looked into one level
        assert!(matches(&flat, &Document::from_pairs(vec![("a", wide.clone())])).unwrap());
        assert!(matches(&nested, &Document::from_pairs(vec![("a", gt1.clone())])).is_ok());
    }

    #[test]
    fn gte_and_lte_find_values_that_are_equal_but_have_no_order() {
        let id = ObjectId::new();
        let doc = Document::from_pairs(
            vec![
                ("t", Value::Bool(true)),
                ("n", Value::Null),
                ("id", Value::ObjectId(id)),
                ("d", Value::Document(Document::from_pairs(vec![("x", Value::Int(1))]))),
                ("l", ints(&[1, 2]))
            ]
        );
        let check = |field: &str, operator: &str, value: Value| {
            matches(&doc, &Document::from_pairs(vec![(field, op(operator, value))])).unwrap()
        };

        for operator in ["$gte", "$lte"] {
            assert!(check("t", operator, Value::Bool(true)), "{}", operator);
            assert!(check("n", operator, Value::Null), "{}", operator);
            assert!(check("id", operator, Value::ObjectId(id)), "{}", operator);
            assert!(
                check(
                    "d",
                    operator,
                    Value::Document(Document::from_pairs(vec![("x", Value::Float(1.0))]))
                ),
                "{}",
                operator
            );
            assert!(check("l", operator, ints(&[1, 2])), "{}", operator);
            assert!(!check("t", operator, Value::Null), "{}", operator);
            assert!(!check("n", operator, Value::Bool(true)), "{}", operator);
        }
        // $gt and $lt still mean strictly
        assert!(!check("n", "$gt", Value::Null));
        assert!(!check("n", "$lt", Value::Null));
        assert!(!check("d", "$gt", Value::Document(Document::new())));
    }

    #[test]
    fn bools_and_ids_can_be_ranged() {
        let (low, high) = (ObjectId::new(), ObjectId::new());
        let doc = Document::from_pairs(
            vec![("f", Value::Bool(false)), ("id", Value::ObjectId(low))]
        );
        let check = |field: &str, operator: &str, value: Value| {
            matches(&doc, &Document::from_pairs(vec![(field, op(operator, value))])).unwrap()
        };

        assert!(check("f", "$lt", Value::Bool(true)));
        assert!(!check("f", "$gt", Value::Bool(false)));
        assert!(check("f", "$gte", Value::Bool(false)));
        assert!(check("id", "$lt", Value::ObjectId(high)));
        assert!(!check("id", "$gt", Value::ObjectId(high)));
        assert!(check("id", "$lte", Value::ObjectId(low)));
        assert!(!check("id", "$gt", Value::ObjectId(low)));
        // a bool is not above a number
        assert!(!check("f", "$lt", Value::Int(5)));
    }

    #[test]
    fn and_and_or_need_something_in_them() {
        for name in ["$and", "$or"] {
            let filter = Document::from_pairs(vec![(name, list(vec![]))]);
            assert!(validate(&filter).is_err(), "{}", name);
            assert!(matches(&person(), &filter).is_err(), "{}", name);
        }
        let one = list(vec![Value::Document(Document::from_pairs(vec![("name", s("Dylan"))]))]);
        assert!(validate(&Document::from_pairs(vec![("$and", one)])).is_ok());
    }

    fn json(text: &str) -> Document {
        let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
            panic!("not a document: {}", text)
        };
        doc
    }

    fn hit(doc: &str, filter: &str) -> bool {
        matches(&json(doc), &json(filter)).unwrap()
    }

    #[test]
    fn exists_is_about_the_field_being_there_whatever_it_holds() {
        let doc = r#"{"a":1,"n":null,"x":{"y":2},"items":[{"price":5},{"name":"b"}]}"#;
        assert!(hit(doc, r#"{"a":{"$exists":true}}"#));
        assert!(!hit(doc, r#"{"a":{"$exists":false}}"#));
        assert!(hit(doc, r#"{"b":{"$exists":false}}"#));
        assert!(!hit(doc, r#"{"b":{"$exists":true}}"#));
        // null is a value
        assert!(hit(doc, r#"{"n":{"$exists":true}}"#));
        assert!(hit(doc, r#"{"x.y":{"$exists":true}}"#));
        assert!(hit(doc, r#"{"x.z":{"$exists":false}}"#));
        assert!(hit(doc, r#"{"items.price":{"$exists":true}}"#));
        assert!(hit(doc, r#"{"items.0.price":{"$exists":true}}"#));
        assert!(hit(doc, r#"{"items.1.price":{"$exists":false}}"#));
        assert!(hit(doc, r#"{"b":{"$exists":false},"a":{"$exists":true}}"#));
    }

    #[test]
    fn nin_is_not_in_and_includes_documents_without_the_field() {
        let doc = r#"{"a":1,"tags":["x","y"]}"#;
        assert!(hit(doc, r#"{"a":{"$nin":[2,3]}}"#));
        assert!(!hit(doc, r#"{"a":{"$nin":[3,1]}}"#));
        assert!(hit(doc, r#"{"a":{"$nin":[]}}"#));
        assert!(hit(doc, r#"{"b":{"$nin":[1]}}"#));
        // 1.0 is 1
        assert!(!hit(doc, r#"{"a":{"$nin":[1.0]}}"#));
        // an array is out if any element is in
        assert!(!hit(doc, r#"{"tags":{"$nin":["y","z"]}}"#));
        assert!(hit(doc, r#"{"tags":{"$nin":["z"]}}"#));
    }

    #[test]
    fn not_turns_a_set_of_operators_around() {
        let doc = r#"{"a":10,"tags":[1,9]}"#;
        assert!(hit(doc, r#"{"a":{"$not":{"$gt":50}}}"#));
        assert!(!hit(doc, r#"{"a":{"$not":{"$gt":5}}}"#));
        // all of them have to hold for the not to be false
        assert!(hit(doc, r#"{"a":{"$not":{"$gt":5,"$lt":8}}}"#));
        assert!(!hit(doc, r#"{"a":{"$not":{"$gt":5,"$lt":50}}}"#));
        assert!(hit(doc, r#"{"missing":{"$not":{"$gt":5}}}"#));
        assert!(hit(doc, r#"{"a":{"$not":{"$in":[1,2]}}}"#));
        assert!(!hit(doc, r#"{"a":{"$not":{"$exists":true}}}"#));
        assert!(hit(doc, r#"{"a":{"$not":{"$not":{"$gt":5}}}}"#));
        // an array has an element above 5, so it is not "not above 5"
        assert!(!hit(doc, r#"{"tags":{"$not":{"$gt":5}}}"#));
        assert!(hit(doc, r#"{"tags":{"$not":{"$gt":50}}}"#));
    }

    #[test]
    fn mod_takes_the_remainder_of_the_whole_part() {
        let doc = r#"{"a":10,"f":10.7,"neg":-7,"s":"10","big":-9223372036854775808,"tags":[4,9]}"#;
        assert!(hit(doc, r#"{"a":{"$mod":[3,1]}}"#));
        assert!(!hit(doc, r#"{"a":{"$mod":[3,0]}}"#));
        assert!(hit(doc, r#"{"a":{"$mod":[5,0]}}"#));
        assert!(hit(doc, r#"{"f":{"$mod":[3,1]}}"#));
        // the sign follows the number, as in MongoDB
        assert!(hit(doc, r#"{"neg":{"$mod":[3,-1]}}"#));
        assert!(!hit(doc, r#"{"neg":{"$mod":[3,2]}}"#));
        assert!(!hit(doc, r#"{"s":{"$mod":[1,0]}}"#));
        assert!(hit(doc, r#"{"tags":{"$mod":[5,4]}}"#));
        // this one overflows in a plain %
        assert!(hit(doc, r#"{"big":{"$mod":[-1,0]}}"#));
        assert!(!hit(doc, r#"{"missing":{"$mod":[2,0]}}"#));
    }

    #[test]
    fn type_matches_the_names_of_what_a_value_is() {
        let doc =
            r#"{"n":null,"b":true,"i":1,"d":1.5,"s":"x","o":{"$oid":"000000000000000000000001"},"l":["a",1],"x":{"k":1}}"#;
        for (field, name) in [
            ("n", "null"),
            ("b", "bool"),
            ("i", "int"),
            ("d", "double"),
            ("s", "string"),
            ("o", "objectId"),
            ("l", "array"),
            ("x", "object"),
            ("i", "number"),
            ("d", "number"),
        ] {
            let yes = format!(r#"{{"{}":{{"$type":"{}"}}}}"#, field, name);
            assert!(hit(doc, &yes), "{}", yes);
        }
        assert!(!hit(doc, r#"{"i":{"$type":"double"}}"#));
        assert!(!hit(doc, r#"{"d":{"$type":"int"}}"#));
        assert!(!hit(doc, r#"{"s":{"$type":"number"}}"#));
        assert!(hit(doc, r#"{"s":{"$type":["int","string"]}}"#));
        assert!(!hit(doc, r#"{"s":{"$type":["int","bool"]}}"#));
        // the elements of an array count too
        assert!(hit(doc, r#"{"l":{"$type":"string"}}"#));
        assert!(hit(doc, r#"{"l":{"$type":"int"}}"#));
        assert!(!hit(doc, r#"{"l":{"$type":"object"}}"#));
        assert!(!hit(doc, r#"{"missing":{"$type":"null"}}"#));
    }

    #[test]
    fn the_new_operators_work_inside_elem_match_and_with_each_other() {
        let doc = r#"{"scores":[3,8,11],"a":5}"#;
        assert!(hit(doc, r#"{"scores":{"$elemMatch":{"$mod":[2,0],"$gt":5}}}"#));
        assert!(!hit(doc, r#"{"scores":{"$elemMatch":{"$mod":[2,0],"$gt":9}}}"#));
        assert!(hit(doc, r#"{"scores":{"$elemMatch":{"$not":{"$lt":10}}}}"#));
        assert!(hit(doc, r#"{"a":{"$exists":true,"$type":"int","$nin":[1],"$mod":[5,0]}}"#));
        assert!(hit(doc, r#"{"$or":[{"a":{"$exists":false}},{"a":{"$not":{"$gt":9}}}]}"#));
    }

    #[test]
    fn badly_shaped_new_operators_are_errors_even_when_nothing_could_match() {
        for filter in [
            r#"{"a":{"$exists":1}}"#,
            r#"{"a":{"$exists":"yes"}}"#,
            r#"{"a":{"$not":5}}"#,
            r#"{"a":{"$not":{"b":1}}}"#,
            r#"{"a":{"$not":{"$nope":1}}}"#,
            r#"{"a":{"$not":{}}}"#,
            r#"{"a":{"$nin":5}}"#,
            r#"{"a":{"$mod":5}}"#,
            r#"{"a":{"$mod":[3]}}"#,
            r#"{"a":{"$mod":[3,1,0]}}"#,
            r#"{"a":{"$mod":[0,1]}}"#,
            r#"{"a":{"$mod":[1.5,0]}}"#,
            r#"{"a":{"$mod":["3",0]}}"#,
            r#"{"a":{"$type":"integer"}}"#,
            r#"{"a":{"$type":5}}"#,
            r#"{"a":{"$type":[]}}"#,
            r#"{"a":{"$type":["int","nope"]}}"#,
        ] {
            assert!(validate(&json(filter)).is_err(), "{}", filter);
            assert!(matches(&json(r#"{"a":1}"#), &json(filter)).is_err(), "{}", filter);
        }
        // inside $elemMatch, which only looks at arrays, so only validate sees it
        assert!(validate(&json(r#"{"a":{"$elemMatch":{"$mod":[0,1]}}}"#)).is_err());
        assert!(
            validate(
                &json(
                    r#"{"a":{"$exists":true,"$not":{"$gt":1},"$type":["int"],"$mod":[2,1],"$nin":[1]}}"#
                )
            ).is_ok()
        );
    }

    #[test]
    fn regex_matches_strings_anywhere_in_them_and_looks_at_array_elements() {
        let doc =
            r#"{"name":"Dylan Smith","n":5,"tags":["red","Blue"],"none":null,"x":{"y":"deep"}}"#;
        assert!(hit(doc, r#"{"name":{"$regex":"Smith"}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":"^Dylan"}}"#));
        assert!(!hit(doc, r#"{"name":{"$regex":"^Smith"}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":"S.ith$"}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":"\\s"}}"#));
        assert!(!hit(doc, r#"{"name":{"$regex":"smith"}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":"smith","$options":"i"}}"#));
        assert!(hit(doc, r#"{"x.y":{"$regex":"^dee"}}"#));
        // an array matches if one element does
        assert!(hit(doc, r#"{"tags":{"$regex":"^bl","$options":"i"}}"#));
        assert!(!hit(doc, r#"{"tags":{"$regex":"^green"}}"#));
        // what is not text is not matched, and neither is what is not there
        assert!(!hit(doc, r#"{"n":{"$regex":"5"}}"#));
        assert!(!hit(doc, r#"{"none":{"$regex":""}}"#));
        assert!(!hit(doc, r#"{"missing":{"$regex":""}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":""}}"#));
    }

    #[test]
    fn regex_goes_with_the_other_operators() {
        let doc = r#"{"name":"Dylan","tags":["red","blue"]}"#;
        assert!(hit(doc, r#"{"name":{"$not":{"$regex":"^S"}}}"#));
        assert!(!hit(doc, r#"{"name":{"$not":{"$regex":"^D"}}}"#));
        assert!(
            hit(doc, r#"{"name":{"$regex":"yl","$exists":true,"$ne":"Sam","$type":"string"}}"#)
        );
        assert!(hit(doc, r#"{"missing":{"$not":{"$regex":"x"}}}"#));
        assert!(hit(doc, r#"{"tags":{"$elemMatch":{"$regex":"^b","$options":"i"}}}"#));
        assert!(!hit(doc, r#"{"tags":{"$elemMatch":{"$regex":"^g"}}}"#));
        assert!(hit(doc, r#"{"$or":[{"name":{"$regex":"^S"}},{"tags":{"$regex":"ed$"}}]}"#));
        // $options on its own is nothing, $regex without it is fine
        assert!(hit(doc, r#"{"name":{"$regex":"Dylan","$options":""}}"#));
    }

    #[test]
    fn a_bad_regex_is_an_error_even_when_nothing_could_match() {
        for filter in [
            r#"{"a":{"$regex":"("}}"#,
            r#"{"a":{"$regex":5}}"#,
            r#"{"a":{"$regex":null}}"#,
            r#"{"a":{"$regex":"a","$options":"g"}}"#,
            r#"{"a":{"$regex":"a","$options":5}}"#,
            r#"{"a":{"$options":"i"}}"#,
            r#"{"a":{"$not":{"$regex":"["}}}"#,
            r#"{"a":{"$elemMatch":{"$regex":"("}}}"#,
            r#"{"$or":[{"a":{"$regex":"("}}]}"#,
        ] {
            assert!(validate(&json(filter)).is_err(), "{}", filter);
        }
        for filter in [r#"{"a":{"$regex":"("}}"#, r#"{"a":{"$regex":"a","$options":"g"}}"#] {
            assert!(matches(&json(r#"{"a":"x"}"#), &json(filter)).is_err(), "{}", filter);
        }
        assert!(validate(&json(r#"{"a":{"$regex":"^a.*b$","$options":"imsx"}}"#)).is_ok());
    }

    #[test]
    fn dates_are_compared_with_dates_and_have_a_type() {
        let doc = r#"{"d":{"$date":1000},"n":1000,"list":[{"$date":5},{"$date":2000}]}"#;
        assert!(hit(doc, r#"{"d":{"$date":1000}}"#));
        assert!(!hit(doc, r#"{"d":{"$date":1001}}"#));
        assert!(hit(doc, r#"{"d":{"$gt":{"$date":999}}}"#));
        assert!(!hit(doc, r#"{"d":{"$gt":{"$date":1000}}}"#));
        assert!(hit(doc, r#"{"d":{"$gte":{"$date":1000},"$lt":{"$date":1001}}}"#));
        assert!(hit(doc, r#"{"d":{"$in":[{"$date":1},{"$date":1000}]}}"#));
        assert!(hit(doc, r#"{"list":{"$gt":{"$date":1999}}}"#));
        assert!(hit(doc, r#"{"d":{"$type":"date"}}"#));
        assert!(hit(doc, r#"{"list":{"$type":"date"}}"#));
        assert!(!hit(doc, r#"{"n":{"$type":"date"}}"#));
        // a number is not a date, whatever it holds
        assert!(!hit(doc, r#"{"d":1000}"#));
        assert!(!hit(doc, r#"{"n":{"$date":1000}}"#));
        assert!(!hit(doc, r#"{"d":{"$gt":0}}"#));
        assert!(!hit(doc, r#"{"n":{"$gt":{"$date":0}}}"#));
    }

    #[test]
    fn regex_items_in_in_and_nin_are_patterns() {
        let doc = r#"{"name":"Dylan","tags":["red","blue"],"n":5}"#;
        assert!(hit(doc, r#"{"name":{"$in":[{"$regex":"^Dy"},"Sam"]}}"#));
        assert!(hit(doc, r#"{"name":{"$in":["Dylan",{"$regex":"^X"}]}}"#));
        assert!(!hit(doc, r#"{"name":{"$in":[{"$regex":"^X"},"Sam"]}}"#));
        assert!(hit(doc, r#"{"name":{"$in":[{"$regex":"^dylan$","$options":"i"}]}}"#));
        assert!(hit(doc, r#"{"tags":{"$in":[{"$regex":"^bl"}]}}"#));
        assert!(!hit(doc, r#"{"name":{"$nin":[{"$regex":"^Dy"}]}}"#));
        assert!(hit(doc, r#"{"name":{"$nin":[{"$regex":"^X"},"Sam"]}}"#));
        assert!(hit(doc, r#"{"missing":{"$nin":[{"$regex":"^X"}]}}"#));
        assert!(!hit(doc, r#"{"n":{"$in":[{"$regex":"5"}]}}"#));
        // a document that has other things in it is a value
        assert!(!hit(doc, r#"{"name":{"$in":[{"$regex":"^Dy","x":1}]}}"#));
        assert!(
            hit(r#"{"v":{"$regex":"^Dy","x":1}}"#, r#"{"v":{"$in":[{"$regex":"^Dy","x":1}]}}"#)
        );
        assert!(validate(&json(r#"{"a":{"$in":[{"$regex":"("}]}}"#)).is_err());
        assert!(validate(&json(r#"{"a":{"$nin":[{"$regex":"a","$options":"g"}]}}"#)).is_err());
        assert!(validate(&json(r#"{"a":{"$in":[{"$regex":"a"},1,"x"]}}"#)).is_ok());
    }
}
