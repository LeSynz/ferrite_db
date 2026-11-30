use std::collections::{ HashMap, HashSet };

use super::filter::{
    element_test,
    first_element,
    first_element_with,
    matches,
    validate,
    validate_condition,
};
use crate::document::document::{ Document, array_index };
use crate::document::value::Value;
use crate::error::Error;

// The positional parts of a path in an update, as in MongoDB:
//   items.$.price        the first element of items that the filter matched
//   items.$[].price      every element of items
//   items.$[big].price   the elements that the array filter for `big` lets through
// and the array filters, {"big.price": {"$gt": 5}}, which come in the update as
// "$arrayFilters" (the request has them as "arrayFilters").

pub const FILTERS: &str = "$arrayFilters";

pub enum Step<'a> {
    Name(&'a str),
    First,
    All,
    Each(&'a str),
}

pub fn is_positional(part: &str) -> bool {
    part.starts_with('$')
}

// What one part of a path is. A part that starts with a $ and is none of the three
// is not a field name.
pub fn step(part: &str) -> Result<Step<'_>, Error> {
    if part == "$" {
        return Ok(Step::First);
    }
    if part == "$[]" {
        return Ok(Step::All);
    }
    if let Some(id) = part.strip_prefix("$[").and_then(|rest| rest.strip_suffix(']')) {
        if identifier(id) {
            return Ok(Step::Each(id));
        }
    }
    if part.is_empty() || is_positional(part) {
        return Err(Error::invalid(format!("{:?} is not a field name", part)));
    }
    Ok(Step::Name(part))
}

// as in MongoDB: starts with a lower case letter, then letters and digits
fn identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase()) && chars.all(|c| c.is_ascii_alphanumeric())
}

pub struct PathInfo<'a> {
    pub positional: bool,
    pub identifiers: Vec<&'a str>,
}

// Checks the parts of a path of an update. The first can't be positional (nothing is an
// array yet), `$` is the only one in its path, and every part is a name or one of the three.
pub fn check_path<'a>(name: &str, parts: &[&'a str]) -> Result<PathInfo<'a>, Error> {
    let mut info = PathInfo { positional: false, identifiers: Vec::new() };
    let mut first_matches = 0;
    for (i, part) in parts.iter().enumerate() {
        match step(part).map_err(|_| Error::invalid(format!("{:?} is not a field name", name)))? {
            Step::Name(_) => {}
            Step::First => {
                first_matches += 1;
                info.positional = true;
            }
            Step::All => {
                info.positional = true;
            }
            Step::Each(id) => {
                info.positional = true;
                info.identifiers.push(id);
            }
        }
        if i == 0 && is_positional(part) {
            return Err(
                Error::invalid(format!("{:?} has a positional operator before any array", name))
            );
        }
    }
    if
        first_matches > 1 ||
        (first_matches == 1 &&
            parts
                .iter()
                .filter(|p| is_positional(p))
                .count() > 1)
    {
        return Err(
            Error::invalid(
                format!("{:?} has more than one positional operator, and $ has to be alone", name)
            )
        );
    }
    Ok(info)
}

// What an array filter asks of an element: a condition on the element itself ("big":
// {"$gt": 5}, nothing before the condition) or on a field of it ("big.price"), all of
// them together, or any one of several for $or.
enum Test<'a> {
    On(&'a str, &'a Value),
    All(Vec<Test<'a>>),
    Any(Vec<Test<'a>>),
}

// the filters by identifier
pub struct ArrayFilters<'a> {
    by_id: HashMap<&'a str, Test<'a>>,
}

