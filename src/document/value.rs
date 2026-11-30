use std::cmp::Ordering;

use super::document::Document;
use super::object_id::ObjectId;

#[derive(Clone, PartialEq)]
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

impl Value {
    // Int and Float compare as numbers. Other mixed types have no order.
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Float(b)) => (*a as f64).partial_cmp(b),
            (Value::Float(a), Value::Int(b)) => a.partial_cmp(&(*b as f64)),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }

    // Unlike ==, Int(1) equals Float(1.0).
    pub fn equals(&self, other: &Value) -> bool {
        match self.compare(other) {
            Some(order) => order == Ordering::Equal,
            None => self == other,
        }
    }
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
