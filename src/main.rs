use std::path::Path;

use crate::document::document::Document;
use crate::document::value::{ Value, print_value };
use crate::engine::database::Database;

mod document;
mod engine;
mod query;
mod storage;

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

    let values = [
        Value::Null,
        Value::Bool(true),
        Value::Int(25),
        Value::Float(3.14),
        Value::String(String::from("Hello, World!")),
    ];

    for value in &values {
        print_value(value);
    }

    let mut db = Database::open(Path::new("ferrite.log")).unwrap();
    println!("users already stored: {}", db.find("users", &Document::new()).unwrap().len());

    let id = db.insert("users", user).unwrap();
    println!("inserted {}", id);
    println!("found: {}", db.get("users", &id).is_some());

    let mut over_18 = Document::new();
    over_18.fields.insert(String::from("$gt"), Value::Int(18));
    let mut filter = Document::new();
    filter.fields.insert(String::from("age"), Value::Document(over_18));
    println!("age > 18: {}", db.find("users", &filter).unwrap().len());

    let mut add_one = Document::new();
    add_one.fields.insert(String::from("age"), Value::Int(1));
    let mut update = Document::new();
    update.fields.insert(String::from("$inc"), Value::Document(add_one));
    println!("updated: {}", db.update("users", &filter, &update).unwrap());

    db.delete("users", &id).unwrap();
    println!("found after delete: {}", db.get("users", &id).is_some());
}
