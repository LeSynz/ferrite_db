use std::collections::HashMap;

use crate::document::document::Document;
use crate::document::value::Value;
use crate::error::Error;

// Which fields of a document a find gives back, as in MongoDB. {"name": 1, "address.city": 1}
// gives only those (and _id), {"password": 0} gives all but those. The two can't be mixed,
// except that _id can be left out of the first with "_id": 0. A path goes into documents,
// and into the documents in arrays, which are projected one by one.
//
// {"tags": {"$slice": 3}} gives the first 3 elements of an array, -3 the last 3, and
// [skip, n] gives n of them after the first skip (counted from the end if it is negative).
// It goes with either kind, and alone it gives the whole document with that array cut down.

#[derive(Default)]
struct Node {
    // the whole value at this name, not only some of what is in it
    leaf: bool,
    // a $slice here, which is also the end of the path
    slice: Option<Slice>,
    children: HashMap<String, Node>,
}

#[derive(Clone, Copy)]
struct Slice {
    // from the start, or from the end if it is negative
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
}

impl Projection {
    pub fn parse(spec: &Document) -> Result<Projection, Error> {
        let mut entries: Vec<(&str, bool)> = Vec::new();
        let mut slices: Vec<(&str, Slice)> = Vec::new();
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
            }
            let include = match flag {
                Value::Bool(include) => *include,
                Value::Int(n) => *n != 0,
                Value::Float(n) if !n.is_nan() => *n != 0.0,
                _ => {
                    return Err(
                        Error::invalid(
                            format!(
                                "{:?} in a projection is 1, 0 or {{\"$slice\": ...}}, nothing else is supported",
                                path
                            )
                        )
                    );
                }
            };
            if path == "_id" {
                id = Some(include);
            } else {
                entries.push((path, include));
            }
        }

        let included = entries
            .iter()
            .filter(|(_, include)| *include)
            .count();
        let mode = if entries.is_empty() {
            // only _id, or only slices: all of the document, unless _id alone is asked for
            if id == Some(true) && slices.is_empty() {
                Mode::Include
            } else {
                Mode::Exclude
            }
        } else if included == entries.len() {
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
            add(&mut root, path, None)?;
        }
        for (path, slice) in slices {
            add(&mut root, path, Some(slice))?;
        }
        Ok(Projection { mode, keep_id: id != Some(false), root })
    }

    pub fn apply(&self, doc: &Document) -> Document {
        match self.mode {
            Mode::Include => {
                let mut out = include_document(doc, &self.root);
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

// puts a path in the tree, and refuses it if it clashes with one that is there, "a" with "a.b"
fn add(root: &mut Node, path: &str, slice: Option<Slice>) -> Result<(), Error> {
    let clash = || Error::invalid(format!("{:?} in a projection clashes with another path", path));
    let mut node = root;
    for part in path.split('.') {
        if part.is_empty() || part.starts_with('$') {
            return Err(Error::invalid(format!("{:?} is not a field name in a projection", path)));
        }
        if node.leaf || node.slice.is_some() {
            return Err(clash());
        }
        node = node.children.entry(part.to_string()).or_default();
    }
    if node.leaf || node.slice.is_some() || !node.children.is_empty() {
        return Err(clash());
    }
    match slice {
        Some(slice) => {
            node.slice = Some(slice);
        }
        None => {
            node.leaf = true;
        }
    }
    Ok(())
}

fn include_document(doc: &Document, node: &Node) -> Document {
    let mut out = Document::new();
    for (name, child) in &node.children {
        let Some(value) = doc.fields.get(name) else {
            continue;
        };
        if child.leaf {
            out.fields.insert(name.as_str(), value.clone());
        } else if let Some(slice) = &child.slice {
            out.fields.insert(name.as_str(), sliced(value, slice));
        } else if let Some(inner) = include_value(value, child) {
            out.fields.insert(name.as_str(), inner);
        }
    }
    out
}

// What is left of a value when only some of what is in it is wanted: a document is
// cut down, an array is cut down element by element, and anything else has nothing in
// it to want, so it is left out.
fn include_value(value: &Value, node: &Node) -> Option<Value> {
    match value {
        Value::Document(doc) => Some(Value::Document(include_document(doc, node))),
        Value::Array(items) => {
            Some(
                Value::Array(
                    items
                        .iter()
                        .filter_map(|item| include_value(item, node))
                        .collect()
                )
            )
        }
        _ => None,
    }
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

// an array cut down, and anything else as it is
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
        // one that is not there is not made up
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
        // a path that leads into something that is not a document leaves it out
        assert_eq!(project(r#"{"name.first":1}"#, DOC), r#"{"_id":1}"#);
        assert_eq!(
            project(r#"{"name.first":0,"address":0,"items":0,"tags":0}"#, DOC),
            r#"{"_id":1,"age":30,"name":"Sam"}"#
        );
        // and one that goes into a document that doesn't have it leaves an empty one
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
        // the scalars of an array have nothing to take a field from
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
            r#"{"a":{"$elemMatch":{"x":1}}}"#,
            r#"{"a.$":1}"#,
            r#"{"$a":1}"#,
            r#"{"":1}"#,
            r#"{"a.":1}"#,
            r#"{"a..b":1}"#,
            r#"{".a":1}"#,
        ] {
            assert!(Projection::parse(&json(spec)).is_err(), "{}", spec);
        }
        // _id may be left out of what is left in, and may be asked for either way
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
        // first n, last n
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
        // skip and count
        assert_eq!(cut(r#"{"t":{"$slice":[1,2]}}"#).contains(r#""t":[2,3]"#), true);
        assert_eq!(cut(r#"{"t":{"$slice":[-2,5]}}"#).contains(r#""t":[4,5]"#), true);
        assert_eq!(cut(r#"{"t":{"$slice":[-99,2]}}"#).contains(r#""t":[1,2]"#), true);
        assert_eq!(cut(r#"{"t":{"$slice":[99,2]}}"#).contains(r#""t":[]"#), true);
        assert_eq!(cut(r#"{"t":{"$slice":[3,99]}}"#).contains(r#""t":[4,5]"#), true);
        // inside a document, and next to a field that is not an array
        assert_eq!(cut(r#"{"o.t":{"$slice":1}}"#).contains(r#""o":{"t":[1]}"#), true);
        assert_eq!(cut(r#"{"s":{"$slice":1}}"#).contains(r#""s":"text""#), true);
        assert_eq!(cut(r#"{"nothing":{"$slice":1}}"#).contains("nothing"), false);
        // with fields to leave out, the others are all kept
        assert_eq!(cut(r#"{"name":0,"o":0,"t":{"$slice":1}}"#), r#"{"_id":1,"s":"text","t":[1]}"#);
        // with fields to leave in, the sliced one is one of them
        assert_eq!(cut(r#"{"name":1,"t":{"$slice":2}}"#), r#"{"_id":1,"name":"Sam","t":[1,2]}"#);
        assert_eq!(
            cut(r#"{"t":{"$slice":2},"_id":0,"name":1,"o.t":{"$slice":-1}}"#),
            r#"{"name":"Sam","o":{"t":[3]},"t":[1,2]}"#
        );
        // _id for itself, and a slice, is both
        assert_eq!(cut(r#"{"_id":0,"t":{"$slice":1}}"#).contains("_id"), false);
        // in the documents of an array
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
}
