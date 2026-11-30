use std::collections::HashMap;

use super::object_id::ObjectId;
use super::value::Value;

pub struct Document {
    pub fields: HashMap<String, Value>,
}

impl Document {
    pub fn new() -> Self {
        Document { fields: HashMap::new() }
    }

    // Top-level documents get an _id when stored. Nested ones don't.
    pub fn ensure_id(&mut self) {
        self.fields.entry(String::from("_id")).or_insert_with(|| Value::ObjectId(ObjectId::new()));
    }
}
