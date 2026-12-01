use std::collections::HashSet;

use super::fields::Fields;
use super::object_id::ObjectId;
use super::value::Value;

use crate::error::Error;
use super::json::MAX_DOC_DEPTH;

#[derive(Clone, PartialEq)]
pub struct Document {
    pub fields: Fields,
}

impl Document {
    pub fn new() -> Self {
        Document { fields: Fields::new() }
    }

    pub fn ensure_id(&mut self) {
        if !self.fields.contains_key("_id") {
            self.fields.insert("_id", Value::ObjectId(ObjectId::new()));
        }
    }

    // "address.city" is the city of the address document, "scores.0" the first score. One value or none
    pub fn get_path(&self, path: &str) -> Option<&Value> {
        let mut parts = path.split('.');
        let mut current = self.fields.get(parts.next()?)?;
        for part in parts {
            current = match current {
                Value::Document(doc) => doc.fields.get(part)?,
                Value::Array(items) => items.get(array_index(part)?)?,
                _ => {
                    return None;
                }
            };
        }
        Some(current)
    }

    pub fn get_path_mut(&mut self, path: &str) -> Option<&mut Value> {
        let mut parts = path.split('.');
        let mut current = self.fields.get_mut(parts.next()?)?;
        for part in parts {
            current = match current {
                Value::Document(doc) => doc.fields.get_mut(part)?,
                Value::Array(items) => items.get_mut(array_index(part)?)?,
                _ => {
                    return None;
                }
            };
        }
        Some(current)
    }

    // a position in an array becomes null, as in MongoDB, so the others stay where they are
    pub fn remove_path(&mut self, path: &str) {
        let Some((parent, last)) = path.rsplit_once('.') else {
            self.fields.remove(path);
            return;
        };
        match self.get_path_mut(parent) {
            Some(Value::Document(doc)) => {
                doc.fields.remove(last);
            }
            Some(Value::Array(items)) => {
                if let Some(slot) = array_index(last).and_then(|i| items.get_mut(i)) {
                    *slot = Value::Null;
                }
            }
            _ => {}
        }
    }

    // every value a path leads to. Through an array it follows a number as a position and also every
    // element that is a document: "items.price" is the price of every item
    pub fn resolve(&self, path: &str) -> Vec<&Value> {
        let parts: Vec<&str> = path.split('.').collect();
        let mut found = Vec::new();
        if let Some((first, rest)) = parts.split_first() {
            if let Some(value) = self.fields.get(*first) {
                walk(value, rest, &mut found, &mut HashSet::new(), false);
            }
        }
        found
    }

    // the same values as `resolve`, without allocating when there is no array on the way
    pub fn with_values<R>(&self, path: &str, f: impl FnOnce(&[&Value]) -> R) -> R {
        let mut parts = path.split('.');
        let Some(mut current) = parts.next().and_then(|first| self.fields.get(first)) else {
            return f(&[]);
        };

        for part in parts {
            match current {
                Value::Document(doc) =>
                    match doc.fields.get(part) {
                        Some(next) => {
                            current = next;
                        }
                        None => {
                            return f(&[]);
                        }
                    }
                Value::Array(_) => {
                    return f(&self.resolve(path));
                }
                _ => {
                    return f(&[]);
                }
            }
        }
        f(&[current])
    }

    // makes the documents on the way and fails if one is something else. A number goes to that
    // position in an array, or adds to its end
    pub fn set_path(&mut self, path: &str, value: Value) -> Result<(), Error> {
        // a path can be as long as a request, so only collect as many parts as could be allowed
        let mut parts = Vec::new();
        let mut count = 0;
        for part in path.split('.') {
            if bad_field_name(part) {
                return Err(Error::invalid(format!("{:?} is not a field name", path)));
            }
            if count < MAX_DOC_DEPTH {
                parts.push(part);
            }
            count += 1;
        }

        // the depth is the number of parts, which keeps the recursion below small
        if count + value.depth() > MAX_DOC_DEPTH {
            return Err(Error::limit(format!("{:?} would nest the document too deeply", path)));
        }
        set_in_document(self, &parts, value, path)
    }

