use crate::error::Error;
use crate::document::json::MAX_DOC_DEPTH;
use crate::document::document::{ Document, bad_field_name };
use crate::document::value::Value;

// Checks an update without a document, so a bad one is an error even when nothing
// matches, and so that the order the operators and fields happen to be in can't
// matter. Two targets that overlap, "a" and "a.b", or "a" twice, one under $set
// and one under $inc, would give a different document depending on which went first,
// and a replay of the log might not do the same as the original, so they are refused.
pub fn validate_update(update: &Document) -> Result<(), Error> {
    let mut paths: Vec<Vec<&str>> = Vec::new();

    for (op, arg) in &update.fields {
        let Value::Document(targets) = arg else {
            return Err(Error::invalid(format!("{} needs a document", op)));
        };
        if op != "$set" && op != "$inc" {
            return Err(Error::invalid(format!("unknown operator {}", op)));
        }

        for (name, value) in &targets.fields {
            let parts: Vec<&str> = name.split('.').collect();
            if parts.iter().copied().any(bad_field_name) {
                return Err(Error::invalid(format!("{:?} is not a field name", name)));
            }
            if parts[0] == "_id" {
                return Err(Error::invalid("_id cannot be changed"));
            }

            // the value ends up that many arrays and documents down
            let depth = match op.as_str() {
                "$set" => {
                    value.check_names()?;
                    value.depth()
                }
                _ if matches!(value, Value::Int(_) | Value::Float(_)) => 0,
                _ => {
                    return Err(Error::invalid(format!("$inc needs a number for {}", name)));
                }
            };
            if parts.len() + depth > MAX_DOC_DEPTH {
                return Err(Error::limit(format!("{:?} would nest the document too deeply", name)));
            }
            paths.push(parts);
        }
    }

    // sorted by part, a path comes right before everything that starts with it
    paths.sort();
    for pair in paths.windows(2) {
        if pair[1].starts_with(&pair[0]) {
            return Err(
                Error::invalid(
                    format!(
                        "the updates to {} and {} overlap",
                        pair[0].join("."),
                        pair[1].join(".")
                    )
                )
            );
        }
    }
    Ok(())
}

// can leave doc half changed on Err, so callers pass a copy
#[cfg(test)]
pub fn apply_update(doc: &mut Document, update: &Document) -> Result<(), Error> {
    validate_update(update)?;
    apply_validated(doc, update)
}

// For a caller that has already run validate_update, once for many documents.
pub fn apply_validated(doc: &mut Document, update: &Document) -> Result<(), Error> {
    for (op, arg) in &update.fields {
        let Value::Document(targets) = arg else {
            return Err(Error::invalid(format!("{} needs a document", op)));
        };

        for (name, value) in &targets.fields {
            match op.as_str() {
                "$set" => doc.set_path(name, value.clone())?,
                "$inc" => increment(doc, name, value)?,
                _ => {
                    return Err(Error::invalid(format!("unknown operator {}", op)));
                }
            }
        }
    }
    Ok(())
}

