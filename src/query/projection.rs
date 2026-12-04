use std::collections::HashMap;

use crate::document::document::Document;
use crate::document::value::Value;
use crate::error::Error;
use super::filter::Element;
use super::positional::{ check_first, first_match };

// {"name": 1} gives only those fields (and _id), {"name": 0} all but them; they can't be mixed, except _id: 0
// {"tags": {"$slice": 3}} cuts an array down and works with either kind
// {"items": {"$elemMatch": {...}}} and {"items.$": 1} keep the first element that matches, and count as fields to leave in

#[derive(Default)]
struct Node {
    leaf: bool,
    slice: Option<Slice>,
    pick: Option<Pick>,
    children: HashMap<String, Node>,
}

impl Node {
    fn is_leaf(&self) -> bool {
        self.leaf || self.slice.is_some() || self.pick.is_some()
    }
}

// which element of an array to keep: the first that meets a condition, or the first the filter matched
enum Pick {
    Matching(Document),
    First(String),
}

#[derive(Clone, Copy)]
struct Slice {
    skip: i64,
    count: usize,
}

impl Slice {
    fn parse(arg: &Value) -> Result<Slice, Error> {
        let bad = || {
            Error::invalid("$slice needs a whole number, or [skip, count] with a count above 0")
        };
        match arg {
            Value::Int(n) if *n >= 0 => Ok(Slice { skip: 0, count: *n as usize }),
            Value::Int(n) => Ok(Slice { skip: *n, count: n.unsigned_abs() as usize }),
            Value::Array(pair) => {
                match pair.as_slice() {
                    [Value::Int(skip), Value::Int(count)] if *count > 0 => {
                        Ok(Slice { skip: *skip, count: *count as usize })
                    }
                    _ => Err(bad()),
                }
            }
            _ => Err(bad()),
        }
    }

    fn apply(&self, items: &[Value]) -> Vec<Value> {
        let start = if self.skip >= 0 {
            (self.skip as usize).min(items.len())
        } else {
            items.len().saturating_sub(self.skip.unsigned_abs() as usize)
        };
        let end = start.saturating_add(self.count).min(items.len());
        items[start..end].to_vec()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Include,
    Exclude,
}

pub struct Projection {
    mode: Mode,
    keep_id: bool,
    root: Node,
    // for the positional $, which is about the elements this filter matched
    filter: Option<Document>,
}

impl Projection {
    pub fn parse(spec: &Document) -> Result<Projection, Error> {
        Projection::parse_with(spec, None)
    }

    pub fn parse_for_find(spec: &Document, filter: &Document) -> Result<Projection, Error> {
        Projection::parse_with(spec, Some(filter))
    }

    fn parse_with(spec: &Document, filter: Option<&Document>) -> Result<Projection, Error> {
        let mut entries: Vec<(&str, bool)> = Vec::new();
        let mut slices: Vec<(&str, Slice)> = Vec::new();
        let mut picks: Vec<(&str, Pick)> = Vec::new();
        let mut id = None;
        for (path, flag) in &spec.fields {
            if let Value::Document(only) = flag {
                if let (1, Some(arg)) = (only.fields.len(), only.fields.get("$slice")) {
                    if path == "_id" {
                        return Err(Error::invalid("_id can't be given a $slice"));
                    }
                    slices.push((path, Slice::parse(arg)?));
                    continue;
                }
                if let (1, Some(arg)) = (only.fields.len(), only.fields.get("$elemMatch")) {
                    let Value::Document(condition) = arg else {
                        return Err(Error::invalid("$elemMatch in a projection needs a document"));
                    };
                    if path.contains('.') {
                        return Err(
                            Error::invalid("$elemMatch in a projection can't be on a nested path")
                        );
                    }
                    Element::elem_match(condition)?;
                    picks.push((path, Pick::Matching(condition.clone())));
                    continue;
                }
            }
            let include = match flag {
                Value::Bool(include) => *include,
                Value::Int(n) => *n != 0,
                Value::Float(n) if !n.is_nan() => *n != 0.0,
                _ => {
                    return Err(
                        Error::invalid(
                            format!(
                                "{:?} in a projection is 1, 0, {{\"$slice\": ...}} or {{\"$elemMatch\": ...}}, nothing else is supported",
                                path
                            )
                        )
                    );
                }
            };
            if let Some(array) = path.strip_suffix(".$") {
                if !include {
                    return Err(
                        Error::invalid("the positional $ in a projection can't leave a field out")
                    );
                }
                let Some(filter) = filter else {
                    return Err(Error::invalid("the positional $ in a projection is only for find"));
                };
                if picks.iter().any(|(_, pick)| matches!(pick, Pick::First(_))) {
                    return Err(Error::invalid("a projection can have only one positional $"));
                }
                check_first(filter, array)?;
                picks.push((array, Pick::First(array.to_string())));
            } else if path == "_id" {
                id = Some(include);
            } else {
                entries.push((path, include));
            }
        }

        let total = entries.len() + picks.len();
        let included =
            entries
                .iter()
                .filter(|(_, include)| *include)
                .count() + picks.len();
        let mode = if total == 0 {
            // only _id, or only slices: all of the document, unless _id alone is asked for
            if id == Some(true) && slices.is_empty() {
                Mode::Include
            } else {
                Mode::Exclude
            }
        } else if included == total {
            Mode::Include
        } else if included == 0 {
            Mode::Exclude
        } else {
            return Err(
                Error::invalid(
                    "a projection has fields to leave in, or fields to leave out, not both"
                )
            );
        };

        let mut root = Node::default();
        for (path, _) in entries {
            add(&mut root, path)?.leaf = true;
        }
        for (path, slice) in slices {
            add(&mut root, path)?.slice = Some(slice);
        }
        for (path, pick) in picks {
            if path == "_id" {
                return Err(Error::invalid("_id can't be given an $elemMatch or a positional $"));
            }
            add(&mut root, path)?.pick = Some(pick);
        }
        Ok(Projection { mode, keep_id: id != Some(false), root, filter: filter.cloned() })
    }