    // names can't be empty, hold a dot or start with $: a dot clashes with paths, a $ with operators
    pub fn check_names(&self) -> Result<(), Error> {
        for (name, value) in &self.fields {
            if name.is_empty() || name.contains('.') || name.starts_with('$') {
                return Err(Error::invalid(format!("{:?} is not allowed as a field name", name)));
            }
            value.check_names()?;
        }
        Ok(())
    }

    pub fn text_field(&self, name: &str) -> Result<String, Error> {
        match self.fields.get(name) {
            Some(Value::String(text)) => Ok(text.clone()),
            _ => Err(Error::bad_request(format!("missing text field {}", name))),
        }
    }

    pub fn doc_field(&self, name: &str) -> Result<Document, Error> {
        match self.fields.get(name) {
            Some(Value::Document(doc)) => Ok(doc.clone()),
            _ => Err(Error::bad_request(format!("missing document field {}", name))),
        }
    }

    pub fn id_field(&self, name: &str) -> Result<ObjectId, Error> {
        match self.fields.get(name) {
            Some(Value::ObjectId(id)) => Ok(*id),
            _ => Err(Error::bad_request(format!("missing id field {}", name))),
        }
    }
}

pub fn bad_field_name(part: &str) -> bool {
    part.is_empty() || part.starts_with('$')
}

// "0", "12", not "", "01" or "+1"
pub fn array_index(part: &str) -> Option<usize> {
    let plain = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !plain || (part.len() > 1 && part.starts_with('0')) {
        return None;
    }
    part.parse().ok()
}

// a position and an element lead to the same value, so arrays in arrays make the routes grow
// exponentially: `seen` lets each array below the first be walked once for each place in the path
fn walk<'a>(
    value: &'a Value,
    parts: &[&str],
    found: &mut Vec<&'a Value>,
    seen: &mut HashSet<(*const Value, usize)>,
    in_array: bool
) {
    let Some((part, rest)) = parts.split_first() else {
        found.push(value);
        return;
    };

    match value {
        Value::Document(doc) => {
            if let Some(next) = doc.fields.get(*part) {
                walk(next, rest, found, seen, in_array);
            }
        }
        Value::Array(items) => {
            if in_array && !seen.insert((value, parts.len())) {
                return;
            }
            if let Some(next) = array_index(part).and_then(|i| items.get(i)) {
                walk(next, rest, found, seen, true);
            }
            for item in items {
                if let Value::Document(_) = item {
                    walk(item, parts, found, seen, true);
                }
            }
        }
        _ => {}
    }
}

fn set_in_document(
    doc: &mut Document,
    parts: &[&str],
    value: Value,
    path: &str
) -> Result<(), Error> {
    let Some((first, rest)) = parts.split_first() else {
        return Ok(());
    };
    if rest.is_empty() {
        doc.fields.insert(*first, value);
        return Ok(());
    }

    let next = doc.fields.get_or_insert_with(first, || Value::Document(Document::new()));
    set_in_value(next, rest, value, path)
}

fn set_in_value(target: &mut Value, parts: &[&str], value: Value, path: &str) -> Result<(), Error> {
    match target {
        Value::Document(doc) => set_in_document(doc, parts, value, path),
        Value::Array(items) => {
            let Some((first, rest)) = parts.split_first() else {
                return Ok(());
            };
            let Some(index) = array_index(first) else {
                // digits too big for a usize are still a position, far past the end
                let huge = !first.starts_with('0') && first.bytes().all(|b| b.is_ascii_digit());
                let why = if huge {
                    "is past the end of the array"
                } else {
                    "is not a position in an array"
                };
                return Err(Error::invalid(format!("cannot set {}, {} {}", path, first, why)));
            };
            if index > items.len() {
                return Err(
                    Error::invalid(
                        format!("cannot set {}, {} is past the end of the array", path, index)
                    )
                );
            }

            let appended = index == items.len();
            if appended {
                items.push(Value::Null);
            }
            let slot = &mut items[index];
            if rest.is_empty() {
                *slot = value;
                return Ok(());
            }
            if appended {
                *slot = Value::Document(Document::new());
            }
            set_in_value(slot, rest, value, path)
        }
        _ =>
            Err(
                Error::invalid(
                    format!("cannot set {}, it goes through something that is not a document or an array", path)
                )
            ),
    }
}

