use super::document::Document;
use super::object_id::ObjectId;

pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    ObjectId(ObjectId),
    Array(Vec<Value>),
    Document(Document),
}

pub fn print_value(value: &Value) {
    match value {
        Value::Null => println!("Null"),
        Value::Bool(b) => println!("Bool: {}", b),
        Value::Int(n) => println!("Int: {}", n),
        Value::Float(n) => println!("Float: {}", n),
        Value::String(s) => println!("String: {}", s),
        Value::ObjectId(id) => println!("ObjectId: {}", id),
        Value::Array(items) => {
            println!("Array:");
            for item in items {
                print_value(item);
            }
        }
        Value::Document(doc) => {
            println!("Document:");
            for (name, field) in &doc.fields {
                println!("{}:", name);
                print_value(field);
            }
        }
    }
}
