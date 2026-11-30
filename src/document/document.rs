use std::collections::HashMap;

use super::object_id::ObjectId;
use super::value::Value;

#[derive(Clone, PartialEq)]
pub struct Document {
    pub fields: HashMap<String, Value>,
}

impl Document {
    pub fn new() -> Self {
        Document { fields: HashMap::new() }
    }

    pub fn ensure_id(&mut self) {
        self.fields.entry(String::from("_id")).or_insert_with(|| Value::ObjectId(ObjectId::new()));
    }

    // "address.city" is the city field of the address document
    pub fn get_path(&self, path: &str) -> Option<&Value> {
        let mut parts = path.split('.');
        let mut current = self.fields.get(parts.next()?)?;
        for part in parts {
            let Value::Document(doc) = current else {
                return None;
            };
            current = doc.fields.get(part)?;
        }
        Some(current)
    }

    // Makes the documents on the way if they are not there. Fails if one of
    // them is something else, a number for instance.
    pub fn set_path(&mut self, path: &str, value: Value) -> Result<(), String> {
        if path.split('.').any(|part| (part.is_empty() || part.starts_with('$'))) {
            return Err(format!("{:?} is not a field name", path));
        }

        let (parents, last) = match path.rsplit_once('.') {
            Some((parents, last)) => (Some(parents), last),
            None => (None, path),
        };

        let mut current = self;
        for part in parents.into_iter().flat_map(|parents| parents.split('.')) {
            let next = current.fields
                .entry(part.to_string())
                .or_insert_with(|| Value::Document(Document::new()));
            match next {
                Value::Document(doc) => {
                    current = doc;
                }
                _ => {
                    return Err(format!("cannot set {} because {} is not a document", path, part));
                }
            }
        }
        current.fields.insert(last.to_string(), value);
        Ok(())
    }

    // Field names can't be empty, hold a dot or start with a $, at any depth.
    // A dot would clash with paths, and a $ with operators.
    pub fn check_names(&self) -> Result<(), String> {
        for (name, value) in &self.fields {
            if name.is_empty() || name.contains('.') || name.starts_with('$') {
                return Err(format!("{:?} is not allowed as a field name", name));
            }
            value.check_names()?;
        }
        Ok(())
    }

    pub fn text_field(&self, name: &str) -> Result<String, String> {
        match self.fields.get(name) {
            Some(Value::String(text)) => Ok(text.clone()),
            _ => Err(format!("missing text field {}", name)),
        }
    }

    pub fn doc_field(&self, name: &str) -> Result<Document, String> {
        match self.fields.get(name) {
            Some(Value::Document(doc)) => Ok(doc.clone()),
            _ => Err(format!("missing document field {}", name)),
        }
    }

    pub fn id_field(&self, name: &str) -> Result<ObjectId, String> {
        match self.fields.get(name) {
            Some(Value::ObjectId(id)) => Ok(*id),
            _ => Err(format!("missing id field {}", name)),
        }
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
            "tags.0",
            "tags.a",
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
        assert!(doc.set_path("tags.0", Value::Int(1)).is_err());
        assert!(doc.set_path("address.line.x", Value::Int(1)).is_err());
        // and left it alone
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
}