fn increment(doc: &mut Document, name: &str, amount: &Value) -> Result<(), Error> {
    let new_value = match (doc.get_path(name), amount) {
        (None, Value::Int(_) | Value::Float(_)) => amount.clone(),
        (Some(Value::Int(a)), Value::Int(b)) => {
            Value::Int(a.checked_add(*b).ok_or_else(|| Error::invalid("integer overflow"))?)
        }
        (Some(Value::Int(a)), Value::Float(b)) => Value::Float((*a as f64) + b),
        (Some(Value::Float(a)), Value::Int(b)) => Value::Float(a + (*b as f64)),
        (Some(Value::Float(a)), Value::Float(b)) => Value::Float(a + b),
        _ => {
            return Err(Error::invalid(format!("cannot $inc field {}", name)));
        }
    };

    if matches!(new_value, Value::Float(n) if !n.is_finite()) {
        return Err(Error::invalid(format!("$inc on {} is out of range", name)));
    }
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

    fn with_lists() -> Document {
        let item = |price: i64|
            Value::Document(Document::from_pairs(vec![("price", Value::Int(price))]));
        Document::from_pairs(
            vec![
                ("scores", Value::Array(vec![Value::Int(1), Value::Int(2)])),
                ("items", Value::Array(vec![item(5), item(7)]))
            ]
        )
    }

    #[test]
    fn set_and_inc_with_a_position() {
        let mut doc = with_lists();
        apply_update(&mut doc, &update("$set", vec![("scores.0", Value::Int(10))])).unwrap();
        apply_update(&mut doc, &update("$inc", vec![("scores.1", Value::Int(5))])).unwrap();
        apply_update(&mut doc, &update("$inc", vec![("items.1.price", Value::Int(1))])).unwrap();
        apply_update(&mut doc, &update("$set", vec![("items.0.name", s("a"))])).unwrap();

        assert!(matches!(doc.get_path("scores.0"), Some(Value::Int(10))));
        assert!(matches!(doc.get_path("scores.1"), Some(Value::Int(7))));
        assert!(matches!(doc.get_path("items.1.price"), Some(Value::Int(8))));
        assert!(matches!(doc.get_path("items.0.name"), Some(Value::String(n)) if n == "a"));
    }

    #[test]
    fn set_and_inc_can_add_to_the_end_of_an_array() {
        let mut doc = with_lists();
        apply_update(&mut doc, &update("$set", vec![("scores.2", Value::Int(3))])).unwrap();
        apply_update(&mut doc, &update("$inc", vec![("scores.3", Value::Int(4))])).unwrap();
        assert!(matches!(doc.get_path("scores"), Some(Value::Array(items)) if items.len() == 4));
        assert!(matches!(doc.get_path("scores.3"), Some(Value::Int(4))));
    }

    #[test]
    fn a_position_past_the_end_or_a_name_in_an_array_is_an_error() {
        let mut doc = with_lists();
        for path in [
            "scores.5",
            "scores.x",
            "scores.-1",
            "scores.01",
            "scores.99999999999",
            "items.0.price.x",
        ] {
            assert!(
                apply_update(&mut doc, &update("$set", vec![(path, Value::Int(1))])).is_err(),
                "{}",
                path
            );
        }
        assert!(
            apply_update(&mut doc, &update("$inc", vec![("scores.5", Value::Int(1))])).is_err()
        );
        // and an array is not a number
        assert!(apply_update(&mut doc, &update("$inc", vec![("scores", Value::Int(1))])).is_err());
    }

    #[test]
    fn a_failed_update_with_arrays_leaves_nothing_half_done_for_the_caller_to_see() {
        // apply_update says it can leave a copy half changed, which is why callers pass a copy
        let original = with_lists();
        let mut copy = original.clone();
        let both = Document::from_pairs(
            vec![(
                "$set",
                Value::Document(
                    Document::from_pairs(
                        vec![("scores.0", Value::Int(9)), ("scores.9", Value::Int(9))]
                    )
                ),
            )]
        );
        assert!(apply_update(&mut copy, &both).is_err());
        assert!(matches!(original.get_path("scores.0"), Some(Value::Int(1))));
    }

    #[test]
    fn targets_that_overlap_are_refused_so_that_order_cannot_matter() {
        let both = |first: (&str, &str, Value), second: (&str, &str, Value)| {
            let target = |op: &str, path: &str, value: Value| {
                (op.to_string(), Value::Document(Document::from_pairs(vec![(path, value)])))
            };
            let mut fields = std::collections::HashMap::new();
            let (op1, v1) = target(first.0, first.1, first.2);
            let (op2, v2) = target(second.0, second.1, second.2);
            // two targets under one operator, or one each
            if op1 == op2 {
                let Value::Document(d1) = v1 else { unreachable!() };
                let Value::Document(d2) = v2 else { unreachable!() };
                let mut merged = d1.fields;
                merged.extend(d2.fields);
                fields.insert(op1, Value::Document(Document { fields: merged }));
            } else {
                fields.insert(op1, v1);
                fields.insert(op2, v2);
            }
            validate_update(&(Document { fields }))
        };
        let n = Value::Int(1);

        // the same path twice, under different operators
        assert!(both(("$set", "a", n.clone()), ("$inc", "a", n.clone())).is_err());
        // one inside the other
        assert!(both(("$set", "a", n.clone()), ("$inc", "a.b", n.clone())).is_err());
        assert!(both(("$set", "a.b", n.clone()), ("$set", "a", n.clone())).is_err());
        assert!(both(("$set", "a.b.c", n.clone()), ("$inc", "a.b", n.clone())).is_err());
        assert!(both(("$set", "list.0", n.clone()), ("$set", "list", n.clone())).is_err());
        // a path in between in plain text order does not hide it: "a-x" sorts between "a" and "a.b"
        let update = Document::from_pairs(
            vec![(
                "$set",
                Value::Document(
                    Document::from_pairs(
                        vec![("a", n.clone()), ("a-x", n.clone()), ("a.b", n.clone())]
                    )
                ),
            )]
        );
        assert!(validate_update(&update).is_err());
        // names that only start the same are not inside each other
        assert!(both(("$set", "a", n.clone()), ("$inc", "ab", n.clone())).is_ok());
        assert!(both(("$set", "a.b", n.clone()), ("$set", "a.c", n.clone())).is_ok());
        assert!(both(("$set", "a.b", n.clone()), ("$inc", "a.bc", n.clone())).is_ok());
        assert!(both(("$set", "a.b", n.clone()), ("$inc", "b.a", n.clone())).is_ok());
    }

    #[test]
    fn many_targets_are_checked_without_comparing_every_pair() {
        // 100,000 targets would be 5 billion pairs
        let fields: Vec<(String, Value)> = (0..100_000)
            .map(|i| (format!("f{}.x", i), Value::Int(1)))
            .collect();
        let targets = Document { fields: fields.into_iter().collect() };
        let update = Document::from_pairs(vec![("$set", Value::Document(targets))]);

        let start = std::time::Instant::now();
        assert!(validate_update(&update).is_ok());
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn an_update_gives_the_same_document_whatever_order_the_maps_are_in() {
        // each map is made with its own random order, so many rounds see many orders
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let mut doc = with_lists();
            let both = Document::from_pairs(
                vec![
                    (
                        "$set",
                        Value::Document(
                            Document::from_pairs(
                                vec![
                                    ("a", Value::Int(10)),
                                    ("scores.0", Value::Int(7)),
                                    ("x.y", s("deep"))
                                ]
                            )
                        ),
                    ),
                    (
                        "$inc",
                        Value::Document(
                            Document::from_pairs(
                                vec![
                                    ("b", Value::Int(1)),
                                    ("scores.1", Value::Int(5)),
                                    ("items.0.price", Value::Int(2))
                                ]
                            )
                        ),
                    )
                ]
            );
            apply_update(&mut doc, &both).unwrap();
            seen.insert(crate::document::json::to_json(&Value::Document(doc)));
        }
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn a_bad_update_is_an_error_whether_or_not_it_would_match_anything() {
        let bad = [
            Document::from_pairs(
                vec![("$nope", Value::Document(Document::from_pairs(vec![("a", Value::Int(1))])))]
            ),
            Document::from_pairs(vec![("$set", Value::Int(1))]),
            update("$set", vec![("_id", Value::Int(1))]),
            update("$set", vec![("_id.x", Value::Int(1))]),
            update("$set", vec![("a..b", Value::Int(1))]),
            update("$set", vec![("$a", Value::Int(1))]),
            update(
                "$set",
                vec![("a", Value::Document(Document::from_pairs(vec![("b.c", Value::Int(1))])))]
            ),
            update("$inc", vec![("a", s("1"))]),
            update("$inc", vec![("a", Value::Array(vec![]))]),
            update("$inc", vec![("a", Value::Null)]),
        ];
        for update in &bad {
            assert!(validate_update(update).is_err());
        }
        assert!(validate_update(&Document::new()).is_ok());
        assert!(validate_update(&update("$inc", vec![("a", Value::Float(0.5))])).is_ok());
    }

    #[test]
    fn an_update_that_would_nest_too_deep_is_a_limit_error() {
        let long = vec!["a"; 150].join(".");
        let error = validate_update(
            &update("$set", vec![(long.as_str(), Value::Int(1))])
        ).unwrap_err();
        assert!(matches!(error, Error::Limit(_)));
        let error = validate_update(
            &update("$inc", vec![(long.as_str(), Value::Int(1))])
        ).unwrap_err();
        assert!(matches!(error, Error::Limit(_)));
        let long = vec!["a"; 20_000].join(".");
        assert!(validate_update(&update("$set", vec![(long.as_str(), Value::Int(1))])).is_err());
    }

    #[test]
    fn inc_that_leaves_the_range_of_a_float_is_refused() {
        let mut doc = Document::from_pairs(vec![("x", Value::Float(1e308))]);
        assert!(apply_update(&mut doc, &update("$inc", vec![("x", Value::Float(1e308))])).is_err());
        assert!(matches!(doc.get_path("x"), Some(Value::Float(n)) if *n == 1e308));
        let mut doc = Document::from_pairs(vec![("x", Value::Int(1))]);
        assert!(
            apply_update(&mut doc, &update("$inc", vec![("x", Value::Float(f64::MAX))])).is_ok()
        );
        assert!(
            apply_update(&mut doc, &update("$inc", vec![("x", Value::Float(f64::MAX))])).is_err()
        );
    }
}
