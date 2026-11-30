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
}
