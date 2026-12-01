use std::cmp::Ordering;
use std::collections::HashSet;
use std::time::{ SystemTime, UNIX_EPOCH };

use crate::error::Error;
use crate::document::json::MAX_DOC_DEPTH;
use crate::document::document::{ Document, array_index, bad_field_name };
use crate::document::value::Value;
use crate::query::filter::{ Element, validate_condition };
use crate::query::positional::{ self, ArrayFilters, Context };

static NULL: Value = Value::Null;

const UPDATE_OPS: [&str; 15] = [
    "$set",
    "$setOnInsert",
    "$inc",
    "$mul",
    "$min",
    "$max",
    "$unset",
    "$rename",
    "$currentDate",
    "$bit",
    "$push",
    "$addToSet",
    "$pop",
    "$pull",
    "$pullAll",
];

// checks an update without a document, so a bad one is an error even when nothing matches. Two targets that
// overlap ("a" and "a.b", or "a" under both $set and $inc) would give a different document depending on
// which went first, and a replay of the log might not do the same, so they are refused
pub fn validate_update(update: &Document) -> Result<(), Error> {
    let mut paths: Vec<Vec<&str>> = Vec::new();
    let filters = ArrayFilters::parse(update)?;
    let mut used: HashSet<&str> = HashSet::new();
    let mut positional = false;

    for (op, arg) in &update.fields {
        if op == positional::FILTERS {
            continue;
        }
        let Value::Document(targets) = arg else {
            return Err(Error::invalid(format!("{} needs a document", op)));
        };
        if !UPDATE_OPS.contains(&op) {
            return Err(Error::invalid(format!("unknown operator {}", op)));
        }

        for (name, value) in &targets.fields {
            let parts: Vec<&str> = name.split('.').collect();
            let info = positional::check_path(name, &parts)?;
            if info.positional && op == "$rename" {
                return Err(Error::invalid("$rename can't use a positional operator"));
            }
            positional |= info.positional;
            used.extend(info.identifiers);
            if parts[0] == "_id" {
                // a $set can only repeat the id, an upsert can make one with $setOnInsert
                if parts.len() > 1 || !matches!(op, "$set" | "$setOnInsert") {
                    return Err(Error::invalid("_id cannot be changed"));
                }
                if !matches!(value, Value::ObjectId(_)) {
                    return Err(Error::invalid("_id must be an ObjectId"));
                }
            }

            let depth = match op {
                "$set" | "$setOnInsert" | "$min" | "$max" => {
                    value.check_names()?;
                    value.depth()
                }
                "$unset" => 0,
                "$pull" => {
                    validate_condition(value)?;
                    0
                }
                "$currentDate" => {
                    current_date(value)?;
                    0
                }
                "$bit" => {
                    bit_operation(value)?;
                    0
                }
                "$pullAll" => {
                    if !matches!(value, Value::Array(_)) {
                        return Err(Error::invalid(format!("$pullAll needs an array for {}", name)));
                    }
                    0
                }
                "$pop" => {
                    if !matches!(value, Value::Int(1 | -1)) {
                        return Err(Error::invalid(format!("$pop needs 1 or -1 for {}", name)));
                    }
                    0
                }
                "$rename" => {
                    // the value that moves has a depth only a document can tell, set_path checks it
                    paths.push(rename_target(name, &parts, value)?);
                    0
                }
                "$push" | "$addToSet" => {
                    let mut deepest = 0;
                    for item in push_spec(value, op)?.values {
                        item.check_names()?;
                        deepest = deepest.max(item.depth());
                    }
                    deepest + 1
                }
                _ if matches!(value, Value::Int(_) | Value::Float(_)) => 0,
                _ => {
                    return Err(Error::invalid(format!("{} needs a number for {}", op, name)));
                }
            };
            if parts.len() + depth > MAX_DOC_DEPTH {
                return Err(Error::limit(format!("{:?} would nest the document too deeply", name)));
            }
            paths.push(parts);
        }
    }

    let known = filters.identifiers();
    if let Some(id) = used.iter().find(|id| !known.contains(**id)) {
        return Err(Error::invalid(format!("there is no array filter for {}", id)));
    }
    if let Some(id) = known.iter().find(|id| !used.contains(**id)) {
        return Err(Error::invalid(format!("the array filter for {} is not used", id)));
    }

    // with a positional operator one path can be about many elements, so a position and a positional part count as
    // the same here, which also refuses a few updates that don't clash: items.0.a with items.1.b
    if positional {
        for path in &mut paths {
            for part in path.iter_mut() {
                if positional::is_positional(part) || array_index(part).is_some() {
                    *part = "*";
                }
            }
        }
    }

    // sorted by part, a path comes right before everything that starts with it
    paths.sort();
    for pair in paths.windows(2) {
        if pair[1].starts_with(&pair[0]) {
            return Err(
                Error::invalid(
                    format!(
                        "the updates to {} and {} overlap",
                        pair[0].join("."),
                        pair[1].join(".")
                    )
                )
            );
        }
    }
    Ok(())
}

// can leave doc half changed on Err, so callers pass a copy
#[cfg(test)]
pub fn apply_update(doc: &mut Document, update: &Document) -> Result<(), Error> {
    validate_update(update)?;
    apply_validated(doc, update, &Document::new())
}

// whether an update has a positional $ path, which is worked out from the filter, so a log that replays it needs the filter
pub fn uses_filter(update: &Document) -> bool {
    update.fields
        .iter()
        .any(|(op, targets)| {
            op != positional::FILTERS &&
                matches!(targets, Value::Document(targets) if targets.fields.keys().any(|name| name.split('.').any(|part| part == "$")))
        })
}

// for a caller that has run validate_update already. `filter` is the one that found the document, for the positional $
pub fn apply_validated(
    doc: &mut Document,
    update: &Document,
    filter: &Document
) -> Result<(), Error> {
    let has_positional = update.fields
        .iter()
        .any(|(op, targets)| {
            op != positional::FILTERS &&
                matches!(targets, Value::Document(targets) if targets.fields.keys().any(|name| name.split('.').any(positional::is_positional)))
        });

    if !has_positional {
        for (op, arg) in &update.fields {
            let Value::Document(targets) = arg else {
                return Err(Error::invalid(format!("{} needs a document", op)));
            };
            for (name, value) in &targets.fields {
                apply_one(doc, op, name, value)?;
            }
        }
        return Ok(());
    }

    // all paths are worked out first against the document as it is, so one target can't change which elements another is about
    let filters = ArrayFilters::parse(update)?;
    let context = Context { filter, array_filters: &filters };
    let mut work: Vec<(&str, String, &Value)> = Vec::new();
    for (op, arg) in &update.fields {
        if op == positional::FILTERS {
            continue;
        }
        let Value::Document(targets) = arg else {
            return Err(Error::invalid(format!("{} needs a document", op)));
        };
        for (name, value) in &targets.fields {
            if name.split('.').any(positional::is_positional) {
                for path in positional::expand(doc, name, &context)? {
                    work.push((op, path, value));
                }
            } else {
                work.push((op, name.to_string(), value));
            }
        }
    }
    for (op, path, value) in work {
        apply_one(doc, op, &path, value)?;
    }
    Ok(())
}

fn apply_one(doc: &mut Document, op: &str, name: &str, value: &Value) -> Result<(), Error> {
    match op {
        "$set" if name == "_id" => set_id(doc, value)?,
        "$set" => doc.set_path(name, value.clone())?,
        // only when an upsert makes a document, where it is a $set, see upsert.rs
        "$setOnInsert" => {}
        "$inc" => increment(doc, name, value)?,
        "$mul" => multiply(doc, name, value)?,
        "$unset" => doc.remove_path(name),
        "$push" => push(doc, name, value, false)?,
        "$addToSet" => push(doc, name, value, true)?,
        "$pull" => pull(doc, name, value)?,
        "$pullAll" => pull_all(doc, name, value)?,
        "$currentDate" => {
            current_date(value)?;
            doc.set_path(name, Value::Date(now()))?;
        }
        "$bit" => bit(doc, name, value)?,
        "$pop" => pop(doc, name, value)?,
        "$min" => keep(doc, name, value, Ordering::Less)?,
        "$max" => keep(doc, name, value, Ordering::Greater)?,
        "$rename" => rename(doc, name, value)?,
        _ => {
            return Err(Error::invalid(format!("unknown operator {}", op)));
        }
    }
    Ok(())
}

// an id that is there can't change, one that is missing (an upsert) is set
fn set_id(doc: &mut Document, id: &Value) -> Result<(), Error> {
    match doc.fields.get("_id") {
        Some(current) if current.equals(id) => Ok(()),
        Some(_) => Err(Error::invalid("_id cannot be changed")),
        None => doc.set_path("_id", id.clone()),
    }
}

fn increment(doc: &mut Document, name: &str, amount: &Value) -> Result<(), Error> {
    let new_value = match (doc.get_path(name), amount) {
        (None, Value::Int(_) | Value::Float(_)) => amount.clone(),
        (Some(Value::Int(a)), Value::Int(b)) => {
            Value::Int(a.checked_add(*b).ok_or_else(|| Error::invalid("integer overflow"))?)
        }
        (Some(Value::Int(a)), Value::Float(b)) => Value::Float((*a as f64) + b),
        (Some(Value::Float(a)), Value::Int(b)) => Value::Float(a + (*b as f64)),
        (Some(Value::Float(a)), Value::Float(b)) => Value::Float(a + b),
        _ => {
            return Err(Error::invalid(format!("cannot $inc field {}", name)));
        }
    };

    if matches!(new_value, Value::Float(n) if !n.is_finite()) {
        return Err(Error::invalid(format!("$inc on {} is out of range", name)));
    }
    doc.set_path(name, new_value)
}

fn multiply(doc: &mut Document, name: &str, factor: &Value) -> Result<(), Error> {
    let new_value = match (doc.get_path(name), factor) {
        // as in MongoDB, a missing field is 0 of the factor's kind
        (None, Value::Int(_)) => Value::Int(0),
        (None, Value::Float(_)) => Value::Float(0.0),
        (Some(Value::Int(a)), Value::Int(b)) => {
            Value::Int(a.checked_mul(*b).ok_or_else(|| Error::invalid("integer overflow"))?)
        }
        (Some(Value::Int(a)), Value::Float(b)) => Value::Float((*a as f64) * b),
        (Some(Value::Float(a)), Value::Int(b)) => Value::Float(a * (*b as f64)),
        (Some(Value::Float(a)), Value::Float(b)) => Value::Float(a * b),
        _ => {
            return Err(Error::invalid(format!("cannot $mul field {}", name)));
        }
    };

    if matches!(new_value, Value::Float(n) if !n.is_finite()) {
        return Err(Error::invalid(format!("$mul on {} is out of range", name)));
    }
    doc.set_path(name, new_value)
}

struct Push<'a> {
    values: Vec<&'a Value>,
    position: Option<i64>,
    slice: Option<i64>,
    // true for ascending, and the field of the elements to sort by
    sort: Option<(bool, Option<&'a str>)>,
}