impl Document {
    pub fn from_pairs(pairs: Vec<(&str, Value)>) -> Self {
        let mut doc = Document::new();
        for (name, value) in pairs {
            doc.fields.insert(name.to_string(), value);
        }
        doc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_id_adds_object_id() {
        let mut doc = Document::new();
        doc.ensure_id();
        assert!(matches!(doc.fields.get("_id"), Some(Value::ObjectId(_))));
    }

    #[test]
    fn ensure_id_keeps_existing_id() {
        let mut doc = Document::new();
        doc.fields.insert(String::from("_id"), Value::Int(5));
        doc.ensure_id();
        assert!(matches!(doc.fields.get("_id"), Some(Value::Int(5))));
    }

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn nested() -> Document {
        let city = Document::from_pairs(vec![("name", s("Leeds")), ("zip", Value::Int(1))]);
        let address = Document::from_pairs(
            vec![("city", Value::Document(city)), ("line", s("1 High St"))]
        );
        Document::from_pairs(
            vec![
                ("name", s("Dylan")),
                ("address", Value::Document(address)),
                ("tags", Value::Array(vec![s("a")]))
            ]
        )
    }

    #[test]
    fn get_path_follows_documents() {
        let doc = nested();
        assert!(matches!(doc.get_path("name"), Some(Value::String(n)) if n == "Dylan"));
        assert!(matches!(doc.get_path("address.line"), Some(Value::String(n)) if n == "1 High St"));
        assert!(matches!(doc.get_path("address.city.zip"), Some(Value::Int(1))));
        assert!(matches!(doc.get_path("address"), Some(Value::Document(_))));
    }

    #[test]
    fn get_path_finds_nothing_for_a_path_that_does_not_lead_anywhere() {
        let doc = nested();
        for path in [
            "",
            ".",
            "nope",
            "name.first",
            "address.nope",
            "address.city.nope.deeper",
            "address..line",
            ".address",
            "address.",
            "tags.1",
            "tags.a",
            "tags.00",
            "tags.+0",
            "tags.-1",
            "address.line.x",
        ] {
            assert!(doc.get_path(path).is_none(), "{:?}", path);
        }
    }

    #[test]
    fn set_path_makes_the_documents_on_the_way() {
        let mut doc = Document::new();
        doc.set_path("a.b.c", Value::Int(1)).unwrap();
        assert!(matches!(doc.get_path("a.b.c"), Some(Value::Int(1))));

        doc.set_path("a.b.d", Value::Int(2)).unwrap();
        doc.set_path("a.e", Value::Int(3)).unwrap();
        doc.set_path("top", Value::Int(4)).unwrap();
        assert!(matches!(doc.get_path("a.b.c"), Some(Value::Int(1))));
        assert!(matches!(doc.get_path("a.b.d"), Some(Value::Int(2))));
        assert!(matches!(doc.get_path("a.e"), Some(Value::Int(3))));
        assert!(matches!(doc.get_path("top"), Some(Value::Int(4))));

        doc.set_path("a.b.c", s("replaced")).unwrap();
        assert!(matches!(doc.get_path("a.b.c"), Some(Value::String(_))));
    }

    #[test]
    fn set_path_refuses_to_go_through_something_that_is_not_a_document() {
        let mut doc = nested();
        assert!(doc.set_path("name.first", Value::Int(1)).is_err());
        assert!(doc.set_path("tags.x", Value::Int(1)).is_err());
        assert!(doc.set_path("tags.5", Value::Int(1)).is_err());
        assert!(doc.set_path("tags.01", Value::Int(1)).is_err());
        assert!(doc.set_path("tags.0.x", Value::Int(1)).is_err());
        assert!(doc.set_path("address.line.x", Value::Int(1)).is_err());
        assert!(matches!(doc.get_path("name"), Some(Value::String(_))));
        assert!(matches!(doc.get_path("tags"), Some(Value::Array(_))));
    }

    #[test]
    fn set_path_refuses_bad_names() {
        let mut doc = Document::new();
        for path in ["", ".", "a.", ".a", "a..b", "$a", "a.$b", "$"] {
            assert!(doc.set_path(path, Value::Int(1)).is_err(), "{:?}", path);
        }
        assert!(doc.fields.is_empty());
    }

    #[test]
    fn check_names_looks_at_every_level() {
        assert!(nested().check_names().is_ok());
        assert!(Document::new().check_names().is_ok());

        let bad = |name: &str| Document::from_pairs(vec![(name, Value::Int(1))]);
        for name in ["", "a.b", "$a", "$"] {
            assert!(bad(name).check_names().is_err(), "{:?}", name);
        }

        let deep = Document::from_pairs(vec![("a", Value::Document(bad("b.c")))]);
        assert!(deep.check_names().is_err());
        let in_array = Document::from_pairs(
            vec![("a", Value::Array(vec![Value::Int(1), Value::Document(bad("$x"))]))]
        );
        assert!(in_array.check_names().is_err());
        let array_in_array = Value::Array(vec![Value::Array(vec![Value::Document(bad(""))])]);
        assert!(
            Document::from_pairs(vec![("a", array_in_array)])
                .check_names()
                .is_err()
        );
    }

    fn with_arrays() -> Document {
        let item = |name: &str, price: i64| {
            Value::Document(
                Document::from_pairs(vec![("name", s(name)), ("price", Value::Int(price))])
            )
        };
        Document::from_pairs(
            vec![
                ("scores", Value::Array(vec![Value::Int(10), Value::Int(20), Value::Int(30)])),
                ("items", Value::Array(vec![item("a", 5), item("b", 7), Value::Int(1)])),
                ("grid", Value::Array(vec![Value::Array(vec![Value::Int(1), Value::Int(2)])]))
            ]
        )
    }

    #[test]
    fn get_path_goes_to_a_position_in_an_array() {
        let doc = with_arrays();
        assert!(matches!(doc.get_path("scores.0"), Some(Value::Int(10))));
        assert!(matches!(doc.get_path("scores.2"), Some(Value::Int(30))));
        assert!(matches!(doc.get_path("items.1.price"), Some(Value::Int(7))));
        assert!(matches!(doc.get_path("items.0.name"), Some(Value::String(n)) if n == "a"));
        assert!(matches!(doc.get_path("grid.0.1"), Some(Value::Int(2))));
        assert!(doc.get_path("scores.3").is_none());
        // a field name does not go through an array by itself, only `resolve` does
        assert!(doc.get_path("items.price").is_none());
        assert!(doc.get_path("items.2.price").is_none());
    }

    #[test]
    fn resolve_finds_every_value_a_path_can_mean() {
        let doc = with_arrays();
        let ints = |path: &str| -> Vec<i64> {
            let mut found: Vec<i64> = doc
                .resolve(path)
                .iter()
                .filter_map(|v| {
                    match v {
                        Value::Int(n) => Some(*n),
                        _ => None,
                    }
                })
                .collect();
            found.sort();
            found
        };

        assert_eq!(ints("items.price"), vec![5, 7]);
        assert_eq!(ints("scores.1"), vec![20]);
        assert_eq!(ints("items.0.price"), vec![5]);
        assert_eq!(ints("items.9.price"), Vec::<i64>::new());
        assert_eq!(ints("nope"), Vec::<i64>::new());
        assert_eq!(ints("scores.x"), Vec::<i64>::new());
        assert_eq!(ints("grid.0.0"), vec![1]);
        assert_eq!(doc.resolve("scores").len(), 1);
        assert!(matches!(doc.resolve("scores")[0], Value::Array(items) if items.len() == 3));
        assert_eq!(doc.resolve("items").len(), 1);
        assert_eq!(nested().resolve("address.city.zip").len(), 1);
        assert_eq!(nested().resolve("address.nope").len(), 0);
    }

    #[test]
    fn set_path_into_an_array() {
        let mut doc = with_arrays();
        doc.set_path("scores.1", Value::Int(99)).unwrap();
        assert!(matches!(doc.get_path("scores.1"), Some(Value::Int(99))));

        doc.set_path("scores.3", Value::Int(40)).unwrap();
        assert!(matches!(doc.get_path("scores.3"), Some(Value::Int(40))));
        assert!(matches!(doc.get_path("scores"), Some(Value::Array(items)) if items.len() == 4));

        doc.set_path("items.0.price", Value::Int(6)).unwrap();
        assert!(matches!(doc.get_path("items.0.price"), Some(Value::Int(6))));
        doc.set_path("items.3.price", Value::Int(8)).unwrap();
        assert!(matches!(doc.get_path("items.3.price"), Some(Value::Int(8))));
        doc.set_path("grid.0.2", Value::Int(3)).unwrap();
        assert!(matches!(doc.get_path("grid.0.2"), Some(Value::Int(3))));
    }

    #[test]
    fn set_path_into_an_array_refuses_what_would_not_make_sense() {
        let mut doc = with_arrays();
        assert!(doc.set_path("scores.9", Value::Int(1)).is_err());
        assert!(doc.set_path("scores.1000000000", Value::Int(1)).is_err());
        assert!(doc.set_path("scores.name", Value::Int(1)).is_err());
        assert!(doc.set_path("scores.-1", Value::Int(1)).is_err());
        assert!(doc.set_path("items.2.price", Value::Int(1)).is_err());
        assert!(matches!(doc.get_path("scores"), Some(Value::Array(items)) if items.len() == 3));
    }

    #[test]
    fn a_number_is_a_field_name_in_a_document() {
        let mut doc = Document::new();
        doc.set_path("a.0", Value::Int(1)).unwrap();
        assert!(matches!(doc.get_path("a"), Some(Value::Document(_))));
        assert!(matches!(doc.get_path("a.0"), Some(Value::Int(1))));
    }

    #[test]
    fn with_values_gives_what_resolve_gives() {
        let docs = [
            with_arrays(),
            nested(),
            Document::new(),
            Document::from_pairs(vec![("a", Value::Null)]),
        ];
        let paths = [
            "",
            "name",
            "nope",
            "address",
            "address.city",
            "address.city.zip",
            "address.nope.deeper",
            "name.first",
            "scores",
            "scores.0",
            "scores.1",
            "scores.9",
            "scores.x",
            "items.price",
            "items.0.price",
            "items.1.name",
            "items.2.price",
            "grid.0.1",
            "tags",
            "tags.0",
            "a",
            "a.b",
        ];
        for doc in &docs {
            for path in paths {
                let direct = doc.resolve(path);
                doc.with_values(path, |values| {
                    assert_eq!(values.len(), direct.len(), "{:?}", path);
                    for (a, b) in values.iter().zip(&direct) {
                        assert!(**a == **b, "{:?}", path);
                    }
                });
            }
        }
    }

    #[test]
    fn set_path_refuses_what_would_nest_too_deep_and_does_not_overflow_the_stack() {
        let path = |parts: usize| vec!["a"; parts].join(".");
        let nest = |n: usize| (0..n).fold(Value::Int(1), |inner, _| Value::Array(vec![inner]));

        let mut doc = Document::new();
        doc.set_path(&path(MAX_DOC_DEPTH), Value::Int(1)).unwrap();
        assert_eq!(Value::Document(doc.clone()).depth(), MAX_DOC_DEPTH);

        for parts in [MAX_DOC_DEPTH + 1, 150, 5_000, 200_000] {
            let mut doc = Document::new();
            let error = doc.set_path(&path(parts), Value::Int(1)).unwrap_err();
            assert!(matches!(error, Error::Limit(_)), "{} parts", parts);
            assert!(doc.fields.is_empty());
        }

        // the value counts too: 5 parts and a value 94 deep is 99, one more is not
        let mut doc = Document::new();
        doc.set_path(&path(5), nest(MAX_DOC_DEPTH - 5)).unwrap();
        assert_eq!(Value::Document(doc).depth(), MAX_DOC_DEPTH);
        let mut doc = Document::new();
        assert!(doc.set_path(&path(5), nest(MAX_DOC_DEPTH - 4)).is_err());
        assert!(doc.set_path("a", nest(MAX_DOC_DEPTH)).is_err());
        assert!(doc.set_path("a", nest(MAX_DOC_DEPTH - 1)).is_ok());
    }

    #[test]
    fn an_array_position_counts_as_a_level_as_well() {
        let mut doc = Document::from_pairs(vec![("a", Value::Array(vec![]))]);
        let deep = vec!["a"; MAX_DOC_DEPTH - 1].join(".");
        assert!(doc.set_path(&format!("a.0.{}", deep), Value::Int(1)).is_err());
        assert!(doc.set_path("a.0.b", Value::Int(1)).is_ok());
        assert_eq!(Value::Document(doc).depth(), 3);
    }

    // {"0": [{"0": [{"0": ... 1 ...}]}]}, which a path of zeros can follow by position or
    // by element at every level
    fn zeros(levels: usize) -> Document {
        let mut value = Value::Int(1);
        for _ in 0..levels {
            let doc = Document::from_pairs(vec![("0", value)]);
            value = Value::Array(vec![Value::Document(doc)]);
        }
        Document::from_pairs(vec![("0", value)])
    }

    #[test]
    fn resolve_through_arrays_in_arrays_does_not_blow_up() {
        let doc = zeros(45);
        let start = std::time::Instant::now();
        // 1 + 45 parts is every level by element, 1 + 90 every level by position
        for parts in [46, 60, 70, 91] {
            let path = vec!["0"; parts].join(".");
            let found = doc.resolve(&path);
            doc.with_values(&path, |values| assert_eq!(values.len(), found.len()));
            // other routes end on the arrays and documents on the way, not many of them
            let ints = found
                .iter()
                .filter(|v| matches!(v, Value::Int(1)))
                .count();
            assert!((1..=2).contains(&ints), "{} parts, {} ints", parts, ints);
            assert!(found.len() < 200, "{} parts, {} found", parts, found.len());
        }
        assert!(doc.resolve(&vec!["0"; 92].join(".")).is_empty());
        assert!(doc.resolve(&vec!["0"; 30].join(".")).len() < 200);
        assert!(start.elapsed().as_secs() < 2, "{:?}", start.elapsed());
    }

    #[test]
    fn resolve_goes_through_arrays_of_documents_with_arrays() {
        let c = |n: i64| Value::Document(Document::from_pairs(vec![("c", Value::Int(n))]));
        let b = |items: Vec<Value>|
            Value::Document(Document::from_pairs(vec![("b", Value::Array(items))]));
        let doc = Document::from_pairs(
            vec![("a", Value::Array(vec![b(vec![c(1), c(2)]), b(vec![c(3)]), b(vec![])]))]
        );
        let found = doc.resolve("a.b.c");
        assert!(matches!(found[..], [Value::Int(1), Value::Int(2), Value::Int(3)]));
        let found = doc.resolve("a.1.b.0.c");
        assert!(matches!(found[..], [Value::Int(3)]));
    }

    #[test]
    fn with_values_gives_nothing_through_a_plain_value() {
        let doc = nested();
        assert_eq!(
            doc.with_values("name.x.y", |values| values.len()),
            0
        );
        assert_eq!(
            doc.with_values("address.city.zip.x", |values| values.len()),
            0
        );
        assert_eq!(
            doc.with_values("tags.0", |values| values.len()),
            1
        );
    }

    #[test]
    fn set_path_checks_a_long_path_before_collecting_it() {
        let mut doc = Document::new();
        let long = vec!["a"; 1_000_000].join(".");
        let error = doc.set_path(&long, Value::Int(1)).unwrap_err();
        assert!(matches!(error, Error::Limit(_)));
        let bad = format!("{}.$x", long);
        assert!(matches!(doc.set_path(&bad, Value::Int(1)).unwrap_err(), Error::Invalid(_)));
        assert!(doc.fields.is_empty());
    }

    #[test]
    fn a_position_too_big_for_a_usize_is_past_the_end() {
        let mut doc = with_arrays();
        let message = |error: Error| error.to_string();
        let huge = doc.set_path("scores.99999999999999999999999", Value::Int(1)).unwrap_err();
        assert!(message(huge).contains("past the end"));
        let leading = doc.set_path("scores.01", Value::Int(1)).unwrap_err();
        assert!(message(leading).contains("not a position"));
        let name = doc.set_path("scores.x", Value::Int(1)).unwrap_err();
        assert!(message(name).contains("not a position"));
    }
}