impl<'a> ArrayFilters<'a> {
    pub fn parse(update: &'a Document) -> Result<ArrayFilters<'a>, Error> {
        let mut by_id: HashMap<&str, Test> = HashMap::new();
        let Some(filters) = update.fields.get(FILTERS) else {
            return Ok(ArrayFilters { by_id });
        };
        let Value::Array(filters) = filters else {
            return Err(Error::invalid("arrayFilters needs an array of documents"));
        };

        for filter in filters {
            let Value::Document(filter) = filter else {
                return Err(Error::invalid("arrayFilters needs an array of documents"));
            };
            let mut id = None;
            let test = build(filter, &mut id, 0)?;
            let Some(id) = id else {
                return Err(Error::invalid("an array filter can't be empty"));
            };
            if by_id.insert(id, test).is_some() {
                return Err(Error::invalid(format!("there are two array filters for {}", id)));
            }
        }
        Ok(ArrayFilters { by_id })
    }

    pub fn identifiers(&self) -> HashSet<&str> {
        self.by_id.keys().copied().collect()
    }

    fn passes(&self, id: &str, item: &Value) -> Result<bool, Error> {
        match self.by_id.get(id) {
            Some(test) => run(test, item),
            None => Ok(false),
        }
    }
}

// $and and $or can't nest for ever, the test is run by recursion
const MAX_NESTING: usize = 32;

// One document of the array filters, all of it about the same identifier.
fn build<'a>(
    filter: &'a Document,
    id: &mut Option<&'a str>,
    depth: usize
) -> Result<Test<'a>, Error> {
    if depth > MAX_NESTING {
        return Err(Error::limit("array filters are nested too deeply"));
    }
    if filter.fields.is_empty() {
        return Err(Error::invalid("an array filter can't be empty"));
    }

    let mut tests = Vec::new();
    for (key, condition) in &filter.fields {
        if key == "$and" || key == "$or" {
            let Value::Array(subs) = condition else {
                return Err(Error::invalid(format!("{} needs an array", key)));
            };
            if subs.is_empty() {
                return Err(Error::invalid(format!("{} needs at least one filter", key)));
            }
            let mut inner = Vec::new();
            for sub in subs {
                let Value::Document(sub) = sub else {
                    return Err(Error::invalid(format!("{} items must be documents", key)));
                };
                inner.push(build(sub, id, depth + 1)?);
            }
            tests.push(if key == "$and" { Test::All(inner) } else { Test::Any(inner) });
            continue;
        }

        let (name, rest) = key.split_once('.').unwrap_or((key, ""));
        if !identifier(name) {
            return Err(
                Error::invalid(
                    format!("{:?} in arrayFilters does not start with an identifier", key)
                )
            );
        }
        if *id.get_or_insert(name) != name {
            return Err(Error::invalid("an array filter is about one identifier"));
        }
        if rest.is_empty() {
            validate_condition(condition)?;
        } else {
            validate(&Document::from_pairs(vec![(rest, condition.clone())]))?;
        }
        tests.push(Test::On(rest, condition));
    }
    Ok(Test::All(tests))
}