// the value to add, or {"$each": [...]} with modifiers. $addToSet has $each and no more. A document with names
// starting with $ has to be $each, or what is pushed couldn't be stored
fn push_spec<'a>(arg: &'a Value, op: &str) -> Result<Push<'a>, Error> {
    let mut spec = Push { values: Vec::new(), position: None, slice: None, sort: None };
    let Value::Document(modifiers) = arg else {
        spec.values.push(arg);
        return Ok(spec);
    };
    let Some(each) = modifiers.fields.get("$each") else {
        spec.values.push(arg);
        return Ok(spec);
    };

    let Value::Array(items) = each else {
        return Err(Error::invalid("$each needs an array"));
    };
    spec.values = items.iter().collect();

    for (name, value) in &modifiers.fields {
        match (name, value) {
            ("$each", _) => {}
            ("$position" | "$slice" | "$sort", _) if op == "$addToSet" => {
                return Err(Error::invalid(format!("$addToSet takes $each and no {}", name)));
            }
            ("$position", Value::Int(n)) => {
                spec.position = Some(*n);
            }
            ("$slice", Value::Int(n)) => {
                spec.slice = Some(*n);
            }
            ("$sort", Value::Int(direction @ (1 | -1))) => {
                spec.sort = Some((*direction == 1, None));
            }
            ("$sort", Value::Document(by)) if by.fields.len() == 1 => {
                // one field, since a document has no order of its fields to sort by
                if let Some((field, Value::Int(direction @ (1 | -1)))) = by.fields.iter().next() {
                    spec.sort = Some((*direction == 1, Some(field)));
                } else {
                    return Err(Error::invalid("$sort takes 1, -1 or {field: 1 or -1}"));
                }
            }
            ("$position" | "$slice", _) => {
                return Err(Error::invalid(format!("{} needs a whole number", name)));
            }
            ("$sort", _) => {
                return Err(Error::invalid("$sort takes 1, -1 or {field: 1 or -1}, one field"));
            }
            _ => {
                return Err(Error::invalid(format!("{} is not a modifier of {}", name, op)));
            }
        }
    }
    Ok(spec)
}

fn push(doc: &mut Document, name: &str, arg: &Value, unique: bool) -> Result<(), Error> {
    let spec = push_spec(arg, if unique { "$addToSet" } else { "$push" })?;
    match doc.get_path_mut(name) {
        Some(Value::Array(items)) => {
            add(items, &spec, unique);
            Ok(())
        }
        Some(_) => {
            let op = if unique { "$addToSet" } else { "$push" };
            Err(Error::invalid(format!("cannot {} to field {}, it is not an array", op, name)))
        }
        None => {
            let mut items = Vec::new();
            add(&mut items, &spec, unique);
            doc.set_path(name, Value::Array(items))
        }
    }
}

// puts in the values, sorts, then cuts, as MongoDB does. Sorting uses the total order of `find`, so a replay
// of the log gets the same array
fn add(items: &mut Vec<Value>, spec: &Push, unique: bool) {
    if unique {
        for value in &spec.values {
            if !items.iter().any(|item| item.equals(value)) {
                items.push((*value).clone());
            }
        }
        return;
    }

    let at = match spec.position {
        None => items.len(),
        Some(n) if n >= 0 => (n as usize).min(items.len()),
        Some(n) => items.len().saturating_sub(n.unsigned_abs() as usize),
    };
    items.splice(
        at..at,
        spec.values.iter().map(|value| (*value).clone())
    );

    if let Some((ascending, field)) = spec.sort {
        items.sort_by(|a, b| {
            let order = sort_key(field, a).sort_cmp(sort_key(field, b));
            if ascending {
                order
            } else {
                order.reverse()
            }
        });
    }

    match spec.slice {
        Some(n) if n >= 0 => items.truncate(n as usize),
        Some(n) => {
            let drop = items.len().saturating_sub(n.unsigned_abs() as usize);
            items.drain(..drop);
        }
        None => {}
    }
}

fn sort_key<'a>(field: Option<&str>, value: &'a Value) -> &'a Value {
    match (field, value) {
        (Some(field), Value::Document(doc)) => doc.get_path(field).unwrap_or(&NULL),
        (Some(_), _) => &NULL,
        (None, value) => value,
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

// true, or {"$type": "date"}, the only kind of time there is
fn current_date(arg: &Value) -> Result<(), Error> {
    let date_type = |spec: &Document| {
        spec.fields.len() == 1 &&
            matches!(spec.fields.get("$type"), Some(Value::String(kind)) if kind == "date")
    };
    match arg {
        Value::Bool(true) => Ok(()),
        Value::Document(spec) if date_type(spec) => Ok(()),
        _ => Err(Error::invalid("$currentDate needs true or {\"$type\": \"date\"}")),
    }
}

// makes an update with $currentDate fit to be logged: a replay would get another time, so the time goes in as a
// $set of one date before it is applied. None if there is nothing to change
pub fn stamp_time(update: &Document, at: i64) -> Result<Option<Document>, Error> {
    let Some(Value::Document(targets)) = update.fields.get("$currentDate") else {
        return Ok(None);
    };
    let mut set = match update.fields.get("$set") {
        None => Document::new(),
        Some(Value::Document(set)) => set.clone(),
        // validate_update names what is wrong with it
        Some(_) => {
            return Ok(None);
        }
    };
    for (name, arg) in &targets.fields {
        current_date(arg)?;
        if set.fields.insert(name, Value::Date(at)).is_some() {
            return Err(Error::invalid(format!("the updates to {} and {} overlap", name, name)));
        }
    }

    let mut stamped = update.clone();
    stamped.fields.remove("$currentDate");
    stamped.fields.insert("$set", Value::Document(set));
    Ok(Some(stamped))
}

fn pull_all(doc: &mut Document, name: &str, wanted: &Value) -> Result<(), Error> {
    let Value::Array(wanted) = wanted else {
        return Err(Error::invalid("$pullAll needs an array"));
    };
    match doc.get_path_mut(name) {
        Some(Value::Array(items)) => {
            items.retain(|item| !wanted.iter().any(|value| item.equals(value)));
            Ok(())
        }
        Some(_) =>
            Err(Error::invalid(format!("cannot $pullAll from field {}, it is not an array", name))),
        None => Ok(()),
    }
}

// {"and": n}, {"or": n} or {"xor": n}, one only
fn bit_operation(arg: &Value) -> Result<(&str, i64), Error> {
    if let Value::Document(spec) = arg {
        if let (1, Some((name, Value::Int(n)))) = (spec.fields.len(), spec.fields.iter().next()) {
            if matches!(name, "and" | "or" | "xor") {
                return Ok((name, *n));
            }
        }
    }
    Err(Error::invalid("$bit needs {\"and\": n}, {\"or\": n} or {\"xor\": n}, with a whole number"))
}

// a missing field is 0, as in MongoDB
fn bit(doc: &mut Document, name: &str, arg: &Value) -> Result<(), Error> {
    let (how, n) = bit_operation(arg)?;
    let current = match doc.get_path(name) {
        None => 0,
        Some(Value::Int(current)) => *current,
        Some(_) => {
            return Err(
                Error::invalid(format!("cannot $bit field {}, it is not a whole number", name))
            );
        }
    };
    let result = match how {
        "and" => current & n,
        "or" => current | n,
        _ => current ^ n,
    };
    doc.set_path(name, Value::Int(result))
}

fn pop(doc: &mut Document, name: &str, which: &Value) -> Result<(), Error> {
    match doc.get_path_mut(name) {
        Some(Value::Array(items)) => {
            if !items.is_empty() {
                if matches!(which, Value::Int(1)) {
                    items.pop();
                } else {
                    items.remove(0);
                }
            }
            Ok(())
        }
        Some(_) =>
            Err(Error::invalid(format!("cannot $pop from field {}, it is not an array", name))),
        None => Ok(()),
    }
}

// $min and $max: the value goes in if there is none, or if it comes first (last) in sort order
fn keep(doc: &mut Document, name: &str, value: &Value, replaces: Ordering) -> Result<(), Error> {
    match doc.get_path(name) {
        Some(current) if value.sort_cmp(current) != replaces => Ok(()),
        _ => doc.set_path(name, value.clone()),
    }
}

// a name that is a number could be a position in an array, which can't be renamed
fn rename_target<'a>(name: &str, parts: &[&str], target: &'a Value) -> Result<Vec<&'a str>, Error> {
    let Value::String(new) = target else {
        return Err(Error::invalid(format!("$rename needs the new name of {} as a string", name)));
    };
    let new_parts: Vec<&str> = new.split('.').collect();
    let position = |part: &&str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if new_parts.iter().copied().any(bad_field_name) {
        return Err(Error::invalid(format!("{:?} is not a field name", new)));
    }
    if new_parts[0] == "_id" {
        return Err(Error::invalid("_id cannot be changed"));
    }
    if parts.iter().any(position) || new_parts.iter().any(position) {
        return Err(Error::invalid("a position in an array can't be renamed"));
    }
    if name == new {
        return Err(Error::invalid(format!("$rename of {} to the same name", name)));
    }
    Ok(new_parts)
}

// moves the value over what the new name had, and leaves a missing field alone. It doesn't go through arrays,
// since which element is meant is not clear
fn rename(doc: &mut Document, name: &str, target: &Value) -> Result<(), Error> {
    let Value::String(new) = target else {
        return Err(Error::invalid("$rename needs a string"));
    };
    match take(doc, name)? {
        Some(value) => doc.set_path(new, value),
        None => Ok(()),
    }
}

fn take(doc: &mut Document, path: &str) -> Result<Option<Value>, Error> {
    let Some((first, rest)) = path.split_once('.') else {
        return Ok(doc.fields.remove(path));
    };
    match doc.fields.get_mut(first) {
        Some(Value::Document(inner)) => take(inner, rest),
        Some(Value::Array(_)) =>
            Err(Error::invalid(format!("cannot $rename {}, it goes through an array", path))),
        _ => Ok(None),
    }
}