    pub fn apply(&self, doc: &Document) -> Document {
        match self.mode {
            Mode::Include => {
                let mut out = include_document(doc, &self.root, self.filter.as_ref());
                if self.keep_id && !out.fields.contains_key("_id") {
                    if let Some(id) = doc.fields.get("_id") {
                        out.fields.insert("_id", id.clone());
                    }
                }
                out
            }
            Mode::Exclude => {
                let mut out = exclude_document(doc, &self.root);
                if !self.keep_id {
                    out.fields.remove("_id");
                }
                out
            }
        }
    }
}

// refuses a path that clashes with one already there, like "a" with "a.b"
fn add<'a>(root: &'a mut Node, path: &str) -> Result<&'a mut Node, Error> {
    let clash = || Error::invalid(format!("{:?} in a projection clashes with another path", path));
    let mut node = root;
    for part in path.split('.') {
        if part.is_empty() || part.starts_with('$') {
            return Err(Error::invalid(format!("{:?} is not a field name in a projection", path)));
        }
        if node.is_leaf() {
            return Err(clash());
        }
        node = node.children.entry(part.to_string()).or_default();
    }
    if node.is_leaf() || !node.children.is_empty() {
        return Err(clash());
    }
    Ok(node)
}

fn include_document(doc: &Document, node: &Node, filter: Option<&Document>) -> Document {
    let mut out = Document::new();
    for (name, value) in &doc.fields {
        let Some(child) = node.children.get(name) else {
            continue;
        };
        if child.leaf {
            out.fields.insert(name, value.clone());
        } else if let Some(slice) = &child.slice {
            out.fields.insert(name, sliced(value, slice));
        } else if let Some(pick) = &child.pick {
            if let Some(item) = picked(value, pick, filter) {
                out.fields.insert(name, Value::Array(vec![item]));
            }
        } else if let Some(inner) = include_value(value, child, filter) {
            out.fields.insert(name, inner);
        }
    }
    out
}

// a value that is neither a document nor an array has nothing to keep, so it is left out
fn include_value(value: &Value, node: &Node, filter: Option<&Document>) -> Option<Value> {
    match value {
        Value::Document(doc) => Some(Value::Document(include_document(doc, node, filter))),
        Value::Array(items) => {
            Some(
                Value::Array(
                    items
                        .iter()
                        .filter_map(|item| include_value(item, node, None))
                        .collect()
                )
            )
        }
        _ => None,
    }
}

// the positional $ is only about an array reached through documents, not through another array
fn picked(value: &Value, pick: &Pick, filter: Option<&Document>) -> Option<Value> {
    let Value::Array(items) = value else {
        return None;
    };
    let index = match pick {
        Pick::Matching(condition) => {
            let element = Element::elem_match(condition).ok()?;
            items.iter().position(|item| element.holds(item))
        }
        Pick::First(path) => first_match(filter?, path, items).ok().flatten(),
    };
    index.map(|i| items[i].clone())
}