fn run(test: &Test, item: &Value) -> Result<bool, Error> {
    match test {
        Test::On(field, condition) => {
            if field.is_empty() {
                return element_test(item, condition);
            }
            match item {
                Value::Document(doc) => {
                    matches(doc, &Document::from_pairs(vec![(field, (*condition).clone())]))
                }
                _ => Ok(false),
            }
        }
        Test::All(tests) => {
            for test in tests {
                if !run(test, item)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Test::Any(tests) => {
            for test in tests {
                if run(test, item)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

pub struct Context<'a> {
    pub filter: &'a Document,
    pub array_filters: &'a ArrayFilters<'a>,
}

// The paths with a number for each position that a path with a positional part is
// about, in the document as it is now. Several for `$[]` and `$[id]`, one for `$`, and
// none if the array is empty. A part that comes after something that isn't there is a
// plain name, so that $set can make it, but not a positional one.
pub fn expand(doc: &Document, path: &str, ctx: &Context) -> Result<Vec<String>, Error> {
    let parts: Vec<&str> = path.split('.').collect();
    let mut out = Vec::new();
    walk_document(doc, &parts, "", ctx, &mut out, path)?;
    Ok(out)
}

fn join(prefix: &str, rest: &str) -> String {
    if prefix.is_empty() { rest.to_string() } else { format!("{}.{}", prefix, rest) }
}

fn not_there(path: &str) -> Error {
    Error::invalid(format!("cannot update {}, the array it goes through is not there", path))
}

// `parts` starts with a field of `doc`, which is at `prefix`
fn walk_document(
    doc: &Document,
    parts: &[&str],
    prefix: &str,
    ctx: &Context,
    out: &mut Vec<String>,
    path: &str
) -> Result<(), Error> {
    let Some((first, rest)) = parts.split_first() else {
        return Ok(());
    };
    let here = join(prefix, first);
    if rest.is_empty() {
        out.push(here);
        return Ok(());
    }
    match doc.fields.get(*first) {
        Some(value) => walk_value(value, rest, &here, ctx, out, path),
        None => {
            if rest.iter().any(|part| is_positional(part)) {
                return Err(not_there(path));
            }
            out.push(join(&here, &rest.join(".")));
            Ok(())
        }
    }
}

// `parts` is what is left of the path below `value`, which is at `prefix`
fn walk_value(
    value: &Value,
    parts: &[&str],
    prefix: &str,
    ctx: &Context,
    out: &mut Vec<String>,
    path: &str
) -> Result<(), Error> {
    let Some((first, rest)) = parts.split_first() else {
        return Ok(());
    };
    match value {
        Value::Document(doc) => walk_document(doc, parts, prefix, ctx, out, path),
        Value::Array(items) => {
            let which: Vec<usize> = match step(first)? {
                Step::All => (0..items.len()).collect(),
                Step::Each(id) => {
                    let mut which = Vec::new();
                    for (i, item) in items.iter().enumerate() {
                        if ctx.array_filters.passes(id, item)? {
                            which.push(i);
                        }
                    }
                    which
                }
                Step::First => {
                    match first_match(ctx.filter, prefix, items)? {
                        Some(i) => vec![i],
                        None => {
                            return Err(
                                Error::invalid(
                                    "the positional $ did not find the element the filter matched"
                                )
                            );
                        }
                    }
                }
                Step::Name(name) => {
                    // a position, or not one, and then set_path says so
                    return match array_index(name).and_then(|i| items.get(i)) {
                        Some(item) if !rest.is_empty() => {
                            walk_value(item, rest, &join(prefix, name), ctx, out, path)
                        }
                        _ => {
                            if rest.iter().any(|part| is_positional(part)) {
                                return Err(not_there(path));
                            }
                            out.push(join(prefix, &parts.join(".")));
                            Ok(())
                        }
                    };
                }
            };

            for i in which {
                let here = join(prefix, &i.to_string());
                if rest.is_empty() {
                    out.push(here);
                } else {
                    walk_value(&items[i], rest, &here, ctx, out, path)?;
                }
            }
            Ok(())
        }
        _ => {
            if parts.iter().any(|part| is_positional(part)) {
                return Err(not_there(path));
            }
            out.push(join(prefix, &parts.join(".")));
            Ok(())
        }
    }
}

// The element that the filter matched, for the array at `array_path`: through a
// condition on the array, on a field of its elements, or inside an $and.
fn first_match(
    filter: &Document,
    array_path: &str,
    items: &[Value]
) -> Result<Option<usize>, Error> {
    for (key, condition) in &filter.fields {
        let found = if key == "$and" {
            let mut found = None;
            if let Value::Array(subs) = condition {
                for sub in subs {
                    if let Value::Document(sub) = sub {
                        found = first_match(sub, array_path, items)?;
                        if found.is_some() {
                            break;
                        }
                    }
                }
            }
            found
        } else if key == array_path {
            first_element(items, condition)?
        } else if
            let Some(field) = key.strip_prefix(array_path).and_then(|rest| rest.strip_prefix('.'))
        {
            first_element_with(items, field, condition)?
        } else {
            None
        };
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}