fn pull(doc: &mut Document, name: &str, condition: &Value) -> Result<(), Error> {
    match doc.get_path_mut(name) {
        Some(Value::Array(items)) => {
            let test = Element::pulled(condition)?;
            items.retain(|item| !test.holds(item));
            Ok(())
        }
        Some(_) =>
            Err(Error::invalid(format!("cannot $pull from field {}, it is not an array", name))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn update(op: &str, pairs: Vec<(&str, Value)>) -> Document {
        Document::from_pairs(vec![(op, Value::Document(Document::from_pairs(pairs)))])
    }

    fn person() -> Document {
        Document::from_pairs(vec![("name", s("Dylan")), ("age", Value::Int(25))])
    }

    #[test]
    fn set_adds_and_overwrites() {
        let mut doc = person();
        let change = update("$set", vec![("name", s("Sam")), ("city", s("Leeds"))]);
        apply_update(&mut doc, &change).unwrap();

        assert!(matches!(doc.fields.get("name"), Some(Value::String(n)) if n == "Sam"));
        assert!(matches!(doc.fields.get("city"), Some(Value::String(c)) if c == "Leeds"));
    }

    #[test]
    fn inc_adds_to_numbers() {
        let mut doc = person();
        apply_update(&mut doc, &update("$inc", vec![("age", Value::Int(1))])).unwrap();
        assert!(matches!(doc.fields.get("age"), Some(Value::Int(26))));

        apply_update(&mut doc, &update("$inc", vec![("age", Value::Float(0.5))])).unwrap();
        assert!(matches!(doc.fields.get("age"), Some(Value::Float(n)) if *n == 26.5));
    }

    #[test]
    fn inc_creates_a_missing_field() {
        let mut doc = person();
        apply_update(&mut doc, &update("$inc", vec![("visits", Value::Int(1))])).unwrap();
        assert!(matches!(doc.fields.get("visits"), Some(Value::Int(1))));
    }

    #[test]
    fn inc_errors() {
        let mut doc = person();
        assert!(apply_update(&mut doc, &update("$inc", vec![("name", Value::Int(1))])).is_err());
        assert!(apply_update(&mut doc, &update("$inc", vec![("age", s("one"))])).is_err());

        doc.fields.insert(String::from("big"), Value::Int(i64::MAX));
        assert!(apply_update(&mut doc, &update("$inc", vec![("big", Value::Int(1))])).is_err());
    }

    #[test]
    fn id_cannot_be_changed() {
        let mut doc = person();
        assert!(apply_update(&mut doc, &update("$set", vec![("_id", Value::Int(1))])).is_err());
    }

    #[test]
    fn bad_updates_are_errors() {
        let mut doc = person();
        assert!(apply_update(&mut doc, &update("$nope", vec![("age", Value::Int(1))])).is_err());

        let not_a_document = Document::from_pairs(vec![("$set", Value::Int(1))]);
        assert!(apply_update(&mut doc, &not_a_document).is_err());
    }

    fn with_address() -> Document {
        let city = Document::from_pairs(vec![("name", s("Leeds")), ("zip", Value::Int(10))]);
        let address = Document::from_pairs(vec![("city", Value::Document(city))]);
        Document::from_pairs(vec![("name", s("Dylan")), ("address", Value::Document(address))])
    }

    #[test]
    fn set_with_a_path() {
        let mut doc = with_address();
        let change = update(
            "$set",
            vec![("address.city.name", s("York")), ("address.line", s("1 High St"))]
        );
        apply_update(&mut doc, &change).unwrap();

        assert!(matches!(doc.get_path("address.city.name"), Some(Value::String(n)) if n == "York"));
        assert!(matches!(doc.get_path("address.line"), Some(Value::String(n)) if n == "1 High St"));
        assert!(matches!(doc.get_path("address.city.zip"), Some(Value::Int(10))));

        apply_update(&mut doc, &update("$set", vec![("a.b.c", Value::Int(1))])).unwrap();
        assert!(matches!(doc.get_path("a.b.c"), Some(Value::Int(1))));
    }

    #[test]
    fn inc_with_a_path() {
        let mut doc = with_address();
        apply_update(&mut doc, &update("$inc", vec![("address.city.zip", Value::Int(5))])).unwrap();
        assert!(matches!(doc.get_path("address.city.zip"), Some(Value::Int(15))));

        apply_update(&mut doc, &update("$inc", vec![("stats.visits", Value::Int(1))])).unwrap();
        assert!(matches!(doc.get_path("stats.visits"), Some(Value::Int(1))));

        assert!(
            apply_update(
                &mut doc,
                &update("$inc", vec![("address.city.name", Value::Int(1))])
            ).is_err()
        );
    }

    #[test]
    fn a_path_cannot_go_through_a_value_that_is_not_a_document() {
        let mut doc = with_address();
        assert!(apply_update(&mut doc, &update("$set", vec![("name.first", s("D"))])).is_err());
        assert!(
            apply_update(&mut doc, &update("$inc", vec![("name.count", Value::Int(1))])).is_err()
        );
    }

    #[test]
    fn id_cannot_be_changed_by_a_path_either() {
        let mut doc = with_address();
        assert!(apply_update(&mut doc, &update("$set", vec![("_id.x", Value::Int(1))])).is_err());
        assert!(apply_update(&mut doc, &update("$inc", vec![("_id", Value::Int(1))])).is_err());
        assert!(apply_update(&mut doc, &update("$set", vec![("_idea", Value::Int(1))])).is_ok());
    }

    #[test]
    fn set_refuses_bad_names_in_the_path_and_the_value() {
        let mut doc = with_address();
        for path in ["a..b", ".a", "a.", "$a", "a.$b"] {
            assert!(
                apply_update(&mut doc, &update("$set", vec![(path, Value::Int(1))])).is_err(),
                "{:?}",
                path
            );
        }

        let bad_value = Value::Document(Document::from_pairs(vec![("x.y", Value::Int(1))]));
        assert!(apply_update(&mut doc, &update("$set", vec![("a", bad_value)])).is_err());
        let bad_in_array = Value::Array(
            vec![Value::Document(Document::from_pairs(vec![("$x", Value::Int(1))]))]
        );
        assert!(apply_update(&mut doc, &update("$set", vec![("a", bad_in_array)])).is_err());
    }

    fn with_lists() -> Document {
        let item = |price: i64|
            Value::Document(Document::from_pairs(vec![("price", Value::Int(price))]));
        Document::from_pairs(
            vec![
                ("scores", Value::Array(vec![Value::Int(1), Value::Int(2)])),
                ("items", Value::Array(vec![item(5), item(7)]))
            ]
        )
    }

    #[test]
    fn set_and_inc_with_a_position() {
        let mut doc = with_lists();
        apply_update(&mut doc, &update("$set", vec![("scores.0", Value::Int(10))])).unwrap();
        apply_update(&mut doc, &update("$inc", vec![("scores.1", Value::Int(5))])).unwrap();
        apply_update(&mut doc, &update("$inc", vec![("items.1.price", Value::Int(1))])).unwrap();
        apply_update(&mut doc, &update("$set", vec![("items.0.name", s("a"))])).unwrap();

        assert!(matches!(doc.get_path("scores.0"), Some(Value::Int(10))));
        assert!(matches!(doc.get_path("scores.1"), Some(Value::Int(7))));
        assert!(matches!(doc.get_path("items.1.price"), Some(Value::Int(8))));
        assert!(matches!(doc.get_path("items.0.name"), Some(Value::String(n)) if n == "a"));
    }

    #[test]
    fn set_and_inc_can_add_to_the_end_of_an_array() {
        let mut doc = with_lists();
        apply_update(&mut doc, &update("$set", vec![("scores.2", Value::Int(3))])).unwrap();
        apply_update(&mut doc, &update("$inc", vec![("scores.3", Value::Int(4))])).unwrap();
        assert!(matches!(doc.get_path("scores"), Some(Value::Array(items)) if items.len() == 4));
        assert!(matches!(doc.get_path("scores.3"), Some(Value::Int(4))));
    }

    #[test]
    fn a_position_past_the_end_or_a_name_in_an_array_is_an_error() {
        let mut doc = with_lists();
        for path in [
            "scores.5",
            "scores.x",
            "scores.-1",
            "scores.01",
            "scores.99999999999",
            "items.0.price.x",
        ] {
            assert!(
                apply_update(&mut doc, &update("$set", vec![(path, Value::Int(1))])).is_err(),
                "{}",
                path
            );
        }
        assert!(
            apply_update(&mut doc, &update("$inc", vec![("scores.5", Value::Int(1))])).is_err()
        );
        assert!(apply_update(&mut doc, &update("$inc", vec![("scores", Value::Int(1))])).is_err());
    }

    #[test]
    fn a_failed_update_with_arrays_leaves_nothing_half_done_for_the_caller_to_see() {
        // apply_update says it can leave a copy half changed, which is why callers pass a copy
        let original = with_lists();
        let mut copy = original.clone();
        let both = Document::from_pairs(
            vec![(
                "$set",
                Value::Document(
                    Document::from_pairs(
                        vec![("scores.0", Value::Int(9)), ("scores.9", Value::Int(9))]
                    )
                ),
            )]
        );
        assert!(apply_update(&mut copy, &both).is_err());
        assert!(matches!(original.get_path("scores.0"), Some(Value::Int(1))));
    }

    #[test]
    fn targets_that_overlap_are_refused_so_that_order_cannot_matter() {
        let both = |first: (&str, &str, Value), second: (&str, &str, Value)| {
            let target = |op: &str, path: &str, value: Value| {
                (op.to_string(), Value::Document(Document::from_pairs(vec![(path, value)])))
            };
            let mut fields = crate::document::fields::Fields::new();
            let (op1, v1) = target(first.0, first.1, first.2);
            let (op2, v2) = target(second.0, second.1, second.2);
            if op1 == op2 {
                let Value::Document(d1) = v1 else { unreachable!() };
                let Value::Document(d2) = v2 else { unreachable!() };
                let mut merged = d1.fields;
                merged.extend(d2.fields);
                fields.insert(op1, Value::Document(Document { fields: merged }));
            } else {
                fields.insert(op1, v1);
                fields.insert(op2, v2);
            }
            validate_update(&(Document { fields }))
        };
        let n = Value::Int(1);

        assert!(both(("$set", "a", n.clone()), ("$inc", "a", n.clone())).is_err());
        assert!(both(("$set", "a", n.clone()), ("$inc", "a.b", n.clone())).is_err());
        assert!(both(("$set", "a.b", n.clone()), ("$set", "a", n.clone())).is_err());
        assert!(both(("$set", "a.b.c", n.clone()), ("$inc", "a.b", n.clone())).is_err());
        assert!(both(("$set", "list.0", n.clone()), ("$set", "list", n.clone())).is_err());
        // a path in between in plain text order does not hide it: "a-x" sorts between "a" and "a.b"
        let update = Document::from_pairs(
            vec![(
                "$set",
                Value::Document(
                    Document::from_pairs(
                        vec![("a", n.clone()), ("a-x", n.clone()), ("a.b", n.clone())]
                    )
                ),
            )]
        );
        assert!(validate_update(&update).is_err());
        assert!(both(("$set", "a", n.clone()), ("$inc", "ab", n.clone())).is_ok());
        assert!(both(("$set", "a.b", n.clone()), ("$set", "a.c", n.clone())).is_ok());
        assert!(both(("$set", "a.b", n.clone()), ("$inc", "a.bc", n.clone())).is_ok());
        assert!(both(("$set", "a.b", n.clone()), ("$inc", "b.a", n.clone())).is_ok());
    }

    #[test]
    fn many_targets_are_checked_without_comparing_every_pair() {
        // 100,000 targets would be 5 billion pairs
        let fields: Vec<(String, Value)> = (0..100_000)
            .map(|i| (format!("f{}.x", i), Value::Int(1)))
            .collect();
        let targets = Document { fields: fields.into_iter().collect() };
        let update = Document::from_pairs(vec![("$set", Value::Document(targets))]);

        let start = std::time::Instant::now();
        assert!(validate_update(&update).is_ok());
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn an_update_gives_the_same_document_whatever_order_the_maps_are_in() {
        // each map is made with its own random order, so many rounds see many orders
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let mut doc = with_lists();
            let both = Document::from_pairs(
                vec![
                    (
                        "$set",
                        Value::Document(
                            Document::from_pairs(
                                vec![
                                    ("a", Value::Int(10)),
                                    ("scores.0", Value::Int(7)),
                                    ("x.y", s("deep"))
                                ]
                            )
                        ),
                    ),
                    (
                        "$inc",
                        Value::Document(
                            Document::from_pairs(
                                vec![
                                    ("b", Value::Int(1)),
                                    ("scores.1", Value::Int(5)),
                                    ("items.0.price", Value::Int(2))
                                ]
                            )
                        ),
                    )
                ]
            );
            apply_update(&mut doc, &both).unwrap();
            seen.insert(crate::document::json::to_json(&Value::Document(doc)));
        }
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn a_bad_update_is_an_error_whether_or_not_it_would_match_anything() {
        let bad = [
            Document::from_pairs(
                vec![("$nope", Value::Document(Document::from_pairs(vec![("a", Value::Int(1))])))]
            ),
            Document::from_pairs(vec![("$set", Value::Int(1))]),
            update("$set", vec![("_id", Value::Int(1))]),
            update("$set", vec![("_id.x", Value::Int(1))]),
            update("$set", vec![("a..b", Value::Int(1))]),
            update("$set", vec![("$a", Value::Int(1))]),
            update(
                "$set",
                vec![("a", Value::Document(Document::from_pairs(vec![("b.c", Value::Int(1))])))]
            ),
            update("$inc", vec![("a", s("1"))]),
            update("$inc", vec![("a", Value::Array(vec![]))]),
            update("$inc", vec![("a", Value::Null)]),
        ];
        for update in &bad {
            assert!(validate_update(update).is_err());
        }
        assert!(validate_update(&Document::new()).is_ok());
        assert!(validate_update(&update("$inc", vec![("a", Value::Float(0.5))])).is_ok());
    }

    #[test]
    fn an_update_that_would_nest_too_deep_is_a_limit_error() {
        let long = vec!["a"; 150].join(".");
        let error = validate_update(
            &update("$set", vec![(long.as_str(), Value::Int(1))])
        ).unwrap_err();
        assert!(matches!(error, Error::Limit(_)));
        let error = validate_update(
            &update("$inc", vec![(long.as_str(), Value::Int(1))])
        ).unwrap_err();
        assert!(matches!(error, Error::Limit(_)));
        let long = vec!["a"; 20_000].join(".");
        assert!(validate_update(&update("$set", vec![(long.as_str(), Value::Int(1))])).is_err());
    }

    #[test]
    fn inc_that_leaves_the_range_of_a_float_is_refused() {
        let mut doc = Document::from_pairs(vec![("x", Value::Float(1e308))]);
        assert!(apply_update(&mut doc, &update("$inc", vec![("x", Value::Float(1e308))])).is_err());
        assert!(matches!(doc.get_path("x"), Some(Value::Float(n)) if *n == 1e308));
        let mut doc = Document::from_pairs(vec![("x", Value::Int(1))]);
        assert!(
            apply_update(&mut doc, &update("$inc", vec![("x", Value::Float(f64::MAX))])).is_ok()
        );
        assert!(
            apply_update(&mut doc, &update("$inc", vec![("x", Value::Float(f64::MAX))])).is_err()
        );
    }

    fn json(text: &str) -> Document {
        let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
            panic!("not a document: {}", text)
        };
        doc
    }

    fn after(doc: &str, change: &str) -> String {
        let mut doc = json(doc);
        apply_update(&mut doc, &json(change)).unwrap();
        crate::document::json::to_json(&Value::Document(doc))
    }

    fn refused(doc: &str, change: &str) -> bool {
        let mut doc = json(doc);
        apply_update(&mut doc, &json(change)).is_err()
    }

    #[test]
    fn unset_takes_a_field_away_and_leaves_missing_ones_alone() {
        assert_eq!(after(r#"{"a":1,"b":2}"#, r#"{"$unset":{"a":""}}"#), r#"{"b":2}"#);
        assert_eq!(after(r#"{"a":1,"b":2}"#, r#"{"$unset":{"a":1,"b":true}}"#), "{}");
        assert_eq!(after(r#"{"a":1}"#, r#"{"$unset":{"zzz":""}}"#), r#"{"a":1}"#);
        assert_eq!(after(r#"{"a":{"b":1,"c":2}}"#, r#"{"$unset":{"a.b":""}}"#), r#"{"a":{"c":2}}"#);
        assert_eq!(after(r#"{"a":1}"#, r#"{"$unset":{"x.y.z":""}}"#), r#"{"a":1}"#);
        assert_eq!(after(r#"{"a":1}"#, r#"{"$unset":{"a.b":""}}"#), r#"{"a":1}"#);
        assert_eq!(after(r#"{"a":[1,2,3]}"#, r#"{"$unset":{"a.1":""}}"#), r#"{"a":[1,null,3]}"#);
        assert_eq!(after(r#"{"a":[1,2,3]}"#, r#"{"$unset":{"a.7":""}}"#), r#"{"a":[1,2,3]}"#);
        assert_eq!(
            after(r#"{"a":[{"b":1,"c":2}]}"#, r#"{"$unset":{"a.0.b":""}}"#),
            r#"{"a":[{"c":2}]}"#
        );
        assert!(refused(r#"{"a":1}"#, r#"{"$unset":{"_id":""}}"#));
        assert!(refused(r#"{"a":1}"#, r#"{"$unset":{"a":"","a.b":""}}"#));
        assert!(refused(r#"{"a":1}"#, r#"{"$unset":5}"#));
    }

    #[test]
    fn mul_multiplies_and_a_missing_field_becomes_zero() {
        assert_eq!(after(r#"{"a":4}"#, r#"{"$mul":{"a":3}}"#), r#"{"a":12}"#);
        assert_eq!(after(r#"{"a":4}"#, r#"{"$mul":{"a":0.5}}"#), r#"{"a":2.0}"#);
        assert_eq!(after(r#"{"a":1.5}"#, r#"{"$mul":{"a":2}}"#), r#"{"a":3.0}"#);
        assert_eq!(after(r#"{"a":-2}"#, r#"{"$mul":{"a":-3}}"#), r#"{"a":6}"#);
        assert_eq!(after(r#"{"a":1}"#, r#"{"$mul":{"b":5}}"#), r#"{"a":1,"b":0}"#);
        assert_eq!(after(r#"{"a":1}"#, r#"{"$mul":{"b":5.5}}"#), r#"{"a":1,"b":0.0}"#);
        assert_eq!(after(r#"{"a":{"n":2}}"#, r#"{"$mul":{"a.n":5}}"#), r#"{"a":{"n":10}}"#);
        assert!(refused(r#"{"a":9223372036854775807}"#, r#"{"$mul":{"a":2}}"#));
        assert!(refused(r#"{"a":1e308}"#, r#"{"$mul":{"a":10}}"#));
        assert!(refused(r#"{"a":"x"}"#, r#"{"$mul":{"a":2}}"#));
        assert!(refused(r#"{"a":2}"#, r#"{"$mul":{"a":"x"}}"#));
        assert!(refused(r#"{"a":2}"#, r#"{"$mul":{"a":null}}"#));
        assert!(refused(r#"{"a":2}"#, r#"{"$mul":{"a":1,"a.b":1}}"#));
    }

    #[test]
    fn push_adds_to_the_end_of_an_array_and_makes_one_if_there_is_none() {
        assert_eq!(after(r#"{"a":[1]}"#, r#"{"$push":{"a":2}}"#), r#"{"a":[1,2]}"#);
        assert_eq!(after(r#"{"a":[]}"#, r#"{"$push":{"a":[1,2]}}"#), r#"{"a":[[1,2]]}"#);
        assert_eq!(after(r#"{"a":1}"#, r#"{"$push":{"b":"x"}}"#), r#"{"a":1,"b":["x"]}"#);
        assert_eq!(after(r#"{"a":[1]}"#, r#"{"$push":{"a":{"k":1}}}"#), r#"{"a":[1,{"k":1}]}"#);
        assert_eq!(after(r#"{"a":[1]}"#, r#"{"$push":{"a":null}}"#), r#"{"a":[1,null]}"#);
        assert_eq!(after(r#"{"a":{"b":[1]}}"#, r#"{"$push":{"a.b":2}}"#), r#"{"a":{"b":[1,2]}}"#);
        assert_eq!(after(r#"{"a":[[1],[2]]}"#, r#"{"$push":{"a.1":3}}"#), r#"{"a":[[1],[2,3]]}"#);
        assert_eq!(after(r#"{}"#, r#"{"$push":{"a.b.c":1}}"#), r#"{"a":{"b":{"c":[1]}}}"#);
        assert_eq!(after(r#"{"a":[1]}"#, r#"{"$push":{"a":{"$each":[2,3]}}}"#), r#"{"a":[1,2,3]}"#);
        assert_eq!(after(r#"{"a":[1]}"#, r#"{"$push":{"a":{"$each":[]}}}"#), r#"{"a":[1]}"#);
        assert_eq!(after(r#"{}"#, r#"{"$push":{"a":{"$each":[]}}}"#), r#"{"a":[]}"#);
        assert_eq!(after(r#"{"a":[1]}"#, r#"{"$push":{"a":{"$each":[[5]]}}}"#), r#"{"a":[1,[5]]}"#);

        assert!(refused(r#"{"a":1}"#, r#"{"$push":{"a":2}}"#));
        assert!(refused(r#"{"a":{"b":1}}"#, r#"{"$push":{"a":2}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$push":{"a":{"$each":5}}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$push":{"a":{"$each":[1],"$nope":1}}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$push":{"a":{"$gt":1}}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$push":{"a":{"$each":[{"$x":1}]}}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$push":{"a":2,"a.0":3}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$push":5}"#));
    }

    #[test]
    fn push_is_kept_to_the_depth_a_document_can_have() {
        let push = |levels: usize| {
            let value = (0..levels).fold(Value::Int(1), |inner, _| Value::Array(vec![inner]));
            let targets = Document::from_pairs(vec![("a", value)]);
            Document::from_pairs(vec![("$push", Value::Document(targets))])
        };
        assert!(validate_update(&push(MAX_DOC_DEPTH - 2)).is_ok());
        assert!(validate_update(&push(MAX_DOC_DEPTH - 1)).is_err());
        assert!(validate_update(&push(MAX_DOC_DEPTH + 5)).is_err());
    }

    #[test]
    fn pull_takes_out_every_element_that_matches() {
        assert_eq!(after(r#"{"a":[1,2,1,3]}"#, r#"{"$pull":{"a":1}}"#), r#"{"a":[2,3]}"#);
        assert_eq!(after(r#"{"a":[1,2,1.0]}"#, r#"{"$pull":{"a":1}}"#), r#"{"a":[2]}"#);
        assert_eq!(after(r#"{"a":[1,2]}"#, r#"{"$pull":{"a":5}}"#), r#"{"a":[1,2]}"#);
        assert_eq!(after(r#"{"a":[1,1]}"#, r#"{"$pull":{"a":1}}"#), r#"{"a":[]}"#);
        assert_eq!(
            after(r#"{"a":["x","y",null]}"#, r#"{"$pull":{"a":null}}"#),
            r#"{"a":["x","y"]}"#
        );
        assert_eq!(after(r#"{"a":[1,5,9,12]}"#, r#"{"$pull":{"a":{"$gte":9}}}"#), r#"{"a":[1,5]}"#);
        assert_eq!(
            after(r#"{"a":[1,5,9,12]}"#, r#"{"$pull":{"a":{"$gt":1,"$lt":10}}}"#),
            r#"{"a":[1,12]}"#
        );
        assert_eq!(after(r#"{"a":[1,2,3]}"#, r#"{"$pull":{"a":{"$in":[1,3]}}}"#), r#"{"a":[2]}"#);
        assert_eq!(
            after(r#"{"a":[1,2,3]}"#, r#"{"$pull":{"a":{"$not":{"$gt":1}}}}"#),
            r#"{"a":[2,3]}"#
        );
        assert_eq!(
            after(r#"{"a":[{"k":1,"v":"x"},{"k":2,"v":"y"},3]}"#, r#"{"$pull":{"a":{"k":2}}}"#),
            r#"{"a":[{"k":1,"v":"x"},3]}"#
        );
        assert_eq!(
            after(r#"{"a":[{"k":1},{"k":5}]}"#, r#"{"$pull":{"a":{"k":{"$gt":2}}}}"#),
            r#"{"a":[{"k":1}]}"#
        );
        assert_eq!(after(r#"{"a":{"b":[1,2]}}"#, r#"{"$pull":{"a.b":2}}"#), r#"{"a":{"b":[1]}}"#);
        assert_eq!(after(r#"{"a":[[1,2],[3]]}"#, r#"{"$pull":{"a":[3]}}"#), r#"{"a":[[1,2]]}"#);
        assert_eq!(after(r#"{"a":1}"#, r#"{"$pull":{"b":1}}"#), r#"{"a":1}"#);

        assert!(refused(r#"{"a":1}"#, r#"{"$pull":{"a":1}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$pull":{"a":{"$nope":1}}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$pull":{"a":{"$mod":[0,1]}}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$pull":5}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$pull":{"a":1},"$push":{"a":2}}"#));
    }

    #[test]
    fn a_bad_pull_or_push_is_an_error_whether_or_not_anything_matches() {
        for change in [
            r#"{"$pull":{"a":{"$nope":1}}}"#,
            r#"{"$pull":{"a":{"$mod":[0,1]}}}"#,
            r#"{"$push":{"a":{"$each":5}}}"#,
            r#"{"$push":{"a":{"$gt":1}}}"#,
            r#"{"$mul":{"a":"x"}}"#,
        ] {
            assert!(validate_update(&json(change)).is_err(), "{}", change);
        }
        for change in [
            r#"{"$unset":{"a":""},"$push":{"b":1},"$pull":{"c":2},"$mul":{"d":2},"$set":{"e":1},"$inc":{"f":1}}"#,
        ] {
            assert!(validate_update(&json(change)).is_ok(), "{}", change);
        }
    }

    #[test]
    fn add_to_set_adds_what_is_not_there_yet() {
        assert_eq!(after(r#"{"a":[1,2]}"#, r#"{"$addToSet":{"a":3}}"#), r#"{"a":[1,2,3]}"#);
        assert_eq!(after(r#"{"a":[1,2]}"#, r#"{"$addToSet":{"a":2}}"#), r#"{"a":[1,2]}"#);
        // 2.0 is 2
        assert_eq!(after(r#"{"a":[1,2]}"#, r#"{"$addToSet":{"a":2.0}}"#), r#"{"a":[1,2]}"#);
        assert_eq!(after(r#"{}"#, r#"{"$addToSet":{"a":"x"}}"#), r#"{"a":["x"]}"#);
        assert_eq!(
            after(r#"{"a":[1]}"#, r#"{"$addToSet":{"a":{"$each":[1,2,2,3,1]}}}"#),
            r#"{"a":[1,2,3]}"#
        );
        assert_eq!(after(r#"{}"#, r#"{"$addToSet":{"a":{"$each":[5,5]}}}"#), r#"{"a":[5]}"#);
        assert_eq!(
            after(r#"{"a":[{"k":1}]}"#, r#"{"$addToSet":{"a":{"k":1}}}"#),
            r#"{"a":[{"k":1}]}"#
        );
        assert_eq!(
            after(r#"{"a":[{"k":1}]}"#, r#"{"$addToSet":{"a":{"k":2}}}"#),
            r#"{"a":[{"k":1},{"k":2}]}"#
        );
        assert_eq!(after(r#"{"a":[[1]]}"#, r#"{"$addToSet":{"a":[1]}}"#), r#"{"a":[[1]]}"#);

        assert!(refused(r#"{"a":1}"#, r#"{"$addToSet":{"a":2}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$addToSet":{"a":{"$each":[1],"$slice":1}}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$addToSet":{"a":{"$each":[1],"$position":0}}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$addToSet":{"a":{"$each":[1],"$sort":1}}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$addToSet":{"a":{"$gt":1}}}"#));
    }

    #[test]
    fn push_takes_position_sort_and_slice_in_that_order() {
        let push = |doc: &str, spec: &str| {
            after(doc, &format!(r#"{{"$push":{{"a":{{"$each":{}}}}}}}"#, spec))
        };
        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[8,9],"$position":1"#), r#"{"a":[1,8,9,2,3]}"#);
        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[8],"$position":0"#), r#"{"a":[8,1,2,3]}"#);
        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[8],"$position":99"#), r#"{"a":[1,2,3,8]}"#);
        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[8],"$position":-1"#), r#"{"a":[1,2,8,3]}"#);
        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[8],"$position":-99"#), r#"{"a":[8,1,2,3]}"#);

        assert_eq!(push(r#"{"a":[3,1]}"#, r#"[2],"$sort":1"#), r#"{"a":[1,2,3]}"#);
        assert_eq!(push(r#"{"a":[3,1]}"#, r#"[2],"$sort":-1"#), r#"{"a":[3,2,1]}"#);
        assert_eq!(push(r#"{"a":["b","a"]}"#, r#"["c"],"$sort":1"#), r#"{"a":["a","b","c"]}"#);
        assert_eq!(
            push(r#"{"a":[{"k":3},{"k":1}]}"#, r#"[{"k":2}],"$sort":{"k":1}"#),
            r#"{"a":[{"k":1},{"k":2},{"k":3}]}"#
        );
        assert_eq!(
            push(r#"{"a":[{"k":3},{"k":1}]}"#, r#"[{"k":2}],"$sort":{"k":-1}"#),
            r#"{"a":[{"k":3},{"k":2},{"k":1}]}"#
        );

        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[4,5],"$slice":3"#), r#"{"a":[1,2,3]}"#);
        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[4,5],"$slice":-3"#), r#"{"a":[3,4,5]}"#);
        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[4],"$slice":0"#), r#"{"a":[]}"#);
        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[4],"$slice":99"#), r#"{"a":[1,2,3,4]}"#);
        assert_eq!(push(r#"{"a":[1,2,3]}"#, r#"[4],"$slice":-99"#), r#"{"a":[1,2,3,4]}"#);

        assert_eq!(
            push(r#"{"a":[10,50,30]}"#, r#"[20,40,60],"$sort":-1,"$slice":5"#),
            r#"{"a":[60,50,40,30,20]}"#
        );
        assert_eq!(
            push(r#"{"a":[5,1]}"#, r#"[3],"$position":0,"$sort":1,"$slice":-2"#),
            r#"{"a":[3,5]}"#
        );
        assert_eq!(push(r#"{}"#, r#"[2,1],"$sort":1"#), r#"{"a":[1,2]}"#);

        for bad in [
            r#"[1],"$slice":"x""#,
            r#"[1],"$slice":1.5"#,
            r#"[1],"$position":"x""#,
            r#"[1],"$sort":2"#,
            r#"[1],"$sort":{"a":1,"b":1}"#,
            r#"[1],"$sort":{"a":2}"#,
            r#"[1],"$sort":{}"#,
            r#"[1],"$nope":1"#,
        ] {
            assert!(
                refused(r#"{"a":[]}"#, &format!(r#"{{"$push":{{"a":{{"$each":{}}}}}}}"#, bad)),
                "{}",
                bad
            );
        }
    }

    #[test]
    fn pop_takes_the_last_or_the_first() {
        assert_eq!(after(r#"{"a":[1,2,3]}"#, r#"{"$pop":{"a":1}}"#), r#"{"a":[1,2]}"#);
        assert_eq!(after(r#"{"a":[1,2,3]}"#, r#"{"$pop":{"a":-1}}"#), r#"{"a":[2,3]}"#);
        assert_eq!(after(r#"{"a":[]}"#, r#"{"$pop":{"a":1}}"#), r#"{"a":[]}"#);
        assert_eq!(after(r#"{"a":[1]}"#, r#"{"$pop":{"a":-1}}"#), r#"{"a":[]}"#);
        assert_eq!(after(r#"{"b":1}"#, r#"{"$pop":{"a":1}}"#), r#"{"b":1}"#);
        assert_eq!(after(r#"{"a":{"b":[1,2]}}"#, r#"{"$pop":{"a.b":1}}"#), r#"{"a":{"b":[1]}}"#);
        assert!(refused(r#"{"a":1}"#, r#"{"$pop":{"a":1}}"#));
        for bad in ["0", "2", "-2", "1.0", "\"1\"", "null", "true"] {
            assert!(refused(r#"{"a":[1]}"#, &format!(r#"{{"$pop":{{"a":{}}}}}"#, bad)), "{}", bad);
        }
    }

    #[test]
    fn min_and_max_keep_the_lower_or_the_higher() {
        assert_eq!(after(r#"{"a":5}"#, r#"{"$min":{"a":3}}"#), r#"{"a":3}"#);
        assert_eq!(after(r#"{"a":5}"#, r#"{"$min":{"a":8}}"#), r#"{"a":5}"#);
        assert_eq!(after(r#"{"a":5}"#, r#"{"$max":{"a":8}}"#), r#"{"a":8}"#);
        assert_eq!(after(r#"{"a":5}"#, r#"{"$max":{"a":3}}"#), r#"{"a":5}"#);
        assert_eq!(after(r#"{}"#, r#"{"$min":{"a":3}}"#), r#"{"a":3}"#);
        assert_eq!(after(r#"{}"#, r#"{"$max":{"a":3}}"#), r#"{"a":3}"#);
        // equal keeps what was there, so an int stays an int
        assert_eq!(after(r#"{"a":5}"#, r#"{"$max":{"a":5.0}}"#), r#"{"a":5}"#);
        assert_eq!(after(r#"{"a":5}"#, r#"{"$max":{"a":5.5}}"#), r#"{"a":5.5}"#);
        assert_eq!(after(r#"{"a":"b"}"#, r#"{"$min":{"a":"a"}}"#), r#"{"a":"a"}"#);
        assert_eq!(after(r#"{"a":{"b":4}}"#, r#"{"$max":{"a.b":9}}"#), r#"{"a":{"b":9}}"#);
        assert_eq!(after(r#"{"a":5}"#, r#"{"$min":{"a":"x"}}"#), r#"{"a":5}"#);
        assert_eq!(after(r#"{"a":5}"#, r#"{"$max":{"a":"x"}}"#), r#"{"a":"x"}"#);
        assert_eq!(after(r#"{"a":5}"#, r#"{"$min":{"a":null}}"#), r#"{"a":null}"#);
        assert!(refused(r#"{"a":5}"#, r#"{"$min":{"_id":1}}"#));
        assert!(refused(r#"{"a":5}"#, r#"{"$max":{"a":{"$x":1}}}"#));
        assert!(refused(r#"{"a":5}"#, r#"{"$min":{"a":1},"$max":{"a":9}}"#));
    }

    #[test]
    fn rename_moves_a_value_to_another_name() {
        assert_eq!(after(r#"{"a":1,"b":2}"#, r#"{"$rename":{"a":"c"}}"#), r#"{"b":2,"c":1}"#);
        assert_eq!(after(r#"{"a":1,"b":2}"#, r#"{"$rename":{"a":"b"}}"#), r#"{"b":1}"#);
        assert_eq!(after(r#"{"b":2}"#, r#"{"$rename":{"a":"c"}}"#), r#"{"b":2}"#);
        assert_eq!(
            after(r#"{"a":{"x":1,"y":2}}"#, r#"{"$rename":{"a.x":"a.z"}}"#),
            r#"{"a":{"y":2,"z":1}}"#
        );
        assert_eq!(after(r#"{"a":{"x":1}}"#, r#"{"$rename":{"a.x":"b"}}"#), r#"{"a":{},"b":1}"#);
        assert_eq!(after(r#"{"a":1}"#, r#"{"$rename":{"a":"p.q.r"}}"#), r#"{"p":{"q":{"r":1}}}"#);
        assert_eq!(after(r#"{"a":[1,2]}"#, r#"{"$rename":{"a":"b"}}"#), r#"{"b":[1,2]}"#);
        assert_eq!(
            after(r#"{"a":1,"b":2}"#, r#"{"$rename":{"a":"x","b":"y"}}"#),
            r#"{"x":1,"y":2}"#
        );

        for change in [
            r#"{"$rename":{"a":"a"}}"#,
            r#"{"$rename":{"a":5}}"#,
            r#"{"$rename":{"a":""}}"#,
            r#"{"$rename":{"a":"$b"}}"#,
            r#"{"$rename":{"a":"b..c"}}"#,
            r#"{"$rename":{"_id":"x"}}"#,
            r#"{"$rename":{"x":"_id"}}"#,
            r#"{"$rename":{"x":"_id.y"}}"#,
            r#"{"$rename":{"a.0":"b"}}"#,
            r#"{"$rename":{"a":"b.1"}}"#,
            r#"{"$rename":{"a":"b","b":"c"}}"#,
            r#"{"$rename":{"a":"c","b":"c"}}"#,
            r#"{"$rename":{"a":"b"},"$set":{"b":1}}"#,
            r#"{"$rename":{"a":"b.c"},"$set":{"b":1}}"#,
            r#"{"$rename":{"a":"a.b"}}"#,
        ] {
            assert!(refused(r#"{"a":1,"b":2}"#, change), "{}", change);
        }
        // through an array, which element is meant is not clear
        assert!(refused(r#"{"a":[{"x":1}]}"#, r#"{"$rename":{"a.x":"b"}}"#));
        assert!(refused(r#"{"a":1,"b":2}"#, r#"{"$rename":{"a":"b.c"}}"#));
        assert_eq!(after(r#"{"a":{"b":1}}"#, r#"{"$rename":{"zzz.b":"c"}}"#), r#"{"a":{"b":1}}"#);
    }

    #[test]
    fn current_date_sets_the_time() {
        let before = now();
        let mut doc = json(r#"{"a":1}"#);
        apply_update(
            &mut doc,
            &json(r#"{"$currentDate":{"seen":true,"x.y":{"$type":"date"}}}"#)
        ).unwrap();
        let after = now();
        for path in ["seen", "x.y"] {
            let Some(Value::Date(ms)) = doc.get_path(path) else {
                panic!("{} is not a date", path)
            };
            assert!(before <= *ms && *ms <= after);
        }
        for bad in [
            "false",
            "1",
            r#""date""#,
            r#"{"$type":"timestamp"}"#,
            r#"{"$type":"date","x":1}"#,
            "{}",
            "null",
        ] {
            let change = format!(r#"{{"$currentDate":{{"a":{}}}}}"#, bad);
            assert!(refused(r#"{"a":1}"#, &change), "{}", change);
        }
        assert!(refused(r#"{}"#, r#"{"$currentDate":{"_id":true}}"#));
        assert!(refused(r#"{}"#, r#"{"$currentDate":{"a":true},"$set":{"a":1}}"#));
    }

    #[test]
    fn the_time_is_put_in_the_update_so_the_log_has_it() {
        let update = json(
            r#"{"$currentDate":{"a":true,"b.c":{"$type":"date"}},"$set":{"k":1},"$inc":{"n":1}}"#
        );
        let stamped = stamp_time(&update, 1234).unwrap().unwrap();
        assert!(!stamped.fields.contains_key("$currentDate"));
        assert_eq!(
            crate::document::json::to_json(&Value::Document(stamped.clone())),
            r#"{"$inc":{"n":1},"$set":{"a":{"$date":1234},"b.c":{"$date":1234},"k":1}}"#
        );
        assert!(validate_update(&stamped).is_ok());
        let mut doc = json(r#"{}"#);
        apply_validated(&mut doc, &stamped, &Document::new()).unwrap();
        assert!(matches!(doc.get_path("b.c"), Some(Value::Date(1234))));

        assert!(stamp_time(&json(r#"{"$set":{"a":1}}"#), 1).unwrap().is_none());
        let only = stamp_time(&json(r#"{"$currentDate":{"a":true}}"#), 7).unwrap().unwrap();
        assert_eq!(
            crate::document::json::to_json(&Value::Document(only)),
            r#"{"$set":{"a":{"$date":7}}}"#
        );
        assert!(stamp_time(&json(r#"{"$currentDate":{"a":5}}"#), 1).is_err());
        // a $set that isn't a document is left for validate_update to refuse
        assert!(stamp_time(&json(r#"{"$currentDate":{"a":true},"$set":5}"#), 1).unwrap().is_none());
    }

    #[test]
    fn a_current_date_that_clashes_with_a_set_is_an_error() {
        let clash = json(r#"{"$currentDate":{"a":true},"$set":{"a":1}}"#);
        assert!(stamp_time(&clash, 5).is_err());
        let inside = json(r#"{"$currentDate":{"a.b":true},"$set":{"a":1}}"#);
        let stamped = stamp_time(&inside, 5).unwrap().unwrap();
        assert!(validate_update(&stamped).is_err());
        let apart = json(r#"{"$currentDate":{"a":true},"$set":{"b":1}}"#);
        assert!(stamp_time(&apart, 5).unwrap().is_some());
    }

    const ID_ONE: &str = r#"{"$oid":"000000000000000000000001"}"#;
    const ID_TWO: &str = r#"{"$oid":"000000000000000000000002"}"#;

    #[test]
    fn set_can_repeat_the_id_and_set_on_insert_can_give_one() {
        let doc = format!(r#"{{"_id":{},"a":1}}"#, ID_ONE);
        let same = format!(r#"{{"$set":{{"_id":{},"a":2}}}}"#, ID_ONE);
        assert_eq!(after(&doc, &same), after(&doc, r#"{"$set":{"a":2}}"#));
        let other = format!(r#"{{"$set":{{"_id":{}}}}}"#, ID_TWO);
        assert!(refused(&doc, &other));
        let ignored = format!(r#"{{"$setOnInsert":{{"_id":{}}}}}"#, ID_TWO);
        assert_eq!(after(&doc, &ignored), after(&doc, r#"{"$set":{"a":1}}"#));

        for change in [
            r#"{"$set":{"_id":1}}"#,
            r#"{"$setOnInsert":{"_id":"x"}}"#,
            r#"{"$set":{"_id.x":1}}"#,
            r#"{"$inc":{"_id":1}}"#,
            r#"{"$unset":{"_id":""}}"#,
        ] {
            assert!(validate_update(&json(change)).is_err(), "{}", change);
        }

        let made = json(&format!(r#"{{"$setOnInsert":{{"_id":{}}},"$inc":{{"n":1}}}}"#, ID_TWO));
        assert!(validate_update(&made).is_ok());
        let mut fresh = Document::new();
        let for_new = crate::query::upsert::for_insert(&made).unwrap();
        apply_validated(&mut fresh, &for_new, &Document::new()).unwrap();
        assert_eq!(
            crate::document::json::to_json(&Value::Document(fresh)),
            format!(r#"{{"_id":{},"n":1}}"#, ID_TWO)
        );
        let mut seeded = json(&format!(r#"{{"_id":{}}}"#, ID_ONE));
        let for_new = crate::query::upsert::for_insert(&made).unwrap();
        assert!(apply_validated(&mut seeded, &for_new, &Document::new()).is_err());
    }

    #[test]
    fn pull_takes_and_or_nor_over_elements_that_are_documents() {
        let doc = r#"{"a":[{"x":1},{"y":2},{"x":3,"y":3}],"n":[1,2]}"#;
        assert_eq!(
            after(doc, r#"{"$pull":{"a":{"$or":[{"x":1},{"y":2}]}}}"#),
            r#"{"a":[{"x":3,"y":3}],"n":[1,2]}"#
        );
        assert_eq!(
            after(doc, r#"{"$pull":{"a":{"$and":[{"x":3},{"y":3}]}}}"#),
            r#"{"a":[{"x":1},{"y":2}],"n":[1,2]}"#
        );
        assert_eq!(
            after(doc, r#"{"$pull":{"a":{"$nor":[{"x":1}]}}}"#),
            r#"{"a":[{"x":1}],"n":[1,2]}"#
        );
        assert_eq!(
            after(doc, r#"{"$pull":{"n":{"$or":[{"x":1}]}}}"#),
            after(doc, r#"{"$set":{"n":[1,2]}}"#)
        );
        assert!(validate_update(&json(r#"{"$pull":{"a":{"$or":[{"x":{"$nope":1}}]}}}"#)).is_err());
        assert!(validate_update(&json(r#"{"$pull":{"a":{"$gt":1,"b":2}}}"#)).is_err());
    }

    #[test]
    fn pull_all_takes_out_every_listed_value() {
        assert_eq!(after(r#"{"a":[1,2,3,2,1]}"#, r#"{"$pullAll":{"a":[1,2]}}"#), r#"{"a":[3]}"#);
        assert_eq!(after(r#"{"a":[1,2,3]}"#, r#"{"$pullAll":{"a":[2.0]}}"#), r#"{"a":[1,3]}"#);
        assert_eq!(after(r#"{"a":[1,2,3]}"#, r#"{"$pullAll":{"a":[]}}"#), r#"{"a":[1,2,3]}"#);
        assert_eq!(after(r#"{"a":[1,2,3]}"#, r#"{"$pullAll":{"a":[9]}}"#), r#"{"a":[1,2,3]}"#);
        assert_eq!(
            after(r#"{"a":[{"k":1},{"k":2}]}"#, r#"{"$pullAll":{"a":[{"k":2}]}}"#),
            r#"{"a":[{"k":1}]}"#
        );
        // values, not conditions: this is a document to be equal to
        assert_eq!(after(r#"{"a":[1,5]}"#, r#"{"$pullAll":{"a":[{"$gt":0}]}}"#), r#"{"a":[1,5]}"#);
        assert_eq!(after(r#"{"b":1}"#, r#"{"$pullAll":{"a":[1]}}"#), r#"{"b":1}"#);
        assert!(refused(r#"{"a":1}"#, r#"{"$pullAll":{"a":[1]}}"#));
        assert!(refused(r#"{"a":[1]}"#, r#"{"$pullAll":{"a":1}}"#));
    }

    #[test]
    fn bit_applies_and_or_xor() {
        assert_eq!(after(r#"{"a":12}"#, r#"{"$bit":{"a":{"and":10}}}"#), r#"{"a":8}"#);
        assert_eq!(after(r#"{"a":12}"#, r#"{"$bit":{"a":{"or":3}}}"#), r#"{"a":15}"#);
        assert_eq!(after(r#"{"a":12}"#, r#"{"$bit":{"a":{"xor":5}}}"#), r#"{"a":9}"#);
        assert_eq!(after(r#"{"a":-1}"#, r#"{"$bit":{"a":{"and":255}}}"#), r#"{"a":255}"#);
        assert_eq!(after(r#"{}"#, r#"{"$bit":{"a":{"or":6}}}"#), r#"{"a":6}"#);
        assert_eq!(after(r#"{}"#, r#"{"$bit":{"a":{"and":6}}}"#), r#"{"a":0}"#);
        assert_eq!(after(r#"{"a":{"b":1}}"#, r#"{"$bit":{"a.b":{"xor":3}}}"#), r#"{"a":{"b":2}}"#);
        for bad in [
            r#"{"and":1.5}"#,
            r#"{"and":"1"}"#,
            r#"{"and":1,"or":2}"#,
            r#"{"nand":1}"#,
            r#"{}"#,
            "5",
        ] {
            assert!(refused(r#"{"a":1}"#, &format!(r#"{{"$bit":{{"a":{}}}}}"#, bad)), "{}", bad);
        }
        assert!(refused(r#"{"a":1.5}"#, r#"{"$bit":{"a":{"and":1}}}"#));
        assert!(refused(r#"{"a":"x"}"#, r#"{"$bit":{"a":{"and":1}}}"#));
    }

    fn found(doc: &str, filter: &str, change: &str) -> String {
        let mut doc = json(doc);
        let change = json(change);
        validate_update(&change).unwrap();
        apply_validated(&mut doc, &change, &json(filter)).unwrap();
        crate::document::json::to_json(&Value::Document(doc))
    }

    fn found_error(doc: &str, filter: &str, change: &str) -> bool {
        let mut doc = json(doc);
        let change = json(change);
        validate_update(&change).is_err() ||
            apply_validated(&mut doc, &change, &json(filter)).is_err()
    }

    #[test]
    fn dollar_brackets_updates_every_element() {
        assert_eq!(after(r#"{"a":[1,2,3]}"#, r#"{"$inc":{"a.$[]":10}}"#), r#"{"a":[11,12,13]}"#);
        assert_eq!(
            after(r#"{"i":[{"p":1},{"p":2}]}"#, r#"{"$set":{"i.$[].ok":true}}"#),
            r#"{"i":[{"ok":true,"p":1},{"ok":true,"p":2}]}"#
        );
        assert_eq!(
            after(r#"{"i":[{"p":1},{"p":2}]}"#, r#"{"$mul":{"i.$[].p":3}}"#),
            r#"{"i":[{"p":3},{"p":6}]}"#
        );
        assert_eq!(after(r#"{"a":[1,2]}"#, r#"{"$unset":{"a.$[]":""}}"#), r#"{"a":[null,null]}"#);
        assert_eq!(
            after(r#"{"i":[{"p":1,"q":2},{"p":3,"q":4}]}"#, r#"{"$unset":{"i.$[].p":""}}"#),
            r#"{"i":[{"q":2},{"q":4}]}"#
        );
        assert_eq!(
            after(r#"{"i":[{"t":["x"]},{"t":[]}]}"#, r#"{"$push":{"i.$[].t":"y"}}"#),
            r#"{"i":[{"t":["x","y"]},{"t":["y"]}]}"#
        );
        assert_eq!(
            after(r#"{"i":[{"t":[1,2,3]},{"t":[3]}]}"#, r#"{"$pull":{"i.$[].t":3}}"#),
            r#"{"i":[{"t":[1,2]},{"t":[]}]}"#
        );
        assert_eq!(after(r#"{"a":[5,1]}"#, r#"{"$min":{"a.$[]":3}}"#), r#"{"a":[3,1]}"#);
        assert_eq!(
            after(r#"{"a":[{"b":[1,2]},{"b":[3]}]}"#, r#"{"$inc":{"a.$[].b.$[]":1}}"#),
            r#"{"a":[{"b":[2,3]},{"b":[4]}]}"#
        );
        assert_eq!(after(r#"{"a":[]}"#, r#"{"$inc":{"a.$[]":1}}"#), r#"{"a":[]}"#);
        assert_eq!(
            after(r#"{"a":[1],"b":2}"#, r#"{"$inc":{"a.$[]":1,"b":1}}"#),
            r#"{"a":[2],"b":3}"#
        );

        assert!(refused(r#"{"b":1}"#, r#"{"$inc":{"a.$[]":1}}"#));
        assert!(refused(r#"{"a":5}"#, r#"{"$inc":{"a.$[]":1}}"#));
        assert!(refused(r#"{"a":{"b":1}}"#, r#"{"$inc":{"a.$[]":1}}"#));
        assert!(refused(r#"{"a":[1,"x"]}"#, r#"{"$inc":{"a.$[]":1}}"#));
    }

    #[test]
    fn dollar_brackets_with_a_name_updates_the_elements_an_array_filter_lets_through() {
        let with = |doc: &str, change: &str, filters: &str| {
            let mut doc = json(doc);
            let mut change = json(change);
            change.fields.insert(
                "$arrayFilters",
                json(&format!(r#"{{"f":{}}}"#, filters)).fields["f"].clone()
            );
            apply_update(&mut doc, &change).map(|_|
                crate::document::json::to_json(&Value::Document(doc))
            )
        };

        assert_eq!(
            with(
                r#"{"a":[1,5,9]}"#,
                r#"{"$set":{"a.$[big]":0}}"#,
                r#"[{"big":{"$gte":5}}]"#
            ).unwrap(),
            r#"{"a":[1,0,0]}"#
        );
        assert_eq!(
            with(r#"{"a":[1,5,9]}"#, r#"{"$set":{"a.$[x]":"five"}}"#, r#"[{"x":5}]"#).unwrap(),
            r#"{"a":[1,"five",9]}"#
        );
        assert_eq!(
            with(
                r#"{"s":[{"g":8,"ok":0},{"g":3,"ok":0},{"g":9,"ok":0}]}"#,
                r#"{"$set":{"s.$[e].ok":1}}"#,
                r#"[{"e.g":{"$gte":5}}]"#
            ).unwrap(),
            r#"{"s":[{"g":8,"ok":1},{"g":3,"ok":0},{"g":9,"ok":1}]}"#
        );
        assert_eq!(
            with(
                r#"{"s":[{"g":8,"k":"a"},{"g":9,"k":"b"}]}"#,
                r#"{"$inc":{"s.$[e].g":1}}"#,
                r#"[{"e.g":{"$gt":5},"e.k":"b"}]"#
            ).unwrap(),
            r#"{"s":[{"g":8,"k":"a"},{"g":10,"k":"b"}]}"#
        );
        assert_eq!(
            with(
                r#"{"a":[{"x":1,"y":0},{"x":5,"y":0}]}"#,
                r#"{"$set":{"a.$[p].x":9,"a.$[q].y":1}}"#,
                r#"[{"p.x":{"$lt":3}},{"q.x":{"$lt":3}}]"#
            ).unwrap(),
            r#"{"a":[{"x":9,"y":1},{"x":5,"y":0}]}"#
        );
        assert_eq!(
            with(r#"{"a":[1,2]}"#, r#"{"$set":{"a.$[x]":0}}"#, r#"[{"x":{"$gt":9}}]"#).unwrap(),
            r#"{"a":[1,2]}"#
        );
        assert_eq!(
            with(
                r#"{"a":[1,{"k":1}]}"#,
                r#"{"$set":{"a.$[e].z":true}}"#,
                r#"[{"e.k":1}]"#
            ).unwrap(),
            r#"{"a":[1,{"k":1,"z":true}]}"#
        );
        assert_eq!(
            with(
                r#"{"a":[1,2],"b":[10,20]}"#,
                r#"{"$inc":{"a.$[x]":100,"b.$[y]":100}}"#,
                r#"[{"x":2},{"y":{"$lt":15}}]"#
            ).unwrap(),
            r#"{"a":[1,102],"b":[110,20]}"#
        );
        assert_eq!(
            with(
                r#"{"n":["ab","cd","ax"]}"#,
                r#"{"$set":{"n.$[s]":"A"}}"#,
                r#"[{"s":{"$regex":"^a"}}]"#
            ).unwrap(),
            r#"{"n":["A","cd","A"]}"#
        );

        for (change, filters) in [
            (r#"{"$set":{"a.$[x]":0}}"#, r#"[]"#),
            (r#"{"$set":{"a.$[x]":0}}"#, r#"[{"y":1}]"#),
            (r#"{"$set":{"a.$[x]":0}}"#, r#"[{"x":1},{"x":2}]"#),
            (r#"{"$set":{"a.$[x]":0}}"#, r#"[{"x":1},{"y":2}]"#),
            (r#"{"$set":{"a.$[x]":0}}"#, r#"[{"x":1,"y":2}]"#),
            (r#"{"$set":{"a.$[x]":0}}"#, r#"[{}]"#),
            (r#"{"$set":{"a.$[x]":0}}"#, r#"[5]"#),
            (r#"{"$set":{"a.$[x]":0}}"#, r#"[{"x":{"$nope":1}}]"#),
            (r#"{"$set":{"a.$[X]":0}}"#, r#"[{"X":1}]"#),
            (r#"{"$set":{"a.$[1x]":0}}"#, r#"[{"1x":1}]"#),
            (r#"{"$set":{"a.$[]":0}}"#, r#"[{"x":1}]"#),
            (r#"{"$set":{"a.$[x":0}}"#, r#"[{"x":1}]"#),
        ] {
            assert!(with(r#"{"a":[1,2]}"#, change, filters).is_err(), "{} {}", change, filters);
        }
    }

    #[test]
    fn dollar_refuses_a_condition_that_is_about_the_whole_array() {
        let doc = r#"{"g":[1,2,3],"i":[{"k":"a","v":1},{"k":"b","v":2}]}"#;
        let set = r#"{"$set":{"g.$":0}}"#;
        for filter in [
            r#"{"g":{"$ne":5}}"#,
            r#"{"g":{"$nin":[5]}}"#,
            r#"{"g":{"$size":3}}"#,
            r#"{"g":{"$all":[1,2]}}"#,
            r#"{"g":{"$not":{"$gt":5}}}"#,
            r#"{"g":{"$exists":true}}"#,
        ] {
            assert!(found_error(doc, filter, set), "{}", filter);
        }
        assert!(found_error(doc, r#"{"i.k":{"$ne":"a"}}"#, r#"{"$set":{"i.$.v":0}}"#));
        assert_eq!(found(doc, r#"{"g":{"$in":[2,3]}}"#, set), found(doc, r#"{"g":2}"#, set));
        assert_eq!(
            filtered(
                r#"{"a":[1,2,1]}"#,
                r#"{"$set":{"a.$[x]":0}}"#,
                r#"[{"x":{"$ne":1}}]"#
            ).unwrap(),
            r#"{"a":[1,0,1]}"#
        );
    }

    #[test]
    fn dollar_updates_the_element_the_filter_found() {
        assert_eq!(
            found(r#"{"g":[80,85,90]}"#, r#"{"g":85}"#, r#"{"$set":{"g.$":100}}"#),
            r#"{"g":[80,100,90]}"#
        );
        assert_eq!(
            found(r#"{"g":[80,85,90]}"#, r#"{"g":{"$gt":82}}"#, r#"{"$set":{"g.$":0}}"#),
            r#"{"g":[80,0,90]}"#
        );
        assert_eq!(
            found(r#"{"g":[80,85,90]}"#, r#"{"g":{"$gt":82,"$lt":90}}"#, r#"{"$inc":{"g.$":1}}"#),
            r#"{"g":[80,86,90]}"#
        );
        assert_eq!(
            found(
                r#"{"i":[{"k":"a","v":1},{"k":"b","v":2}]}"#,
                r#"{"i.k":"b"}"#,
                r#"{"$inc":{"i.$.v":10}}"#
            ),
            r#"{"i":[{"k":"a","v":1},{"k":"b","v":12}]}"#
        );
        assert_eq!(
            found(
                r#"{"i":[{"k":"b","v":0},{"k":"b","v":5}]}"#,
                r#"{"i":{"$elemMatch":{"k":"b","v":{"$gt":1}}}}"#,
                r#"{"$set":{"i.$.hit":true}}"#
            ),
            r#"{"i":[{"k":"b","v":0},{"hit":true,"k":"b","v":5}]}"#
        );
        assert_eq!(
            found(
                r#"{"i":[{"k":"b","v":0},{"k":"b","v":5}]}"#,
                r#"{"i.k":"b","i.v":5}"#,
                r#"{"$set":{"i.$.hit":true}}"#
            ),
            r#"{"i":[{"hit":true,"k":"b","v":0},{"k":"b","v":5}]}"#
        );
        assert_eq!(
            found(
                r#"{"g":[1,2,3],"x":1}"#,
                r#"{"$and":[{"x":1},{"g":3}]}"#,
                r#"{"$set":{"g.$":0}}"#
            ),
            r#"{"g":[1,2,0],"x":1}"#
        );
        assert_eq!(
            found(r#"{"g":[1,2,3]}"#, r#"{"g":2}"#, r#"{"$unset":{"g.$":""}}"#),
            r#"{"g":[1,null,3]}"#
        );
        assert_eq!(
            found(r#"{"g":[[1],[2]]}"#, r#"{"g":[2]}"#, r#"{"$push":{"g.$":9}}"#),
            r#"{"g":[[1],[2,9]]}"#
        );
        assert_eq!(
            found(r#"{"g":[1,2],"h":[5,6]}"#, r#"{"h":6,"g":1}"#, r#"{"$set":{"g.$":0}}"#),
            r#"{"g":[0,2],"h":[5,6]}"#
        );

        assert!(found_error(r#"{"g":[1,2]}"#, r#"{}"#, r#"{"$set":{"g.$":0}}"#));
        assert!(found_error(r#"{"g":[1,2]}"#, r#"{"h":1}"#, r#"{"$set":{"g.$":0}}"#));
        assert!(found_error(r#"{"g":[1,2]}"#, r#"{"g":9}"#, r#"{"$set":{"g.$":0}}"#));
        assert!(found_error(r#"{"g":5}"#, r#"{"g":5}"#, r#"{"$set":{"g.$":0}}"#));
        assert!(found_error(r#"{"h":5}"#, r#"{"g":5}"#, r#"{"$set":{"g.$":0}}"#));
        assert!(
            found_error(r#"{"g":[1,2]}"#, r#"{"$or":[{"g":1},{"g":2}]}"#, r#"{"$set":{"g.$":0}}"#)
        );
    }

    #[test]
    fn a_path_with_a_positional_part_has_to_make_sense() {
        for change in [
            r#"{"$set":{"$":1}}"#,
            r#"{"$set":{"$[]":1}}"#,
            r#"{"$set":{"$[x].a":1}}"#,
            r#"{"$set":{"a.$.$":1}}"#,
            r#"{"$set":{"a.$.b.$":1}}"#,
            r#"{"$set":{"a.$.$[]":1}}"#,
            r#"{"$set":{"a.$[].$":1}}"#,
            r#"{"$set":{"a.$x":1}}"#,
            r#"{"$set":{"a.$[":1}}"#,
            r#"{"$set":{"a.$[]x":1}}"#,
            r#"{"$set":{"a.$[x]y":1}}"#,
            r#"{"$set":{"a..b":1}}"#,
            r#"{"$rename":{"a.$[]":"b"}}"#,
            r#"{"$rename":{"a":"b.$"}}"#,
            r#"{"$set":{"_id.$[]":1}}"#,
        ] {
            assert!(validate_update(&json(change)).is_err(), "{}", change);
        }
        for change in [
            r#"{"$set":{"a.$":1}}"#,
            r#"{"$set":{"a.$[]":1}}"#,
            r#"{"$set":{"a.$.b":1}}"#,
            r#"{"$set":{"a.$[].b.$[]":1}}"#,
            r#"{"$set":{"a.b.$[].c":1},"$inc":{"d.$[]":1}}"#,
        ] {
            assert!(validate_update(&json(change)).is_ok(), "{}", change);
        }
    }

    #[test]
    fn updates_that_could_be_about_the_same_element_are_refused() {
        for change in [
            r#"{"$set":{"a.$[]":1},"$inc":{"a.$[].b":1}}"#,
            r#"{"$set":{"a":1,"a.$[].b":1}}"#,
            r#"{"$set":{"a.$[].b":1},"$inc":{"a.0.b":1}}"#,
            r#"{"$set":{"a.$[].b":1,"a.$[].b.c":1}}"#,
            r#"{"$set":{"a.$":1},"$inc":{"a.2":1}}"#,
            r#"{"$set":{"a.$[]":1},"$push":{"a.$[]":1}}"#,
        ] {
            assert!(validate_update(&json(change)).is_err(), "{}", change);
        }
        for change in [
            r#"{"$set":{"a.$[].b":1,"a.$[].c":1}}"#,
            r#"{"$set":{"a.$[].b":1},"$inc":{"x.$[].b":1}}"#,
            r#"{"$set":{"a.0":1,"a.1":1}}"#,
        ] {
            assert!(validate_update(&json(change)).is_ok(), "{}", change);
        }
    }

    #[test]
    fn only_the_dollar_needs_the_filter_in_the_log() {
        assert!(uses_filter(&json(r#"{"$set":{"a.$":1}}"#)));
        assert!(uses_filter(&json(r#"{"$set":{"x":1},"$inc":{"a.b.$.c":1}}"#)));
        assert!(!uses_filter(&json(r#"{"$set":{"a.$[]":1}}"#)));
        assert!(!uses_filter(&json(r#"{"$set":{"a.$[x]":1},"$arrayFilters":[{"x":1}]}"#)));
        assert!(!uses_filter(&json(r#"{"$set":{"a":1}}"#)));
    }

    fn filtered(doc: &str, change: &str, filters: &str) -> Result<String, Error> {
        let mut doc = json(doc);
        let mut change = json(change);
        change.fields.insert(
            "$arrayFilters",
            json(&format!(r#"{{"f":{}}}"#, filters)).fields["f"].clone()
        );
        apply_update(&mut doc, &change).map(|_|
            crate::document::json::to_json(&Value::Document(doc))
        )
    }

    #[test]
    fn array_filters_can_use_and_and_or() {
        let docs = r#"{"a":[{"x":1,"y":9},{"x":5,"y":1},{"x":8,"y":9},{"x":3,"y":3}]}"#;
        let set = r#"{"$set":{"a.$[e].hit":true}}"#;
        let hits = |filters: &str| {
            let text = filtered(docs, set, filters).unwrap();
            let Value::Document(doc) = crate::document::json::from_json(&text).unwrap() else {
                panic!()
            };
            let Some(Value::Array(items)) = doc.fields.get("a") else { panic!() };
            items
                .iter()
                .map(|item| matches!(item, Value::Document(d) if d.fields.contains_key("hit")))
                .collect::<Vec<bool>>()
        };

        assert_eq!(hits(r#"[{"$or":[{"e.x":1},{"e.x":8}]}]"#), [true, false, true, false]);
        assert_eq!(hits(r#"[{"$and":[{"e.x":{"$gt":2}},{"e.y":{"$gt":2}}]}]"#), [
            false,
            false,
            true,
            true,
        ]);
        assert_eq!(hits(r#"[{"e.y":9,"$or":[{"e.x":1},{"e.x":5}]}]"#), [true, false, false, false]);
        assert_eq!(hits(r#"[{"$or":[{"$and":[{"e.x":1},{"e.y":9}]},{"e.x":3}]}]"#), [
            true,
            false,
            false,
            true,
        ]);
        assert_eq!(hits(r#"[{"$or":[{"e.x":100},{"e.x":200}]}]"#), [false, false, false, false]);

        assert_eq!(
            filtered(
                r#"{"a":[1,5,9,12]}"#,
                r#"{"$set":{"a.$[e]":0}}"#,
                r#"[{"$or":[{"e":{"$lt":3}},{"e":{"$gt":10}}]}]"#
            ).unwrap(),
            r#"{"a":[0,5,9,0]}"#
        );

        for filters in [
            r#"[{"$or":[]}]"#,
            r#"[{"$or":5}]"#,
            r#"[{"$or":[5]}]"#,
            r#"[{"$or":[{}]}]"#,
            r#"[{"$and":[{"e.x":1},{"f.x":1}]}]"#,
            r#"[{"e.x":1,"$or":[{"f.x":1}]}]"#,
            r#"[{"$or":[{"e.x":{"$nope":1}}]}]"#,
            r#"[{"$or":[{"x":1}]}]"#,
        ] {
            assert!(filtered(docs, set, filters).is_err(), "{}", filters);
        }
        assert!(filtered(docs, set, r#"[{"e.x":1},{"$or":[{"e.y":1}]}]"#).is_err());

        let deep = (0..40).fold(String::from(r#"{"e.x":1}"#), |inner, _|
            format!(r#"{{"$or":[{}]}}"#, inner)
        );
        assert!(matches!(filtered(docs, set, &format!("[{}]", deep)), Err(Error::Limit(_))));
    }

    #[test]
    fn set_on_insert_is_checked_like_set_and_does_nothing_to_a_document_that_is_found() {
        assert_eq!(after(r#"{"a":1}"#, r#"{"$setOnInsert":{"b":2},"$inc":{"a":1}}"#), r#"{"a":2}"#);
        assert_eq!(after(r#"{"a":1}"#, r#"{"$setOnInsert":{"a":5}}"#), r#"{"a":1}"#);
        assert!(refused(r#"{}"#, r#"{"$setOnInsert":{"_id":1}}"#));
        assert!(refused(r#"{}"#, r#"{"$setOnInsert":{"a":{"$x":1}}}"#));
        assert!(refused(r#"{}"#, r#"{"$setOnInsert":5}"#));
        assert!(refused(r#"{}"#, r#"{"$setOnInsert":{"a":1},"$set":{"a":2}}"#));
        assert!(refused(r#"{}"#, r#"{"$setOnInsert":{"a":1},"$inc":{"a.b":2}}"#));
        let deep = (0..MAX_DOC_DEPTH).fold(Value::Int(1), |inner, _| Value::Array(vec![inner]));
        let targets = Document::from_pairs(vec![("a", deep)]);
        let change = Document::from_pairs(vec![("$setOnInsert", Value::Document(targets))]);
        assert!(validate_update(&change).is_err());
    }
}