fn exclude_document(doc: &Document, node: &Node) -> Document {
    let mut out = Document::new();
    for (name, value) in &doc.fields {
        match node.children.get(name) {
            None => {
                out.fields.insert(name, value.clone());
            }
            Some(child) if child.leaf => {}
            Some(child) => {
                match &child.slice {
                    Some(slice) => {
                        out.fields.insert(name, sliced(value, slice));
                    }
                    None => {
                        out.fields.insert(name, exclude_value(value, child));
                    }
                }
            }
        }
    }
    out
}

fn sliced(value: &Value, slice: &Slice) -> Value {
    match value {
        Value::Array(items) => Value::Array(slice.apply(items)),
        other => other.clone(),
    }
}

fn exclude_value(value: &Value, node: &Node) -> Value {
    match value {
        Value::Document(doc) => Value::Document(exclude_document(doc, node)),
        Value::Array(items) => {
            Value::Array(
                items
                    .iter()
                    .map(|item| exclude_value(item, node))
                    .collect()
            )
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::json::{ from_json, to_json };

    fn json(text: &str) -> Document {
        let Value::Document(doc) = from_json(text).unwrap() else { panic!("not a document") };
        doc
    }

    fn project(spec: &str, doc: &str) -> String {
        let projection = Projection::parse(&json(spec)).unwrap();
        to_json(&Value::Document(projection.apply(&json(doc))))
    }

    const DOC: &str =
        r#"{"_id":1,"name":"Sam","age":30,"address":{"city":"Leeds","zip":"LS1","geo":{"lat":1,"lon":2}},"tags":["a","b"],"items":[{"k":1,"v":"x"},{"k":2,"v":"y"},5,[{"k":3,"v":"z"}]]}"#;

    #[test]
    fn fields_to_leave_in() {
        assert_eq!(project(r#"{"name":1}"#, DOC), r#"{"_id":1,"name":"Sam"}"#);
        assert_eq!(project(r#"{"name":1,"age":true}"#, DOC), r#"{"_id":1,"age":30,"name":"Sam"}"#);
        assert_eq!(project(r#"{"name":1,"_id":0}"#, DOC), r#"{"name":"Sam"}"#);
        assert_eq!(project(r#"{"name":5,"age":0.5}"#, DOC), r#"{"_id":1,"age":30,"name":"Sam"}"#);
        assert_eq!(project(r#"{"nothing":1}"#, DOC), r#"{"_id":1}"#);
        assert_eq!(project(r#"{"_id":1}"#, DOC), r#"{"_id":1}"#);
        assert_eq!(project(r#"{"tags":1}"#, DOC), r#"{"_id":1,"tags":["a","b"]}"#);
    }

    #[test]
    fn fields_to_leave_out() {
        assert_eq!(
            project(r#"{"address":0,"items":0,"tags":0}"#, DOC),
            r#"{"_id":1,"age":30,"name":"Sam"}"#
        );
        assert_eq!(
            project(r#"{"_id":0,"address":0,"items":0,"tags":0,"age":false}"#, DOC),
            r#"{"name":"Sam"}"#
        );
        assert_eq!(project(r#"{"_id":0}"#, r#"{"_id":1,"a":2}"#), r#"{"a":2}"#);
        assert_eq!(project(r#"{"zzz":0}"#, r#"{"_id":1,"a":2}"#), r#"{"_id":1,"a":2}"#);
    }

    #[test]
    fn nothing_asked_gives_the_whole_document() {
        assert_eq!(project(r#"{}"#, r#"{"_id":1,"a":{"b":2}}"#), r#"{"_id":1,"a":{"b":2}}"#);
    }

    #[test]
    fn paths_go_into_documents() {
        assert_eq!(
            project(r#"{"address.city":1}"#, DOC),
            r#"{"_id":1,"address":{"city":"Leeds"}}"#
        );
        assert_eq!(
            project(r#"{"address.geo.lat":1,"address.zip":1,"name":1}"#, DOC),
            r#"{"_id":1,"address":{"geo":{"lat":1},"zip":"LS1"},"name":"Sam"}"#
        );
        assert_eq!(
            project(r#"{"address.geo":0,"address.zip":0,"items":0,"tags":0}"#, DOC),
            r#"{"_id":1,"address":{"city":"Leeds"},"age":30,"name":"Sam"}"#
        );
        assert_eq!(project(r#"{"name.first":1}"#, DOC), r#"{"_id":1}"#);
        assert_eq!(
            project(r#"{"name.first":0,"address":0,"items":0,"tags":0}"#, DOC),
            r#"{"_id":1,"age":30,"name":"Sam"}"#
        );
        assert_eq!(project(r#"{"address.nothing":1}"#, DOC), r#"{"_id":1,"address":{}}"#);
        assert_eq!(project(r#"{"_id.x":1}"#, r#"{"_id":{"x":1,"y":2}}"#), r#"{"_id":{"x":1}}"#);
    }

    #[test]
    fn paths_go_into_the_documents_of_an_array_one_by_one() {
        assert_eq!(
            project(r#"{"items.k":1,"_id":0}"#, DOC),
            r#"{"items":[{"k":1},{"k":2},[{"k":3}]]}"#
        );
        assert_eq!(
            project(r#"{"items.v":0,"address":0,"tags":0,"name":0,"age":0,"_id":0}"#, DOC),
            r#"{"items":[{"k":1},{"k":2},5,[{"k":3}]]}"#
        );
        assert_eq!(project(r#"{"tags.x":1,"_id":0}"#, DOC), r#"{"tags":[]}"#);
        assert_eq!(
            project(r#"{"tags.x":0,"_id":0,"address":0,"items":0,"name":0,"age":0}"#, DOC),
            r#"{"tags":["a","b"]}"#
        );
    }

    #[test]
    fn the_document_that_was_given_is_not_changed() {
        let doc = json(DOC);
        let before = to_json(&Value::Document(doc.clone()));
        for spec in [r#"{"name":1}"#, r#"{"address.city":0}"#, r#"{"_id":0}"#] {
            Projection::parse(&json(spec)).unwrap().apply(&doc);
        }
        assert_eq!(to_json(&Value::Document(doc)), before);
    }

    #[test]
    fn a_projection_that_does_not_make_sense_is_an_error() {
        for spec in [
            r#"{"a":1,"b":0}"#,
            r#"{"a":0,"b":1}"#,
            r#"{"a":1,"a.b":1}"#,
            r#"{"a.b":1,"a":1}"#,
            r#"{"a":0,"a.b":0}"#,
            r#"{"a.b.c":1,"a.b":1}"#,
            r#"{"a":"yes"}"#,
            r#"{"a":null}"#,
            r#"{"a":[1]}"#,
            r#"{"a":{"$slice":"x"}}"#,
            r#"{"a":{"$slice":[1]}}"#,
            r#"{"a":{"$slice":[1,0]}}"#,
            r#"{"a":{"$slice":[1,-2]}}"#,
            r#"{"a":{"$slice":1.5}}"#,
            r#"{"a":{"$slice":{"x":1}}}"#,
            r#"{"_id":{"$slice":1}}"#,
            r#"{"a":{"$slice":1,"$other":1}}"#,
            r#"{"a":1,"a.b":{"$slice":1}}"#,
            r#"{"a":{"$slice":1},"a.b":1}"#,
            r#"{"a":{"$slice":1},"a.b":{"$slice":1}}"#,
            r#"{"a":{"$elemMatch":1}}"#,
            r#"{"a":{"$elemMatch":{"$nope":1}}}"#,
            r#"{"a":{"$elemMatch":{"x":1},"$slice":1}}"#,
            r#"{"a.b":{"$elemMatch":{"x":1}}}"#,
            r#"{"_id":{"$elemMatch":{"x":1}}}"#,
            r#"{"a":{"$elemMatch":{"x":1}},"b":0}"#,
            r#"{"a":{"$elemMatch":{"x":1}},"a.b":1}"#,
            r#"{"a.$":1}"#,
            r#"{"$a":1}"#,
            r#"{"":1}"#,
            r#"{"a.":1}"#,
            r#"{"a..b":1}"#,
            r#"{".a":1}"#,
        ] {
            assert!(Projection::parse(&json(spec)).is_err(), "{}", spec);
        }
        for spec in [
            r#"{"a":1,"_id":0}"#,
            r#"{"a":1,"_id":1}"#,
            r#"{"a":0,"_id":0}"#,
            r#"{"_id":1}"#,
            r#"{"_id":0}"#,
            "{}",
        ] {
            assert!(Projection::parse(&json(spec)).is_ok(), "{}", spec);
        }
    }

    #[test]
    fn slice_cuts_an_array_down() {
        let doc = r#"{"_id":1,"name":"Sam","t":[1,2,3,4,5],"o":{"t":[1,2,3]},"s":"text"}"#;
        let cut = |spec: &str| project(spec, doc);
        assert_eq!(
            cut(r#"{"t":{"$slice":2}}"#),
            r#"{"_id":1,"name":"Sam","o":{"t":[1,2,3]},"s":"text","t":[1,2]}"#
        );
        assert_eq!(
            cut(r#"{"t":{"$slice":-2}}"#),
            r#"{"_id":1,"name":"Sam","o":{"t":[1,2,3]},"s":"text","t":[4,5]}"#
        );
        assert_eq!(
            cut(r#"{"t":{"$slice":0}}"#),
            r#"{"_id":1,"name":"Sam","o":{"t":[1,2,3]},"s":"text","t":[]}"#
        );
        assert_eq!(
            cut(r#"{"t":{"$slice":99}}"#),
            r#"{"_id":1,"name":"Sam","o":{"t":[1,2,3]},"s":"text","t":[1,2,3,4,5]}"#
        );
        assert_eq!(
            cut(r#"{"t":{"$slice":-99}}"#),
            r#"{"_id":1,"name":"Sam","o":{"t":[1,2,3]},"s":"text","t":[1,2,3,4,5]}"#
        );
        assert_eq!(cut(r#"{"t":{"$slice":[1,2]}}"#).contains(r#""t":[2,3]"#), true);
        assert_eq!(cut(r#"{"t":{"$slice":[-2,5]}}"#).contains(r#""t":[4,5]"#), true);
        assert_eq!(cut(r#"{"t":{"$slice":[-99,2]}}"#).contains(r#""t":[1,2]"#), true);
        assert_eq!(cut(r#"{"t":{"$slice":[99,2]}}"#).contains(r#""t":[]"#), true);
        assert_eq!(cut(r#"{"t":{"$slice":[3,99]}}"#).contains(r#""t":[4,5]"#), true);
        assert_eq!(cut(r#"{"o.t":{"$slice":1}}"#).contains(r#""o":{"t":[1]}"#), true);
        assert_eq!(cut(r#"{"s":{"$slice":1}}"#).contains(r#""s":"text""#), true);
        assert_eq!(cut(r#"{"nothing":{"$slice":1}}"#).contains("nothing"), false);
        assert_eq!(cut(r#"{"name":0,"o":0,"t":{"$slice":1}}"#), r#"{"_id":1,"s":"text","t":[1]}"#);
        assert_eq!(cut(r#"{"name":1,"t":{"$slice":2}}"#), r#"{"_id":1,"name":"Sam","t":[1,2]}"#);
        assert_eq!(
            cut(r#"{"t":{"$slice":2},"_id":0,"name":1,"o.t":{"$slice":-1}}"#),
            r#"{"name":"Sam","o":{"t":[3]},"t":[1,2]}"#
        );
        assert_eq!(cut(r#"{"_id":0,"t":{"$slice":1}}"#).contains("_id"), false);
        let items = r#"{"_id":1,"items":[{"k":1,"t":[1,2,3]},{"k":2,"t":[4,5]}]}"#;
        assert_eq!(
            project(r#"{"items.t":{"$slice":1},"_id":0}"#, items),
            r#"{"items":[{"k":1,"t":[1]},{"k":2,"t":[4]}]}"#
        );
        assert_eq!(
            project(r#"{"items.k":0,"items.t":{"$slice":-1}}"#, items),
            r#"{"_id":1,"items":[{"t":[3]},{"t":[5]}]}"#
        );
    }

    const STUDENTS: &str =
        r#"{"_id":1,"zip":"63109","s":[{"name":"a","school":102,"age":10},{"name":"b","school":102,"age":11},{"name":"c","school":103,"age":9}],"n":[1,5,7]}"#;

    #[test]
    fn elem_match_keeps_the_first_element_that_matches() {
        let cut = |spec: &str| project(spec, STUDENTS);
        assert_eq!(
            cut(r#"{"s":{"$elemMatch":{"school":102}}}"#),
            r#"{"_id":1,"s":[{"age":10,"name":"a","school":102}]}"#
        );
        assert_eq!(
            cut(r#"{"s":{"$elemMatch":{"school":102,"age":{"$gt":10}}},"_id":0}"#),
            r#"{"s":[{"age":11,"name":"b","school":102}]}"#
        );
        assert_eq!(cut(r#"{"n":{"$elemMatch":{"$gt":3}},"_id":0}"#), r#"{"n":[5]}"#);
        assert_eq!(cut(r#"{"s":{"$elemMatch":{"school":999}},"_id":0}"#), "{}");
        assert_eq!(cut(r#"{"zip":{"$elemMatch":{"$gt":3}},"_id":0}"#), "{}");
        assert_eq!(
            cut(r#"{"zip":1,"n":{"$elemMatch":{"$lt":5}},"_id":0}"#),
            r#"{"n":[1],"zip":"63109"}"#
        );
        assert_eq!(
            cut(r#"{"n":{"$elemMatch":{"$gt":3}},"s":{"$elemMatch":{"age":9}},"_id":0}"#),
            r#"{"n":[5],"s":[{"age":9,"name":"c","school":103}]}"#
        );
    }

    fn found(spec: &str, filter: &str, doc: &str) -> String {
        let projection = Projection::parse_for_find(&json(spec), &json(filter)).unwrap();
        to_json(&Value::Document(projection.apply(&json(doc))))
    }

    #[test]
    fn the_positional_dollar_keeps_the_element_the_filter_matched() {
        let by = |filter: &str| found(r#"{"s.$":1,"_id":0}"#, filter, STUDENTS);
        assert_eq!(by(r#"{"s.school":103}"#), r#"{"s":[{"age":9,"name":"c","school":103}]}"#);
        assert_eq!(by(r#"{"s.school":102}"#), r#"{"s":[{"age":10,"name":"a","school":102}]}"#);
        assert_eq!(
            by(r#"{"s":{"$elemMatch":{"school":102,"age":11}}}"#),
            r#"{"s":[{"age":11,"name":"b","school":102}]}"#
        );
        assert_eq!(
            by(r#"{"zip":"63109","$and":[{"x":1},{"s.age":9}]}"#),
            r#"{"s":[{"age":9,"name":"c","school":103}]}"#
        );
        assert_eq!(found(r#"{"n.$":1,"_id":0}"#, r#"{"n":{"$gt":3}}"#, STUDENTS), r#"{"n":[5]}"#);
        assert_eq!(
            found(r#"{"n.$":1,"zip":1}"#, r#"{"n":7}"#, STUDENTS),
            r#"{"_id":1,"n":[7],"zip":"63109"}"#
        );
        assert_eq!(by(r#"{"s.school":999}"#), "{}");
        assert_eq!(
            found(r#"{"o.s.$":1,"_id":0}"#, r#"{"o.s":2}"#, r#"{"_id":1,"o":{"s":[1,2,3]}}"#),
            r#"{"o":{"s":[2]}}"#
        );
    }

    #[test]
    fn the_positional_dollar_needs_a_filter_that_names_the_array() {
        let filter = json(r#"{"n":1,"$or":[{"s.k":1}],"s2":{"$ne":1}}"#);
        for spec in [r#"{"s.$":1}"#, r#"{"s2.$":1}"#, r#"{"s.$":0}"#, r#"{"_id.$":1}"#] {
            assert!(Projection::parse_for_find(&json(spec), &filter).is_err(), "{}", spec);
        }
        let filter = json(r#"{"s.k":1,"t":2}"#);
        for spec in [r#"{"s.$":1,"t.$":1}"#, r#"{"s.$":1,"s.k":1}"#, r#"{"s.$":1,"x":0}"#] {
            assert!(Projection::parse_for_find(&json(spec), &filter).is_err(), "{}", spec);
        }
        assert!(Projection::parse(&json(r#"{"s.$":1}"#)).is_err());
    }

    #[test]
    fn included_fields_keep_the_order_of_the_document() {
        let doc = json(r#"{"z":1,"a":2,"m":{"y":1,"b":2,"c":3},"b":4}"#);
        let projection = Projection::parse(
            &json(r#"{"b":1,"m.c":1,"m.y":1,"a":1,"z":1}"#)
        ).unwrap();
        for _ in 0..20 {
            let out = projection.apply(&doc);
            assert_eq!(out.fields.keys().take(4).collect::<Vec<_>>(), ["z", "a", "m", "b"]);
            let Some(Value::Document(m)) = out.fields.get("m") else { panic!("no m") };
            assert_eq!(m.fields.keys().collect::<Vec<_>>(), ["y", "c"]);
        }
    }
}
