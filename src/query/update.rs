use crate::document::document::Document;
use crate::document::value::Value;

// can leave doc half changed on Err, so callers pass a copy
pub fn apply_update(doc: &mut Document, update: &Document) -> Result<(), String> {
    for (op, arg) in &update.fields {
        let Value::Document(targets) = arg else {
            return Err(format!("{} needs a document", op));
        };

        for (name, value) in &targets.fields {
            if name.split('.').next() == Some("_id") {
                return Err(String::from("_id cannot be changed"));
            }

            match op.as_str() {
                "$set" => {
                    value.check_names()?;
                    doc.set_path(name, value.clone())?;
                }
                "$inc" => increment(doc, name, value)?,
                _ => {
                    return Err(format!("unknown operator {}", op));
                }
            }
        }
    }
    Ok(())
}

fn increment(doc: &mut Document, name: &str, amount: &Value) -> Result<(), String> {
    let new_value = match (doc.get_path(name), amount) {
        (None, Value::Int(_) | Value::Float(_)) => amount.clone(),
        (Some(Value::Int(a)), Value::Int(b)) => {
            Value::Int(a.checked_add(*b).ok_or("integer overflow")?)
        }
        (Some(Value::Int(a)), Value::Float(b)) => Value::Float((*a as f64) + b),
        (Some(Value::Float(a)), Value::Int(b)) => Value::Float(a + (*b as f64)),
        (Some(Value::Float(a)), Value::Float(b)) => Value::Float(a + b),
        _ => {
            return Err(format!("cannot $inc field {}", name));
        }
    };

    doc.set_path(name, new_value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn update(op: &str, pairs: Vec<(&str, Value)>) -> Document {
        Document::from_pairs(vec![(op, Value::Document(Document::from_pairs(pairs)))])
    }

    fn person() -> Document {
        Document::from_pairs(vec![("name", s("Dylan")), ("age", Value::Int(25))])
    }

    #[test]
    fn set_adds_and_overwrites() {
        let mut doc = person();
        let change = update("$set", vec![("name", s("Sam")), ("city", s("Leeds"))]);
        apply_update(&mut doc, &change).unwrap();

        assert!(matches!(doc.fields.get("name"), Some(Value::String(n)) if n == "Sam"));
        assert!(matches!(doc.fields.get("city"), Some(Value::String(c)) if c == "Leeds"));
    }

    #[test]
    fn inc_adds_to_numbers() {
        let mut doc = person();
        apply_update(&mut doc, &update("$inc", vec![("age", Value::Int(1))])).unwrap();
        assert!(matches!(doc.fields.get("age"), Some(Value::Int(26))));

        apply_update(&mut doc, &update("$inc", vec![("age", Value::Float(0.5))])).unwrap();
        assert!(matches!(doc.fields.get("age"), Some(Value::Float(n)) if *n == 26.5));
    }

    #[test]
    fn inc_creates_a_missing_field() {
        let mut doc = person();
        apply_update(&mut doc, &update("$inc", vec![("visits", Value::Int(1))])).unwrap();
        assert!(matches!(doc.fields.get("visits"), Some(Value::Int(1))));
    }

    #[test]
    fn inc_errors() {
        let mut doc = person();
        assert!(apply_update(&mut doc, &update("$inc", vec![("name", Value::Int(1))])).is_err());
        assert!(apply_update(&mut doc, &update("$inc", vec![("age", s("one"))])).is_err());

        doc.fields.insert(String::from("big"), Value::Int(i64::MAX));
        assert!(apply_update(&mut doc, &update("$inc", vec![("big", Value::Int(1))])).is_err());
    }

    #[test]
    fn id_cannot_be_changed() {
        let mut doc = person();
        assert!(apply_update(&mut doc, &update("$set", vec![("_id", Value::Int(1))])).is_err());
    }

    #[test]
    fn bad_updates_are_errors() {
        let mut doc = person();
        assert!(apply_update(&mut doc, &update("$nope", vec![("age", Value::Int(1))])).is_err());

        let not_a_document = Document::from_pairs(vec![("$set", Value::Int(1))]);
        assert!(apply_update(&mut doc, &not_a_document).is_err());
    }

    fn with_address() -> Document {
        let city = Document::from_pairs(vec![("name", s("Leeds")), ("zip", Value::Int(10))]);
        let address = Document::from_pairs(vec![("city", Value::Document(city))]);
        Document::from_pairs(vec![("name", s("Dylan")), ("address", Value::Document(address))])
    }

    #[test]
    fn set_with_a_path() {
        let mut doc = with_address();
        let change = update(
            "$set",
            vec![("address.city.name", s("York")), ("address.line", s("1 High St"))]
        );
        apply_update(&mut doc, &change).unwrap();

        assert!(matches!(doc.get_path("address.city.name"), Some(Value::String(n)) if n == "York"));
        assert!(matches!(doc.get_path("address.line"), Some(Value::String(n)) if n == "1 High St"));
        assert!(matches!(doc.get_path("address.city.zip"), Some(Value::Int(10))));

        apply_update(&mut doc, &update("$set", vec![("a.b.c", Value::Int(1))])).unwrap();
        assert!(matches!(doc.get_path("a.b.c"), Some(Value::Int(1))));
    }

    #[test]
    fn inc_with_a_path() {
        let mut doc = with_address();
        apply_update(&mut doc, &update("$inc", vec![("address.city.zip", Value::Int(5))])).unwrap();
        assert!(matches!(doc.get_path("address.city.zip"), Some(Value::Int(15))));

        apply_update(&mut doc, &update("$inc", vec![("stats.visits", Value::Int(1))])).unwrap();
        assert!(matches!(doc.get_path("stats.visits"), Some(Value::Int(1))));

        assert!(
            apply_update(
                &mut doc,
                &update("$inc", vec![("address.city.name", Value::Int(1))])
            ).is_err()
        );
    }

    #[test]
    fn a_path_cannot_go_through_a_value_that_is_not_a_document() {
        let mut doc = with_address();
        assert!(apply_update(&mut doc, &update("$set", vec![("name.first", s("D"))])).is_err());
        assert!(
            apply_update(&mut doc, &update("$inc", vec![("name.count", Value::Int(1))])).is_err()
        );
    }

    #[test]
    fn id_cannot_be_changed_by_a_path_either() {
        let mut doc = with_address();
        assert!(apply_update(&mut doc, &update("$set", vec![("_id.x", Value::Int(1))])).is_err());
        assert!(apply_update(&mut doc, &update("$inc", vec![("_id", Value::Int(1))])).is_err());
        // a field that only starts with the same letters is fine
        assert!(apply_update(&mut doc, &update("$set", vec![("_idea", Value::Int(1))])).is_ok());
    }

    #[test]
    fn set_refuses_bad_names_in_the_path_and_the_value() {
        let mut doc = with_address();
        for path in ["a..b", ".a", "a.", "$a", "a.$b"] {
            assert!(
                apply_update(&mut doc, &update("$set", vec![(path, Value::Int(1))])).is_err(),
                "{:?}",
                path
            );
        }

        let bad_value = Value::Document(Document::from_pairs(vec![("x.y", Value::Int(1))]));
        assert!(apply_update(&mut doc, &update("$set", vec![("a", bad_value)])).is_err());
        let bad_in_array = Value::Array(
            vec![Value::Document(Document::from_pairs(vec![("$x", Value::Int(1))]))]
        );
        assert!(apply_update(&mut doc, &update("$set", vec![("a", bad_in_array)])).is_err());
    }
}
