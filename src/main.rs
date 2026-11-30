use crate::document::document::Document;
use crate::document::value::{ Value, print_value };

mod document;

fn main() {
    let mut address = Document::new();
    address.fields.insert(String::from("city"), Value::String(String::from("Leeds")));

    let mut user = Document::new();
    user.fields.insert(String::from("name"), Value::String(String::from("Dylan")));
    user.fields.insert(String::from("age"), Value::Int(25));
    user.fields.insert(String::from("address"), Value::Document(address));
    user.fields.insert(
        String::from("scores"),
        Value::Array(vec![Value::Int(1), Value::Float(2.5)])
    );

    user.ensure_id();

    let values = [
        Value::Null,
        Value::Bool(true),
        Value::Int(25),
        Value::Float(3.14),
        Value::String(String::from("Hello, World!")),
        Value::Document(user),
    ];

    for value in &values {
        print_value(value);
    }
}
