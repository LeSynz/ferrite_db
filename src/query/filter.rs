use std::cmp::Ordering;
use std::sync::Arc;

use regex::Regex;

use super::pattern;
use crate::document::document::Document;
use crate::document::value::{ RegexValue, Value };
use crate::error::Error;

pub struct Filter<'a> {
    clauses: Vec<Clause<'a>>,
}

enum Clause<'a> {
    And(Vec<Filter<'a>>),
    Or(Vec<Filter<'a>>),
    Nor(Vec<Filter<'a>>),
    Field(&'a str, Condition<'a>),
}

enum Condition<'a> {
    Equals(&'a Value),
    Ops(Vec<Op<'a>>),
}

#[derive(Clone, Copy)]
enum Cmp {
    Gt,
    Gte,
    Lt,
    Lte,
}

enum Op<'a> {
    Eq(&'a Value),
    Cmp(Cmp, &'a Value),
    Ne(&'a Value),
    In(Vec<Item<'a>>),
    Nin(Vec<Item<'a>>),
    Exists(bool),
    Not(Vec<Op<'a>>),
    Mod(i64, i64),
    Type(Vec<Kind>),
    // a string that matches, or a stored regex that is the same one
    Regex(Arc<Regex>, Value),
    All(&'a [Value]),
    Size(usize),
    ElemMatch(Element<'a>),
}

enum Item<'a> {
    Value(&'a Value),
    Pattern(Arc<Regex>),
}

#[derive(Clone, Copy)]
enum Kind {
    Null,
    Bool,
    Int,
    Double,
    Decimal,
    Number,
    String,
    ObjectId,
    Date,
    Regex,
    Array,
    Object,
}

pub struct Element<'a>(Test<'a>);

enum Test<'a> {
    Equals(&'a Value),
    Ops(Vec<Op<'a>>),
    Filter(Filter<'a>),
}

impl<'a> Filter<'a> {
    pub fn compile(filter: &'a Document) -> Result<Filter<'a>, Error> {
        let mut clauses = Vec::with_capacity(filter.fields.len());
        for (key, condition) in &filter.fields {
            let clause = match key {
                "$and" => Clause::And(sub_filters(key, condition)?),
                "$or" => Clause::Or(sub_filters(key, condition)?),
                "$nor" => Clause::Nor(sub_filters(key, condition)?),
                name if name.starts_with('$') => {
                    return Err(Error::invalid(format!("unknown operator {}", name)));
                }
                name => Clause::Field(name, Condition::compile(condition)?),
            };
            clauses.push(clause);
        }
        Ok(Filter { clauses })
    }

    pub fn on(path: &'a str, condition: &'a Value) -> Result<Filter<'a>, Error> {
        Ok(Filter { clauses: vec![Clause::Field(path, Condition::compile(condition)?)] })
    }

    pub fn matches(&self, doc: &Document) -> bool {
        self.clauses.iter().all(|clause| clause.holds(doc))
    }
}

impl Clause<'_> {
    fn holds(&self, doc: &Document) -> bool {
        match self {
            Clause::And(subs) => subs.iter().all(|sub| sub.matches(doc)),
            Clause::Or(subs) => subs.iter().any(|sub| sub.matches(doc)),
            Clause::Nor(subs) => !subs.iter().any(|sub| sub.matches(doc)),
            Clause::Field(path, condition) => {
                doc.with_values(path, |values| condition.holds(values))
            }
        }
    }
}

impl<'a> Condition<'a> {
    fn compile(condition: &'a Value) -> Result<Condition<'a>, Error> {
        match condition {
            Value::Document(ops) if is_ops(ops)? => Ok(Condition::Ops(compile_ops(ops)?)),
            Value::Regex(re) => Ok(Condition::Ops(vec![regex_op(re, condition)?])),
            _ => Ok(Condition::Equals(condition)),
        }
    }

    fn holds(&self, values: &[&Value]) -> bool {
        match self {
            Condition::Equals(wanted) => equal_to(values, true, wanted),
            Condition::Ops(ops) => all_ops(values, ops, true),
        }
    }
}

impl<'a> Element<'a> {
    pub fn pulled(condition: &'a Value) -> Result<Element<'a>, Error> {
        match condition {
            Value::Document(doc) => Element::elem_match(doc),
            _ => Ok(Element(Test::Equals(condition))),
        }
    }

    pub fn by_value(condition: &'a Value) -> Result<Element<'a>, Error> {
        match condition {
            Value::Document(ops) if is_ops(ops)? => Ok(Element(Test::Ops(compile_ops(ops)?))),
            Value::Regex(re) => Ok(Element(Test::Ops(vec![regex_op(re, condition)?]))),
            _ => Ok(Element(Test::Equals(condition))),
        }
    }

    pub fn elem_match(cond: &'a Document) -> Result<Element<'a>, Error> {
        if is_operator_doc(cond) && !cond.fields.keys().any(is_logical) {
            Ok(Element(Test::Ops(compile_ops(cond)?)))
        } else {
            Ok(Element(Test::Filter(Filter::compile(cond)?)))
        }
    }

    pub fn holds(&self, item: &Value) -> bool {
        match &self.0 {
            Test::Equals(wanted) => item.equals(wanted),
            Test::Ops(ops) => all_ops(&[item], ops, false),
            Test::Filter(filter) => matches!(item, Value::Document(doc) if filter.matches(doc)),
        }
    }
}

#[cfg(test)]
pub fn matches(doc: &Document, filter: &Document) -> Result<bool, Error> {
    Ok(Filter::compile(filter)?.matches(doc))
}

// checked without a document, so a bad filter errors even when an index rules it out
pub fn validate(filter: &Document) -> Result<(), Error> {
    Filter::compile(filter).map(|_| ())
}

pub fn validate_condition(condition: &Value) -> Result<(), Error> {
    Element::pulled(condition).map(|_| ())
}

pub fn is_operator_doc(doc: &Document) -> bool {
    !doc.fields.is_empty() && doc.fields.keys().all(|key| key.starts_with('$'))
}

fn is_logical(key: &str) -> bool {
    matches!(key, "$and" | "$or" | "$nor")
}

fn is_ops(doc: &Document) -> Result<bool, Error> {
    if is_operator_doc(doc) {
        return Ok(true);
    }
    if doc.fields.keys().any(|key| key.starts_with('$')) {
        return Err(Error::invalid("a condition can't have operators and field names together"));
    }
    Ok(false)
}

fn sub_filters<'a>(op: &str, condition: &'a Value) -> Result<Vec<Filter<'a>>, Error> {
    let Value::Array(items) = condition else {
        return Err(Error::invalid(format!("{} needs an array", op)));
    };
    // MongoDB refuses these as well, and what an empty one should mean is not clear
    if items.is_empty() {
        return Err(Error::invalid(format!("{} needs at least one filter", op)));
    }

    items
        .iter()
        .map(|item| {
            match item {
                Value::Document(doc) => Filter::compile(doc),
                _ => Err(Error::invalid(format!("{} items must be documents", op))),
            }
        })
        .collect()
}

fn compile_ops(ops: &Document) -> Result<Vec<Op<'_>>, Error> {
    let mut out = Vec::with_capacity(ops.fields.len());
    for (name, arg) in &ops.fields {
        let op = match (name, arg) {
            ("$eq", _) => Op::Eq(arg),
            ("$gt", _) => Op::Cmp(Cmp::Gt, arg),
            ("$gte", _) => Op::Cmp(Cmp::Gte, arg),
            ("$lt", _) => Op::Cmp(Cmp::Lt, arg),
            ("$lte", _) => Op::Cmp(Cmp::Lte, arg),
            ("$ne", _) => Op::Ne(arg),
            ("$in", Value::Array(items)) => Op::In(compile_items(items)?),
            ("$nin", Value::Array(items)) => Op::Nin(compile_items(items)?),
            ("$all", Value::Array(items)) => Op::All(items),
            ("$in" | "$nin" | "$all", _) => {
                return Err(Error::invalid(format!("{} needs an array", name)));
            }
            ("$exists", Value::Bool(wanted)) => Op::Exists(*wanted),
            ("$exists", _) => {
                return Err(Error::invalid("$exists needs true or false"));
            }
            ("$not", Value::Document(inner)) if is_operator_doc(inner) => {
                Op::Not(compile_ops(inner)?)
            }
            ("$not", _) => {
                return Err(Error::invalid("$not needs a document of operators"));
            }
            ("$mod", _) => {
                let (divisor, remainder) = mod_args(arg)?;
                Op::Mod(divisor, remainder)
            }
            ("$type", names) => Op::Type(type_kinds(names)?),
            ("$regex", Value::String(pattern)) => {
                let options = regex_options(ops)?;
                Op::Regex(pattern::compile(pattern, options)?, pattern::stored(pattern, options)?)
            }
            ("$regex", _) => {
                return Err(Error::invalid("$regex needs a string"));
            }
            ("$options", _) => {
                if !ops.fields.contains_key("$regex") {
                    return Err(Error::invalid("$options is for $regex"));
                }
                regex_options(ops)?;
                continue;
            }
            ("$size", Value::Int(n)) if *n >= 0 => Op::Size(*n as usize),
            ("$size", _) => {
                return Err(Error::invalid("$size needs a whole number, 0 or more"));
            }
            ("$elemMatch", Value::Document(cond)) => Op::ElemMatch(Element::elem_match(cond)?),
            ("$elemMatch", _) => {
                return Err(Error::invalid("$elemMatch needs a document"));
            }
            _ => {
                return Err(Error::invalid(format!("unknown operator {}", name)));
            }
        };
        out.push(op);
    }
    Ok(out)
}

// a regex as the value to look for is a pattern for strings, as in MongoDB
fn regex_op(re: &RegexValue, value: &Value) -> Result<Op<'static>, Error> {
    Ok(Op::Regex(pattern::compile(&re.pattern, &re.options)?, value.clone()))
}

fn compile_items(items: &[Value]) -> Result<Vec<Item<'_>>, Error> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(match regex_item(item)? {
            Some(pattern) => Item::Pattern(pattern),
            None => Item::Value(item),
        });
    }
    Ok(out)
}

fn regex_item(item: &Value) -> Result<Option<Arc<Regex>>, Error> {
    let Value::Document(doc) = item else {
        return Ok(None);
    };
    let Some(Value::String(pattern)) = doc.fields.get("$regex") else {
        return Ok(None);
    };
    if doc.fields.keys().any(|key| key != "$regex" && key != "$options") {
        return Ok(None);
    }
    pattern::compile(pattern, regex_options(doc)?).map(Some)
}

fn regex_options(ops: &Document) -> Result<&str, Error> {
    match ops.fields.get("$options") {
        None => Ok(""),
        Some(Value::String(options)) => {
            pattern::check_options(options)?;
            Ok(options)
        }
        Some(_) => Err(Error::invalid("$options needs a string")),
    }
}

// a fraction is cut off, as in MongoDB
fn mod_args(arg: &Value) -> Result<(i64, i64), Error> {
    let bad = || Error::invalid("$mod needs [divisor, remainder], numbers, divisor not 0");
    let Value::Array(pair) = arg else {
        return Err(bad());
    };
    match pair.as_slice() {
        [divisor, remainder] =>
            match (whole_part(divisor), whole_part(remainder)) {
                (Some(divisor), Some(remainder)) if divisor != 0 => Ok((divisor, remainder)),
                _ => Err(bad()),
            }
        _ => Err(bad()),
    }
}

fn whole_part(value: &Value) -> Option<i64> {
    match value {
        Value::Int(n) => Some(*n),
        Value::Float(n) if n.abs() < 9.2e18 => Some(*n as i64),
        _ => None,
    }
}

const TYPE_NAMES: [&str; 13] = [
    "null",
    "bool",
    "int",
    "long",
    "double",
    "decimal",
    "number",
    "string",
    "objectId",
    "date",
    "regex",
    "array",
    "object",
];

fn type_kinds(arg: &Value) -> Result<Vec<Kind>, Error> {
    match arg {
        Value::Array(names) if !names.is_empty() => names.iter().map(type_kind).collect(),
        other => Ok(vec![type_kind(other)?]),
    }
}

fn type_kind(value: &Value) -> Result<Kind, Error> {
    let kind = match value {
        Value::String(name) =>
            match name.as_str() {
                "null" => Some(Kind::Null),
                "bool" => Some(Kind::Bool),
                "int" | "long" => Some(Kind::Int),
                "double" => Some(Kind::Double),
                "decimal" => Some(Kind::Decimal),
                "number" => Some(Kind::Number),
                "string" => Some(Kind::String),
                "objectId" => Some(Kind::ObjectId),
                "date" => Some(Kind::Date),
                "regex" => Some(Kind::Regex),
                "array" => Some(Kind::Array),
                "object" => Some(Kind::Object),
                _ => None,
            }
        Value::Int(1) => Some(Kind::Double),
        Value::Int(2) => Some(Kind::String),
        Value::Int(3) => Some(Kind::Object),
        Value::Int(4) => Some(Kind::Array),
        Value::Int(7) => Some(Kind::ObjectId),
        Value::Int(8) => Some(Kind::Bool),
        Value::Int(9) => Some(Kind::Date),
        Value::Int(10) => Some(Kind::Null),
        Value::Int(11) => Some(Kind::Regex),
        Value::Int(16 | 18) => Some(Kind::Int),
        Value::Int(19) => Some(Kind::Decimal),
        _ => None,
    };
    kind.ok_or_else(||
        Error::invalid(
            format!(
                "$type needs one of {}, or a type number, or a list of them",
                TYPE_NAMES.join(", ")
            )
        )
    )
}

impl Kind {
    fn is(self, value: &Value) -> bool {
        match (self, value) {
            (Kind::Null, Value::Null) | (Kind::Bool, Value::Bool(_)) | (Kind::Int, Value::Int(_)) =>
                true,
            (Kind::Double, Value::Float(_)) | (Kind::String, Value::String(_)) => true,
            (Kind::Number, Value::Int(_) | Value::Float(_)) => true,
            (Kind::ObjectId, Value::ObjectId(_)) | (Kind::Array, Value::Array(_)) => true,
            (Kind::Date, Value::Date(_)) | (Kind::Object, Value::Document(_)) => true,
            (Kind::Regex, Value::Regex(_)) => true,
            _ => false,
        }
    }
}

impl Cmp {
    fn holds(self, order: Ordering) -> bool {
        match self {
            Cmp::Gt => order == Ordering::Greater,
            Cmp::Gte => order != Ordering::Less,
            Cmp::Lt => order == Ordering::Less,
            Cmp::Lte => order != Ordering::Greater,
        }
    }

    // $gte and $lte also take equal values that have no order, like two nulls
    fn test(self, value: &Value, arg: &Value) -> bool {
        let or_equal = matches!(self, Cmp::Gte | Cmp::Lte);
        ordering(value, arg).is_some_and(|order| self.holds(order)) ||
            (or_equal && value.equals(arg))
    }
}

fn ordering(value: &Value, arg: &Value) -> Option<Ordering> {
    match (value, arg) {
        (Value::Array(_), Value::Array(_)) | (Value::Document(_), Value::Document(_)) => {
            Some(value.sort_cmp(arg))
        }
        _ => value.compare(arg),
    }
}

impl Item<'_> {
    fn matches(&self, value: &Value) -> bool {
        match self {
            Item::Value(item) => value.equals(item),
            Item::Pattern(re) => matches!(value, Value::String(text) if re.is_match(text)),
        }
    }
}

fn all_ops(values: &[&Value], ops: &[Op], expand: bool) -> bool {
    ops.iter().all(|op| op.holds(values, expand))
}

impl Op<'_> {
    fn holds(&self, values: &[&Value], expand: bool) -> bool {
        match self {
            Op::Eq(wanted) => equal_to(values, expand, wanted),
            Op::Cmp(cmp, arg) => any_value(values, expand, |value| cmp.test(value, arg)),
            Op::Ne(arg) => !equal_to(values, expand, arg),
            Op::In(items) => in_list(values, expand, items),
            Op::Nin(items) => !in_list(values, expand, items),
            Op::Exists(wanted) => values.is_empty() != *wanted,
            Op::Not(ops) => !all_ops(values, ops, expand),
            Op::Mod(divisor, remainder) => {
                any_value(values, expand, |value| {
                    whole_part(value).is_some_and(
                        |n| n.checked_rem(*divisor).unwrap_or(0) == *remainder
                    )
                })
            }
            Op::Type(kinds) => {
                any_value(values, expand, |value| kinds.iter().any(|kind| kind.is(value)))
            }
            Op::Regex(re, same) => {
                any_value(values, expand, |value| {
                    match value {
                        Value::String(text) => re.is_match(text),
                        other => other == same,
                    }
                })
            }
            // an empty list matches nothing, as in MongoDB
            Op::All(items) => {
                !items.is_empty() &&
                    items.iter().all(|item| any_value(values, expand, |value| value.equals(item)))
            }
            Op::Size(n) => {
                values.iter().any(|value| matches!(value, Value::Array(items) if items.len() == *n))
            }
            Op::ElemMatch(element) => elem_match(values, element),
        }
    }
}

// a missing field equals null, as in MongoDB
fn equal_to(values: &[&Value], expand: bool, wanted: &Value) -> bool {
    if values.is_empty() {
        return matches!(wanted, Value::Null);
    }
    any_value(values, expand, |value| value.equals(wanted))
}

fn in_list(values: &[&Value], expand: bool, items: &[Item]) -> bool {
    if values.is_empty() {
        return items.iter().any(|item| matches!(item, Item::Value(Value::Null)));
    }
    any_value(values, expand, |value| items.iter().any(|item| item.matches(value)))
}

// `expanded(values).any(test)`, without the iterator for the usual single plain value
fn any_value(values: &[&Value], expand: bool, test: impl Fn(&Value) -> bool) -> bool {
    match values {
        [] => false,
        [one] if !matches!(one, Value::Array(_)) => test(one),
        _ if !expand => values.iter().any(|value| test(value)),
        _ => expanded(values).any(test),
    }
}

fn expanded<'a>(values: &'a [&'a Value]) -> impl Iterator<Item = &'a Value> {
    values.iter().flat_map(|value| {
        let elements: &[Value] = match *value {
            Value::Array(items) => items,
            _ => &[],
        };
        std::iter::once(*value).chain(elements)
    })
}

fn elem_match(values: &[&Value], element: &Element) -> bool {
    values
        .iter()
        .any(|value| {
            matches!(value, Value::Array(items) if items.iter().any(|item| element.holds(item)))
        })
}

const BY_ARRAY: [&str; 6] = ["$ne", "$nin", "$not", "$size", "$all", "$exists"];

fn reject_array_operators(condition: &Value) -> Result<(), Error> {
    if let Value::Document(ops) = condition {
        if let Some(op) = ops.fields.keys().find(|key| BY_ARRAY.contains(key)) {
            return Err(
                Error::invalid(
                    format!("the positional $ can't follow a condition with {}, it is about the whole array", op)
                )
            );
        }
    }
    Ok(())
}

// the first element that meets the array condition is the one positional `$` means
pub fn first_element(items: &[Value], condition: &Value) -> Result<Option<usize>, Error> {
    reject_array_operators(condition)?;
    let element = match condition {
        Value::Document(ops) if is_operator_doc(ops) =>
            match ops.fields.get("$elemMatch") {
                Some(Value::Document(inner)) => Element::elem_match(inner)?,
                _ => Element::by_value(condition)?,
            }
        _ => Element::by_value(condition)?,
    };
    Ok(items.iter().position(|item| element.holds(item)))
}

pub fn first_element_with(
    items: &[Value],
    field: &str,
    condition: &Value
) -> Result<Option<usize>, Error> {
    reject_array_operators(condition)?;
    let filter = Filter::on(field, condition)?;
    Ok(
        items
            .iter()
            .position(|item| { matches!(item, Value::Document(doc) if filter.matches(doc)) })
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::object_id::ObjectId;

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn op(name: &str, value: Value) -> Value {
        Value::Document(Document::from_pairs(vec![(name, value)]))
    }

    fn person() -> Document {
        Document::from_pairs(vec![("name", s("Dylan")), ("age", Value::Int(25))])
    }

    fn check(filter: Vec<(&str, Value)>) -> bool {
        matches(&person(), &Document::from_pairs(filter)).unwrap()
    }

    #[test]
    fn empty_filter_matches_everything() {
        assert!(check(vec![]));
    }

    #[test]
    fn equality() {
        assert!(check(vec![("name", s("Dylan"))]));
        assert!(!check(vec![("name", s("Sam"))]));
        assert!(check(vec![("name", s("Dylan")), ("age", Value::Int(25))]));
        assert!(!check(vec![("name", s("Dylan")), ("age", Value::Int(26))]));
    }

    #[test]
    fn a_missing_field_only_matches_as_null() {
        assert!(!check(vec![("height", Value::Int(180))]));
        assert!(!check(vec![("height", op("$gt", Value::Int(1)))]));
        assert!(!check(vec![("height", op("$in", Value::Array(vec![Value::Int(1)])))]));

        assert!(check(vec![("height", Value::Null)]));
        assert!(check(vec![("height", op("$eq", Value::Null))]));
        assert!(check(vec![("height", op("$in", Value::Array(vec![Value::Int(1), Value::Null])))]));
        assert!(!check(vec![("height", op("$ne", Value::Null))]));
        assert!(!check(vec![("height", op("$nin", Value::Array(vec![Value::Null])))]));
        assert!(check(vec![("height", op("$nin", Value::Array(vec![Value::Int(1)])))]));
        assert!(check(vec![("height", op("$exists", Value::Bool(false)))]));
        assert!(!check(vec![("height", op("$exists", Value::Bool(true)))]));
        assert!(!check(vec![("age", Value::Null)]));
        assert!(check(vec![("age", op("$ne", Value::Null))]));
        assert!(check(vec![("name.first", Value::Null)]));
        let doc = json(r#"{"items":[{"a":1},{"b":2}]}"#);
        assert!(matches(&doc, &json(r#"{"items.c":null}"#)).unwrap());
        assert!(!matches(&doc, &json(r#"{"items.c":{"$ne":null}}"#)).unwrap());
    }

    #[test]
    fn int_and_float_compare_as_numbers() {
        assert!(check(vec![("age", Value::Float(25.0))]));
        assert!(check(vec![("age", op("$gt", Value::Float(24.5)))]));
    }

    #[test]
    fn comparison_operators() {
        assert!(check(vec![("age", op("$gt", Value::Int(18)))]));
        assert!(!check(vec![("age", op("$gt", Value::Int(25)))]));
        assert!(check(vec![("age", op("$gte", Value::Int(25)))]));
        assert!(check(vec![("age", op("$lt", Value::Int(30)))]));
        assert!(!check(vec![("age", op("$lt", Value::Int(25)))]));
        assert!(check(vec![("age", op("$lte", Value::Int(25)))]));
        assert!(!check(vec![("age", op("$lte", Value::Int(24)))]));
    }

    #[test]
    fn several_operators_on_one_field_must_all_hold() {
        let range = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(18)), ("$lt", Value::Int(30))])
        );
        assert!(check(vec![("age", range)]));

        let too_narrow = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(18)), ("$lt", Value::Int(20))])
        );
        assert!(!check(vec![("age", too_narrow)]));
    }

    #[test]
    fn comparing_a_string_with_a_number_does_not_match() {
        assert!(!check(vec![("name", op("$gt", Value::Int(1)))]));
    }

    #[test]
    fn in_and_ne() {
        let ages = Value::Array(vec![Value::Int(20), Value::Int(25)]);
        assert!(check(vec![("age", op("$in", ages))]));

        let other_ages = Value::Array(vec![Value::Int(20), Value::Int(30)]);
        assert!(!check(vec![("age", op("$in", other_ages))]));

        assert!(check(vec![("name", op("$ne", s("Sam")))]));
        assert!(!check(vec![("name", op("$ne", s("Dylan")))]));
        assert!(check(vec![("height", op("$ne", Value::Int(1)))]));
    }

    #[test]
    fn and_or() {
        let young = Value::Document(Document::from_pairs(vec![("age", op("$lt", Value::Int(18)))]));
        let dylan = Value::Document(Document::from_pairs(vec![("name", s("Dylan"))]));
        let adult = Value::Document(
            Document::from_pairs(vec![("age", op("$gte", Value::Int(18)))])
        );

        assert!(check(vec![("$or", Value::Array(vec![young.clone(), dylan.clone()]))]));
        assert!(!check(vec![("$and", Value::Array(vec![young, dylan.clone()]))]));
        assert!(check(vec![("$and", Value::Array(vec![adult, dylan]))]));
    }

    #[test]
    fn bad_filters_are_errors() {
        let doc = person();

        let unknown = Document::from_pairs(vec![("age", op("$nope", Value::Int(1)))]);
        assert!(matches(&doc, &unknown).is_err());

        let top_level = Document::from_pairs(vec![("$nope", Value::Int(1))]);
        assert!(matches(&doc, &top_level).is_err());

        let not_array = Document::from_pairs(vec![("$and", Value::Int(1))]);
        assert!(matches(&doc, &not_array).is_err());

        let not_docs = Document::from_pairs(vec![("$or", Value::Array(vec![Value::Int(1)]))]);
        assert!(matches(&doc, &not_docs).is_err());

        let in_not_array = Document::from_pairs(vec![("age", op("$in", Value::Int(1)))]);
        assert!(matches(&doc, &in_not_array).is_err());
    }

    #[test]
    fn validate_accepts_good_filters_and_rejects_bad_ones() {
        let nested = Value::Array(
            vec![Value::Document(Document::from_pairs(vec![("age", op("$gt", Value::Int(1)))]))]
        );
        let good = Document::from_pairs(
            vec![("name", s("Dylan")), ("age", op("$in", Value::Array(vec![]))), ("$and", nested)]
        );
        assert!(validate(&good).is_ok());
        assert!(validate(&Document::new()).is_ok());

        let bad_nested = Value::Array(
            vec![Value::Document(Document::from_pairs(vec![("age", op("$nope", Value::Int(1)))]))]
        );
        let bad = [
            Document::from_pairs(vec![("$nope", Value::Int(1))]),
            Document::from_pairs(vec![("age", op("$nope", Value::Int(1)))]),
            Document::from_pairs(vec![("age", op("$in", Value::Int(1)))]),
            Document::from_pairs(vec![("$and", Value::Int(1))]),
            Document::from_pairs(vec![("$or", Value::Array(vec![Value::Int(1)]))]),
            Document::from_pairs(vec![("$or", bad_nested)]),
        ];
        for filter in &bad {
            assert!(validate(filter).is_err());
        }
    }

    fn address(city: &str, zip: i64) -> Value {
        let city = Document::from_pairs(vec![("name", s(city)), ("zip", Value::Int(zip))]);
        Value::Document(Document::from_pairs(vec![("city", Value::Document(city))]))
    }

    fn with_address() -> Document {
        Document::from_pairs(vec![("name", s("Dylan")), ("address", address("Leeds", 10))])
    }

    fn found(doc: &Document, filter: Vec<(&str, Value)>) -> bool {
        matches(doc, &Document::from_pairs(filter)).unwrap()
    }

    #[test]
    fn paths_in_filters() {
        let doc = with_address();
        assert!(found(&doc, vec![("address.city.name", s("Leeds"))]));
        assert!(!found(&doc, vec![("address.city.name", s("York"))]));
        assert!(found(&doc, vec![("address.city.zip", op("$gt", Value::Int(5)))]));
        assert!(!found(&doc, vec![("address.city.zip", op("$gt", Value::Int(10)))]));
        assert!(
            found(&doc, vec![("address.city.zip", op("$in", Value::Array(vec![Value::Int(10)])))])
        );
        assert!(found(&doc, vec![("address.city.name", op("$ne", s("York")))]));
        assert!(found(&doc, vec![("name", s("Dylan")), ("address.city.zip", Value::Int(10))]));
        assert!(!found(&doc, vec![("name", s("Sam")), ("address.city.zip", Value::Int(10))]));
    }

    #[test]
    fn a_path_that_leads_nowhere_never_matches() {
        let doc = with_address();
        assert!(!found(&doc, vec![("address.country", s("UK"))]));
        assert!(!found(&doc, vec![("name.first", s("Dylan"))]));
        assert!(!found(&doc, vec![("address.city.name.x", s("Leeds"))]));
        assert!(!found(&doc, vec![("address.country", op("$gt", Value::Int(0)))]));
        assert!(found(&doc, vec![("address.country", op("$ne", s("UK")))]));
    }

    #[test]
    fn a_whole_document_still_matches_as_a_value() {
        let doc = with_address();
        assert!(found(&doc, vec![("address", address("Leeds", 10))]));
        assert!(!found(&doc, vec![("address", address("Leeds", 11))]));
    }

    #[test]
    fn paths_inside_and_or() {
        let doc = with_address();
        let leeds = Value::Document(Document::from_pairs(vec![("address.city.name", s("Leeds"))]));
        let york = Value::Document(Document::from_pairs(vec![("address.city.name", s("York"))]));
        assert!(found(&doc, vec![("$or", Value::Array(vec![york.clone(), leeds.clone()]))]));
        assert!(!found(&doc, vec![("$and", Value::Array(vec![york, leeds]))]));
    }

    fn list(items: Vec<Value>) -> Value {
        Value::Array(items)
    }

    fn ints(numbers: &[i64]) -> Value {
        list(
            numbers
                .iter()
                .map(|n| Value::Int(*n))
                .collect()
        )
    }

    fn with_lists() -> Document {
        let item = |name: &str, price: i64, qty: i64| {
            Value::Document(
                Document::from_pairs(
                    vec![("name", s(name)), ("price", Value::Int(price)), ("qty", Value::Int(qty))]
                )
            )
        };
        Document::from_pairs(
            vec![
                ("tags", list(vec![s("red"), s("blue")])),
                ("scores", ints(&[1, 9])),
                ("items", list(vec![item("a", 5, 1), item("b", 20, 3)])),
                ("grid", list(vec![ints(&[1, 2]), ints(&[3])])),
                ("empty", list(vec![])),
                ("one", s("red"))
            ]
        )
    }

    fn lists(filter: Vec<(&str, Value)>) -> bool {
        matches(&with_lists(), &Document::from_pairs(filter)).unwrap()
    }

    #[test]
    fn a_value_finds_the_arrays_that_have_it() {
        assert!(lists(vec![("tags", s("red"))]));
        assert!(lists(vec![("tags", s("blue"))]));
        assert!(!lists(vec![("tags", s("green"))]));
        assert!(lists(vec![("scores", Value::Float(9.0))]));
        assert!(!lists(vec![("scores", Value::Int(5))]));
        assert!(!lists(vec![("empty", Value::Int(1))]));
        assert!(lists(vec![("one", s("red"))]));
    }

    #[test]
    fn a_whole_array_or_an_element_that_is_an_array_matches_by_equality() {
        assert!(lists(vec![("tags", list(vec![s("red"), s("blue")]))]));
        assert!(!lists(vec![("tags", list(vec![s("blue"), s("red")]))]));
        assert!(!lists(vec![("tags", list(vec![s("red")]))]));
        assert!(lists(vec![("empty", list(vec![]))]));
        assert!(lists(vec![("grid", ints(&[1, 2]))]));
        assert!(!lists(vec![("grid", Value::Int(1))]));
    }

    #[test]
    fn operators_look_at_every_element() {
        assert!(lists(vec![("scores", op("$gt", Value::Int(5)))]));
        assert!(lists(vec![("scores", op("$lt", Value::Int(5)))]));
        assert!(!lists(vec![("scores", op("$gt", Value::Int(9)))]));
        assert!(lists(vec![("scores", op("$gte", Value::Int(9)))]));
        assert!(!lists(vec![("scores", op("$lt", Value::Int(1)))]));
        assert!(!lists(vec![("empty", op("$gt", Value::Int(0)))]));
        assert!(!lists(vec![("tags", op("$gt", Value::Int(0)))]));
        assert!(lists(vec![("tags", op("$gt", s("g")))]));
    }

    #[test]
    fn two_operators_can_be_met_by_different_elements() {
        let both = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(5)), ("$lt", Value::Int(5))])
        );
        assert!(lists(vec![("scores", both)]));
        let same = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(5)), ("$lt", Value::Int(5))])
        );
        assert!(!lists(vec![("scores", op("$elemMatch", same))]));
        let between = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(5)), ("$lt", Value::Int(10))])
        );
        assert!(lists(vec![("scores", op("$elemMatch", between))]));
    }

    #[test]
    fn in_and_ne_and_all() {
        assert!(lists(vec![("tags", op("$in", list(vec![s("green"), s("blue")])))]));
        assert!(!lists(vec![("tags", op("$in", list(vec![s("green")])))]));
        assert!(lists(vec![("tags", op("$in", list(vec![list(vec![s("red"), s("blue")])])))]));

        assert!(!lists(vec![("tags", op("$ne", s("red")))]));
        assert!(lists(vec![("tags", op("$ne", s("green")))]));
        assert!(lists(vec![("nope", op("$ne", s("red")))]));

        assert!(lists(vec![("tags", op("$all", list(vec![s("blue"), s("red")])))]));
        assert!(!lists(vec![("tags", op("$all", list(vec![s("blue"), s("green")])))]));
        assert!(lists(vec![("one", op("$all", list(vec![s("red")])))]));
        assert!(!lists(vec![("tags", op("$all", list(vec![])))]));
    }

    #[test]
    fn size_counts_an_array() {
        assert!(lists(vec![("tags", op("$size", Value::Int(2)))]));
        assert!(!lists(vec![("tags", op("$size", Value::Int(1)))]));
        assert!(lists(vec![("empty", op("$size", Value::Int(0)))]));
        assert!(!lists(vec![("one", op("$size", Value::Int(1)))]));
        assert!(!lists(vec![("nope", op("$size", Value::Int(0)))]));
        assert!(lists(vec![("grid", op("$size", Value::Int(2)))]));
    }

    #[test]
    fn elem_match_on_documents() {
        let cheap_and_many = Value::Document(
            Document::from_pairs(
                vec![("price", op("$lt", Value::Int(10))), ("qty", op("$gt", Value::Int(2)))]
            )
        );
        assert!(!lists(vec![("items", op("$elemMatch", cheap_and_many))]));

        let cheap = Value::Document(
            Document::from_pairs(vec![("price", op("$lt", Value::Int(10)))])
        );
        assert!(lists(vec![("items", op("$elemMatch", cheap))]));
        let named = Value::Document(
            Document::from_pairs(vec![("name", s("b")), ("qty", Value::Int(3))])
        );
        assert!(lists(vec![("items", op("$elemMatch", named))]));

        assert!(
            lists(
                vec![
                    ("items.price", op("$lt", Value::Int(10))),
                    ("items.qty", op("$gt", Value::Int(2)))
                ]
            )
        );
    }

    #[test]
    fn elem_match_is_for_arrays_only() {
        let any = Value::Document(Document::from_pairs(vec![("$gte", Value::Int(0))]));
        assert!(!lists(vec![("one", op("$elemMatch", any.clone()))]));
        assert!(!lists(vec![("nope", op("$elemMatch", any.clone()))]));
        assert!(!lists(vec![("empty", op("$elemMatch", any))]));
    }

    #[test]
    fn paths_go_through_arrays() {
        assert!(lists(vec![("items.price", Value::Int(5))]));
        assert!(lists(vec![("items.price", Value::Int(20))]));
        assert!(!lists(vec![("items.price", Value::Int(6))]));
        assert!(lists(vec![("items.price", op("$gt", Value::Int(10)))]));
        assert!(lists(vec![("items.name", op("$in", list(vec![s("z"), s("b")])))]));
        assert!(lists(vec![("items.name", op("$ne", s("c")))]));
        assert!(!lists(vec![("items.name", op("$ne", s("a")))]));

        assert!(lists(vec![("scores.0", Value::Int(1))]));
        assert!(!lists(vec![("scores.0", Value::Int(9))]));
        assert!(lists(vec![("scores.1", op("$gt", Value::Int(5)))]));
        assert!(lists(vec![("items.1.name", s("b"))]));
        assert!(!lists(vec![("items.0.name", s("b"))]));
        assert!(!lists(vec![("scores.2", Value::Int(1))]));
        assert!(lists(vec![("grid.0.1", Value::Int(2))]));
    }

    #[test]
    fn the_new_operators_are_checked_for_their_arguments() {
        let good = [
            Document::from_pairs(vec![("a", op("$all", list(vec![])))]),
            Document::from_pairs(vec![("a", op("$size", Value::Int(0)))]),
            Document::from_pairs(vec![("a", op("$elemMatch", op("$gt", Value::Int(1))))]),
            Document::from_pairs(
                vec![(
                    "a",
                    op(
                        "$elemMatch",
                        Value::Document(Document::from_pairs(vec![("b", Value::Int(1))]))
                    ),
                )]
            ),
        ];
        for filter in &good {
            assert!(validate(filter).is_ok());
        }

        let bad = [
            Document::from_pairs(vec![("a", op("$all", Value::Int(1)))]),
            Document::from_pairs(vec![("a", op("$size", Value::Int(-1)))]),
            Document::from_pairs(vec![("a", op("$size", Value::Float(1.0)))]),
            Document::from_pairs(vec![("a", op("$size", s("1")))]),
            Document::from_pairs(vec![("a", op("$elemMatch", Value::Int(1)))]),
            Document::from_pairs(vec![("a", op("$elemMatch", op("$nope", Value::Int(1))))]),
            Document::from_pairs(
                vec![(
                    "a",
                    op(
                        "$elemMatch",
                        Value::Document(
                            Document::from_pairs(vec![("b", op("$nope", Value::Int(1)))])
                        )
                    ),
                )]
            ),
            Document::from_pairs(
                vec![(
                    "a",
                    op(
                        "$elemMatch",
                        Value::Document(Document::from_pairs(vec![("$nope", Value::Int(1))]))
                    ),
                )]
            ),
        ];
        for filter in &bad {
            assert!(validate(filter).is_err());
        }
    }

    #[test]
    fn elem_match_looks_at_elements_not_at_the_ones_inside_them() {
        let nested = Document::from_pairs(vec![("a", list(vec![ints(&[5])]))]);
        let spread = Document::from_pairs(vec![("a", list(vec![ints(&[0, 5])]))]);
        let flat = Document::from_pairs(vec![("a", ints(&[0, 5]))]);
        let wide = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(1)), ("$lt", Value::Int(3))])
        );
        let gt1 = Value::Document(Document::from_pairs(vec![("$gt", Value::Int(1))]));
        let check = |doc: &Document, cond: &Value| {
            matches(
                doc,
                &Document::from_pairs(vec![("a", op("$elemMatch", cond.clone()))])
            ).unwrap()
        };

        assert!(!check(&nested, &gt1));
        assert!(!check(&spread, &wide));
        assert!(!check(&spread, &gt1));
        assert!(!check(&flat, &wide));
        assert!(check(&flat, &gt1));
        assert!(matches(&flat, &Document::from_pairs(vec![("a", wide.clone())])).unwrap());
        assert!(matches(&nested, &Document::from_pairs(vec![("a", gt1.clone())])).is_ok());
    }

    #[test]
    fn gte_and_lte_find_values_that_are_equal_but_have_no_order() {
        let id = ObjectId::new();
        let doc = Document::from_pairs(
            vec![
                ("t", Value::Bool(true)),
                ("n", Value::Null),
                ("id", Value::ObjectId(id)),
                ("d", Value::Document(Document::from_pairs(vec![("x", Value::Int(1))]))),
                ("l", ints(&[1, 2]))
            ]
        );
        let check = |field: &str, operator: &str, value: Value| {
            matches(&doc, &Document::from_pairs(vec![(field, op(operator, value))])).unwrap()
        };

        for operator in ["$gte", "$lte"] {
            assert!(check("t", operator, Value::Bool(true)), "{}", operator);
            assert!(check("n", operator, Value::Null), "{}", operator);
            assert!(check("id", operator, Value::ObjectId(id)), "{}", operator);
            assert!(
                check(
                    "d",
                    operator,
                    Value::Document(Document::from_pairs(vec![("x", Value::Float(1.0))]))
                ),
                "{}",
                operator
            );
            assert!(check("l", operator, ints(&[1, 2])), "{}", operator);
            assert!(!check("t", operator, Value::Null), "{}", operator);
            assert!(!check("n", operator, Value::Bool(true)), "{}", operator);
        }
        assert!(!check("n", "$gt", Value::Null));
        assert!(!check("n", "$lt", Value::Null));
        assert!(check("d", "$gt", Value::Document(Document::new())));
        assert!(!check("d", "$lt", Value::Document(Document::new())));
    }

    #[test]
    fn bools_and_ids_can_be_ranged() {
        let (low, high) = (ObjectId::new(), ObjectId::new());
        let doc = Document::from_pairs(
            vec![("f", Value::Bool(false)), ("id", Value::ObjectId(low))]
        );
        let check = |field: &str, operator: &str, value: Value| {
            matches(&doc, &Document::from_pairs(vec![(field, op(operator, value))])).unwrap()
        };

        assert!(check("f", "$lt", Value::Bool(true)));
        assert!(!check("f", "$gt", Value::Bool(false)));
        assert!(check("f", "$gte", Value::Bool(false)));
        assert!(check("id", "$lt", Value::ObjectId(high)));
        assert!(!check("id", "$gt", Value::ObjectId(high)));
        assert!(check("id", "$lte", Value::ObjectId(low)));
        assert!(!check("id", "$gt", Value::ObjectId(low)));
        assert!(!check("f", "$lt", Value::Int(5)));
    }

    #[test]
    fn and_and_or_need_something_in_them() {
        for name in ["$and", "$or"] {
            let filter = Document::from_pairs(vec![(name, list(vec![]))]);
            assert!(validate(&filter).is_err(), "{}", name);
            assert!(matches(&person(), &filter).is_err(), "{}", name);
        }
        let one = list(vec![Value::Document(Document::from_pairs(vec![("name", s("Dylan"))]))]);
        assert!(validate(&Document::from_pairs(vec![("$and", one)])).is_ok());
    }

    fn json(text: &str) -> Document {
        let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
            panic!("not a document: {}", text)
        };
        doc
    }

    fn hit(doc: &str, filter: &str) -> bool {
        matches(&json(doc), &json(filter)).unwrap()
    }

    #[test]
    fn exists_is_about_the_field_being_there_whatever_it_holds() {
        let doc = r#"{"a":1,"n":null,"x":{"y":2},"items":[{"price":5},{"name":"b"}]}"#;
        assert!(hit(doc, r#"{"a":{"$exists":true}}"#));
        assert!(!hit(doc, r#"{"a":{"$exists":false}}"#));
        assert!(hit(doc, r#"{"b":{"$exists":false}}"#));
        assert!(!hit(doc, r#"{"b":{"$exists":true}}"#));
        assert!(hit(doc, r#"{"n":{"$exists":true}}"#));
        assert!(hit(doc, r#"{"x.y":{"$exists":true}}"#));
        assert!(hit(doc, r#"{"x.z":{"$exists":false}}"#));
        assert!(hit(doc, r#"{"items.price":{"$exists":true}}"#));
        assert!(hit(doc, r#"{"items.0.price":{"$exists":true}}"#));
        assert!(hit(doc, r#"{"items.1.price":{"$exists":false}}"#));
        assert!(hit(doc, r#"{"b":{"$exists":false},"a":{"$exists":true}}"#));
    }

    #[test]
    fn nin_is_not_in_and_includes_documents_without_the_field() {
        let doc = r#"{"a":1,"tags":["x","y"]}"#;
        assert!(hit(doc, r#"{"a":{"$nin":[2,3]}}"#));
        assert!(!hit(doc, r#"{"a":{"$nin":[3,1]}}"#));
        assert!(hit(doc, r#"{"a":{"$nin":[]}}"#));
        assert!(hit(doc, r#"{"b":{"$nin":[1]}}"#));
        assert!(!hit(doc, r#"{"a":{"$nin":[1.0]}}"#));
        assert!(!hit(doc, r#"{"tags":{"$nin":["y","z"]}}"#));
        assert!(hit(doc, r#"{"tags":{"$nin":["z"]}}"#));
    }

    #[test]
    fn not_turns_a_set_of_operators_around() {
        let doc = r#"{"a":10,"tags":[1,9]}"#;
        assert!(hit(doc, r#"{"a":{"$not":{"$gt":50}}}"#));
        assert!(!hit(doc, r#"{"a":{"$not":{"$gt":5}}}"#));
        assert!(hit(doc, r#"{"a":{"$not":{"$gt":5,"$lt":8}}}"#));
        assert!(!hit(doc, r#"{"a":{"$not":{"$gt":5,"$lt":50}}}"#));
        assert!(hit(doc, r#"{"missing":{"$not":{"$gt":5}}}"#));
        assert!(hit(doc, r#"{"a":{"$not":{"$in":[1,2]}}}"#));
        assert!(!hit(doc, r#"{"a":{"$not":{"$exists":true}}}"#));
        assert!(hit(doc, r#"{"a":{"$not":{"$not":{"$gt":5}}}}"#));
        assert!(!hit(doc, r#"{"tags":{"$not":{"$gt":5}}}"#));
        assert!(hit(doc, r#"{"tags":{"$not":{"$gt":50}}}"#));
    }

    #[test]
    fn mod_takes_the_remainder_of_the_whole_part() {
        let doc = r#"{"a":10,"f":10.7,"neg":-7,"s":"10","big":-9223372036854775808,"tags":[4,9]}"#;
        assert!(hit(doc, r#"{"a":{"$mod":[3,1]}}"#));
        assert!(!hit(doc, r#"{"a":{"$mod":[3,0]}}"#));
        assert!(hit(doc, r#"{"a":{"$mod":[5,0]}}"#));
        assert!(hit(doc, r#"{"f":{"$mod":[3,1]}}"#));
        assert!(hit(doc, r#"{"neg":{"$mod":[3,-1]}}"#));
        assert!(!hit(doc, r#"{"neg":{"$mod":[3,2]}}"#));
        assert!(!hit(doc, r#"{"s":{"$mod":[1,0]}}"#));
        assert!(hit(doc, r#"{"tags":{"$mod":[5,4]}}"#));
        assert!(hit(doc, r#"{"big":{"$mod":[-1,0]}}"#));
        assert!(!hit(doc, r#"{"missing":{"$mod":[2,0]}}"#));
    }

    #[test]
    fn type_matches_the_names_of_what_a_value_is() {
        let doc =
            r#"{"n":null,"b":true,"i":1,"d":1.5,"s":"x","o":{"$oid":"000000000000000000000001"},"l":["a",1],"x":{"k":1}}"#;
        for (field, name) in [
            ("n", "null"),
            ("b", "bool"),
            ("i", "int"),
            ("d", "double"),
            ("s", "string"),
            ("o", "objectId"),
            ("l", "array"),
            ("x", "object"),
            ("i", "number"),
            ("d", "number"),
        ] {
            let yes = format!(r#"{{"{}":{{"$type":"{}"}}}}"#, field, name);
            assert!(hit(doc, &yes), "{}", yes);
        }
        assert!(!hit(doc, r#"{"i":{"$type":"double"}}"#));
        assert!(!hit(doc, r#"{"d":{"$type":"int"}}"#));
        assert!(!hit(doc, r#"{"s":{"$type":"number"}}"#));
        assert!(hit(doc, r#"{"s":{"$type":["int","string"]}}"#));
        assert!(!hit(doc, r#"{"s":{"$type":["int","bool"]}}"#));
        assert!(hit(doc, r#"{"l":{"$type":"string"}}"#));
        assert!(hit(doc, r#"{"l":{"$type":"int"}}"#));
        assert!(!hit(doc, r#"{"l":{"$type":"object"}}"#));
        assert!(!hit(doc, r#"{"missing":{"$type":"null"}}"#));
    }

    #[test]
    fn the_new_operators_work_inside_elem_match_and_with_each_other() {
        let doc = r#"{"scores":[3,8,11],"a":5}"#;
        assert!(hit(doc, r#"{"scores":{"$elemMatch":{"$mod":[2,0],"$gt":5}}}"#));
        assert!(!hit(doc, r#"{"scores":{"$elemMatch":{"$mod":[2,0],"$gt":9}}}"#));
        assert!(hit(doc, r#"{"scores":{"$elemMatch":{"$not":{"$lt":10}}}}"#));
        assert!(hit(doc, r#"{"a":{"$exists":true,"$type":"int","$nin":[1],"$mod":[5,0]}}"#));
        assert!(hit(doc, r#"{"$or":[{"a":{"$exists":false}},{"a":{"$not":{"$gt":9}}}]}"#));
    }

    #[test]
    fn badly_shaped_new_operators_are_errors_even_when_nothing_could_match() {
        for filter in [
            r#"{"a":{"$exists":1}}"#,
            r#"{"a":{"$exists":"yes"}}"#,
            r#"{"a":{"$not":5}}"#,
            r#"{"a":{"$not":{"b":1}}}"#,
            r#"{"a":{"$not":{"$nope":1}}}"#,
            r#"{"a":{"$not":{}}}"#,
            r#"{"a":{"$nin":5}}"#,
            r#"{"a":{"$mod":5}}"#,
            r#"{"a":{"$mod":[3]}}"#,
            r#"{"a":{"$mod":[3,1,0]}}"#,
            r#"{"a":{"$mod":[0,1]}}"#,
            r#"{"a":{"$mod":[0.5,0]}}"#,
            r#"{"a":{"$mod":["3",0]}}"#,
            r#"{"a":{"$type":"integer"}}"#,
            r#"{"a":{"$type":5}}"#,
            r#"{"a":{"$type":[]}}"#,
            r#"{"a":{"$type":["int","nope"]}}"#,
        ] {
            assert!(validate(&json(filter)).is_err(), "{}", filter);
            assert!(matches(&json(r#"{"a":1}"#), &json(filter)).is_err(), "{}", filter);
        }
        assert!(validate(&json(r#"{"a":{"$elemMatch":{"$mod":[0,1]}}}"#)).is_err());
        assert!(
            validate(
                &json(
                    r#"{"a":{"$exists":true,"$not":{"$gt":1},"$type":["int"],"$mod":[2,1],"$nin":[1]}}"#
                )
            ).is_ok()
        );
    }

    #[test]
    fn regex_matches_strings_anywhere_in_them_and_looks_at_array_elements() {
        let doc =
            r#"{"name":"Dylan Smith","n":5,"tags":["red","Blue"],"none":null,"x":{"y":"deep"}}"#;
        assert!(hit(doc, r#"{"name":{"$regex":"Smith"}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":"^Dylan"}}"#));
        assert!(!hit(doc, r#"{"name":{"$regex":"^Smith"}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":"S.ith$"}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":"\\s"}}"#));
        assert!(!hit(doc, r#"{"name":{"$regex":"smith"}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":"smith","$options":"i"}}"#));
        assert!(hit(doc, r#"{"x.y":{"$regex":"^dee"}}"#));
        assert!(hit(doc, r#"{"tags":{"$regex":"^bl","$options":"i"}}"#));
        assert!(!hit(doc, r#"{"tags":{"$regex":"^green"}}"#));
        assert!(!hit(doc, r#"{"n":{"$regex":"5"}}"#));
        assert!(!hit(doc, r#"{"none":{"$regex":""}}"#));
        assert!(!hit(doc, r#"{"missing":{"$regex":""}}"#));
        assert!(hit(doc, r#"{"name":{"$regex":""}}"#));
    }

    #[test]
    fn a_stored_regex_is_matched_by_equality_and_by_regex_as_in_mongodb() {
        let doc = r#"{"r":{"$regularExpression":{"pattern":"^ab","options":"i"}},"s":"abc","l":[{"$regularExpression":{"pattern":"x","options":""}}]}"#;
        let re = |pattern: &str, options: &str| {
            format!(
                r#"{{"$regularExpression":{{"pattern":"{}","options":"{}"}}}}"#,
                pattern,
                options
            )
        };
        // a regex to look for is a pattern for strings, and equal to the same stored regex
        assert!(hit(doc, &format!(r#"{{"r":{}}}"#, re("^ab", "i"))));
        assert!(hit(doc, &format!(r#"{{"r":{}}}"#, re("^ab", "ii"))));
        assert!(!hit(doc, &format!(r#"{{"r":{}}}"#, re("^ab", ""))));
        assert!(!hit(doc, &format!(r#"{{"r":{}}}"#, re("^abc", "i"))));
        assert!(hit(doc, &format!(r#"{{"s":{}}}"#, re("^ab", ""))));
        assert!(!hit(doc, &format!(r#"{{"s":{}}}"#, re("^b", ""))));
        assert!(hit(doc, &format!(r#"{{"l":{}}}"#, re("x", ""))));
        assert!(hit(doc, &format!(r#"{{"l":{{"$elemMatch":{{"$eq":{}}}}}}}"#, re("x", ""))));

        assert!(hit(doc, r#"{"r":{"$regex":"^ab","$options":"i"}}"#));
        assert!(!hit(doc, r#"{"r":{"$regex":"^ab"}}"#));
        assert!(!hit(doc, r#"{"r":{"$regex":"ab","$options":"i"}}"#));
        assert!(hit(doc, r#"{"s":{"$regex":"^ab"}}"#));
        assert!(hit(doc, r#"{"l":{"$regex":"x"}}"#));

        // $eq and $ne are plain equality, a pattern is not looked for in a string
        assert!(!hit(doc, &format!(r#"{{"s":{{"$eq":{}}}}}"#, re("^ab", ""))));
        assert!(hit(doc, &format!(r#"{{"r":{{"$eq":{}}}}}"#, re("^ab", "i"))));
        assert!(hit(doc, &format!(r#"{{"r":{{"$ne":{}}}}}"#, re("zz", ""))));
        assert!(hit(doc, r#"{"r":{"$type":"regex"}}"#));
        assert!(hit(doc, r#"{"l":{"$type":11}}"#));
        assert!(!hit(doc, r#"{"s":{"$type":"regex"}}"#));
        assert!(matches(&json(doc), &json(&format!(r#"{{"r":{}}}"#, re("(", "")))).is_err());
    }

    #[test]
    fn regex_goes_with_the_other_operators() {
        let doc = r#"{"name":"Dylan","tags":["red","blue"]}"#;
        assert!(hit(doc, r#"{"name":{"$not":{"$regex":"^S"}}}"#));
        assert!(!hit(doc, r#"{"name":{"$not":{"$regex":"^D"}}}"#));
        assert!(
            hit(doc, r#"{"name":{"$regex":"yl","$exists":true,"$ne":"Sam","$type":"string"}}"#)
        );
        assert!(hit(doc, r#"{"missing":{"$not":{"$regex":"x"}}}"#));
        assert!(hit(doc, r#"{"tags":{"$elemMatch":{"$regex":"^b","$options":"i"}}}"#));
        assert!(!hit(doc, r#"{"tags":{"$elemMatch":{"$regex":"^g"}}}"#));
        assert!(hit(doc, r#"{"$or":[{"name":{"$regex":"^S"}},{"tags":{"$regex":"ed$"}}]}"#));
        assert!(hit(doc, r#"{"name":{"$regex":"Dylan","$options":""}}"#));
    }

    #[test]
    fn a_bad_regex_is_an_error_even_when_nothing_could_match() {
        for filter in [
            r#"{"a":{"$regex":"("}}"#,
            r#"{"a":{"$regex":5}}"#,
            r#"{"a":{"$regex":null}}"#,
            r#"{"a":{"$regex":"a","$options":"g"}}"#,
            r#"{"a":{"$regex":"a","$options":5}}"#,
            r#"{"a":{"$options":"i"}}"#,
            r#"{"a":{"$not":{"$regex":"["}}}"#,
            r#"{"a":{"$elemMatch":{"$regex":"("}}}"#,
            r#"{"$or":[{"a":{"$regex":"("}}]}"#,
        ] {
            assert!(validate(&json(filter)).is_err(), "{}", filter);
        }
        for filter in [r#"{"a":{"$regex":"("}}"#, r#"{"a":{"$regex":"a","$options":"g"}}"#] {
            assert!(matches(&json(r#"{"a":"x"}"#), &json(filter)).is_err(), "{}", filter);
        }
        assert!(validate(&json(r#"{"a":{"$regex":"^a.*b$","$options":"imsx"}}"#)).is_ok());
    }

    #[test]
    fn dates_are_compared_with_dates_and_have_a_type() {
        let doc = r#"{"d":{"$date":1000},"n":1000,"list":[{"$date":5},{"$date":2000}]}"#;
        assert!(hit(doc, r#"{"d":{"$date":1000}}"#));
        assert!(!hit(doc, r#"{"d":{"$date":1001}}"#));
        assert!(hit(doc, r#"{"d":{"$gt":{"$date":999}}}"#));
        assert!(!hit(doc, r#"{"d":{"$gt":{"$date":1000}}}"#));
        assert!(hit(doc, r#"{"d":{"$gte":{"$date":1000},"$lt":{"$date":1001}}}"#));
        assert!(hit(doc, r#"{"d":{"$in":[{"$date":1},{"$date":1000}]}}"#));
        assert!(hit(doc, r#"{"list":{"$gt":{"$date":1999}}}"#));
        assert!(hit(doc, r#"{"d":{"$type":"date"}}"#));
        assert!(hit(doc, r#"{"list":{"$type":"date"}}"#));
        assert!(!hit(doc, r#"{"n":{"$type":"date"}}"#));
        assert!(!hit(doc, r#"{"d":1000}"#));
        assert!(!hit(doc, r#"{"n":{"$date":1000}}"#));
        assert!(!hit(doc, r#"{"d":{"$gt":0}}"#));
        assert!(!hit(doc, r#"{"n":{"$gt":{"$date":0}}}"#));
    }

    #[test]
    fn regex_items_in_in_and_nin_are_patterns() {
        let doc = r#"{"name":"Dylan","tags":["red","blue"],"n":5}"#;
        assert!(hit(doc, r#"{"name":{"$in":[{"$regex":"^Dy"},"Sam"]}}"#));
        assert!(hit(doc, r#"{"name":{"$in":["Dylan",{"$regex":"^X"}]}}"#));
        assert!(!hit(doc, r#"{"name":{"$in":[{"$regex":"^X"},"Sam"]}}"#));
        assert!(hit(doc, r#"{"name":{"$in":[{"$regex":"^dylan$","$options":"i"}]}}"#));
        assert!(hit(doc, r#"{"tags":{"$in":[{"$regex":"^bl"}]}}"#));
        assert!(!hit(doc, r#"{"name":{"$nin":[{"$regex":"^Dy"}]}}"#));
        assert!(hit(doc, r#"{"name":{"$nin":[{"$regex":"^X"},"Sam"]}}"#));
        assert!(hit(doc, r#"{"missing":{"$nin":[{"$regex":"^X"}]}}"#));
        assert!(!hit(doc, r#"{"n":{"$in":[{"$regex":"5"}]}}"#));
        assert!(!hit(doc, r#"{"name":{"$in":[{"$regex":"^Dy","x":1}]}}"#));
        assert!(
            hit(r#"{"v":{"$regex":"^Dy","x":1}}"#, r#"{"v":{"$in":[{"$regex":"^Dy","x":1}]}}"#)
        );
        assert!(validate(&json(r#"{"a":{"$in":[{"$regex":"("}]}}"#)).is_err());
        assert!(validate(&json(r#"{"a":{"$nin":[{"$regex":"a","$options":"g"}]}}"#)).is_err());
        assert!(validate(&json(r#"{"a":{"$in":[{"$regex":"a"},1,"x"]}}"#)).is_ok());
    }

    #[test]
    fn elem_match_takes_and_or_nor_for_elements_that_are_documents() {
        let doc = r#"{"a":[{"x":1,"y":0},{"x":2,"y":5}],"n":[1,8]}"#;
        assert!(hit(doc, r#"{"a":{"$elemMatch":{"$or":[{"x":9},{"y":5}]}}}"#));
        assert!(!hit(doc, r#"{"a":{"$elemMatch":{"$or":[{"x":9},{"y":9}]}}}"#));
        assert!(hit(doc, r#"{"a":{"$elemMatch":{"$and":[{"x":2},{"y":5}]}}}"#));
        assert!(!hit(doc, r#"{"a":{"$elemMatch":{"$and":[{"x":1},{"y":5}]}}}"#));
        assert!(hit(doc, r#"{"a":{"$elemMatch":{"$nor":[{"x":1}]}}}"#));
        assert!(!hit(doc, r#"{"n":{"$elemMatch":{"$or":[{"x":1}]}}}"#));

        assert!(validate(&json(r#"{"a":{"$elemMatch":{"$or":[{"x":1}]}}}"#)).is_ok());
        assert!(validate(&json(r#"{"a":{"$elemMatch":{"$or":[{"x":{"$nope":1}}]}}}"#)).is_err());
        assert!(validate(&json(r#"{"a":{"$or":[{"x":1}]}}"#)).is_err());
    }

    #[test]
    fn nor_is_none_of_them() {
        let doc = r#"{"a":1,"b":2}"#;
        assert!(hit(doc, r#"{"$nor":[{"a":2},{"b":3}]}"#));
        assert!(!hit(doc, r#"{"$nor":[{"a":2},{"b":2}]}"#));
        assert!(hit(doc, r#"{"$nor":[{"c":5}]}"#));
        assert!(hit(doc, r#"{"b":2,"$nor":[{"a":{"$gt":1}}]}"#));
        for filter in [
            r#"{"$nor":[]}"#,
            r#"{"$nor":1}"#,
            r#"{"$nor":[1]}"#,
            r#"{"$nor":[{"a":{"$nope":1}}]}"#,
        ] {
            assert!(validate(&json(filter)).is_err(), "{}", filter);
        }
    }

    #[test]
    fn operators_and_field_names_in_one_condition_are_an_error() {
        for filter in [r#"{"a":{"$gt":1,"b":2}}"#, r#"{"a":{"b":2,"$gt":1}}"#] {
            assert!(validate(&json(filter)).is_err(), "{}", filter);
            assert!(matches(&json(r#"{"a":1}"#), &json(filter)).is_err(), "{}", filter);
        }
        assert!(hit(r#"{"a":{"b":2}}"#, r#"{"a":{"b":2}}"#));
        assert!(validate(&json(r#"{"a":{"$elemMatch":{"$gt":1,"b":2}}}"#)).is_err());
    }

    #[test]
    fn arrays_and_documents_can_be_ranged_by_their_sort_order() {
        let doc = r#"{"l":[1,5],"d":{"x":1,"y":2},"s":"x"}"#;
        assert!(hit(doc, r#"{"l":{"$gt":[1,4]}}"#));
        assert!(!hit(doc, r#"{"l":{"$gt":[1,5]}}"#));
        assert!(hit(doc, r#"{"l":{"$gte":[1,5]}}"#));
        assert!(hit(doc, r#"{"l":{"$lt":[1,6]}}"#));
        assert!(hit(doc, r#"{"l":{"$gt":[1]}}"#));
        assert!(hit(doc, r#"{"d":{"$gt":{"x":1}}}"#));
        assert!(hit(doc, r#"{"d":{"$lt":{"x":2}}}"#));
        assert!(!hit(doc, r#"{"d":{"$gt":{"x":1,"y":2}}}"#));
        assert!(hit(doc, r#"{"d":{"$lte":{"y":2,"x":1}}}"#));
        assert!(!hit(doc, r#"{"l":{"$gt":{"x":0}}}"#));
        assert!(!hit(doc, r#"{"s":{"$gt":[1]}}"#));
    }

    #[test]
    fn the_positional_dollar_refuses_conditions_about_a_whole_array() {
        let items = vec![Value::Int(1), Value::Int(5), Value::Int(9)];
        assert_eq!(first_element(&items, &op("$gte", Value::Int(5))).unwrap(), Some(1));
        assert_eq!(first_element(&items, &op("$in", ints(&[9, 5]))).unwrap(), Some(1));
        assert_eq!(first_element(&items, &Value::Int(9)).unwrap(), Some(2));
        for name in ["$ne", "$nin", "$not", "$size", "$all", "$exists"] {
            let condition = op(
                name,
                Value::Document(Document::from_pairs(vec![("$gt", Value::Int(1))]))
            );
            assert!(first_element(&items, &condition).is_err(), "{}", name);
        }

        let docs = vec![
            Value::Document(Document::from_pairs(vec![("price", Value::Int(5))])),
            Value::Document(Document::from_pairs(vec![("price", Value::Int(20))]))
        ];
        assert_eq!(first_element_with(&docs, "price", &op("$gt", Value::Int(5))).unwrap(), Some(1));
        assert!(first_element_with(&docs, "price", &op("$ne", Value::Int(5))).is_err());
    }

    #[test]
    fn mod_cuts_numbers_with_a_fraction_to_their_whole_part() {
        let doc = r#"{"a":10,"f":10.7}"#;
        assert!(hit(doc, r#"{"a":{"$mod":[3.9,1.2]}}"#));
        assert!(hit(doc, r#"{"f":{"$mod":[3.0,1]}}"#));
        assert!(!hit(doc, r#"{"a":{"$mod":[3.9,2.9]}}"#));
        assert!(validate(&json(r#"{"a":{"$mod":[0.5,0]}}"#)).is_err());
        assert!(validate(&json(r#"{"a":{"$mod":["3",0]}}"#)).is_err());
    }

    #[test]
    fn type_takes_long_decimal_and_number_codes() {
        let doc = r#"{"i":1,"d":1.5,"s":"x","n":null,"l":[1]}"#;
        assert!(hit(doc, r#"{"i":{"$type":"long"}}"#));
        assert!(!hit(doc, r#"{"d":{"$type":"long"}}"#));
        assert!(!hit(doc, r#"{"d":{"$type":"decimal"}}"#));
        assert!(hit(doc, r#"{"d":{"$type":1}}"#));
        assert!(hit(doc, r#"{"s":{"$type":2}}"#));
        assert!(hit(doc, r#"{"l":{"$type":4}}"#));
        assert!(hit(doc, r#"{"n":{"$type":10}}"#));
        assert!(hit(doc, r#"{"i":{"$type":16}}"#));
        assert!(hit(doc, r#"{"i":{"$type":18}}"#));
        assert!(hit(doc, r#"{"s":{"$type":[16,2]}}"#));
        assert!(!hit(doc, r#"{"s":{"$type":[16,8]}}"#));
        for filter in [
            r#"{"a":{"$type":99}}"#,
            r#"{"a":{"$type":["int",99]}}"#,
            r#"{"a":{"$type":1.5}}"#,
        ] {
            assert!(validate(&json(filter)).is_err(), "{}", filter);
        }
    }

    #[test]
    fn eq_is_the_same_as_a_plain_value() {
        let doc = r#"{"a":1,"t":["x","y"],"d":{"k":1}}"#;
        assert!(hit(doc, r#"{"a":{"$eq":1.0}}"#));
        assert!(!hit(doc, r#"{"a":{"$eq":2}}"#));
        assert!(hit(doc, r#"{"t":{"$eq":"y"}}"#));
        assert!(hit(doc, r#"{"d":{"$eq":{"k":1}}}"#));
    }

    #[test]
    fn a_filter_built_once_gives_the_same_answers_as_matches() {
        let filter = json(r#"{"$or":[{"a":{"$gt":5}},{"s":{"$in":[{"$regex":"^x"},"q"]}}]}"#);
        let compiled = Filter::compile(&filter).unwrap();
        for doc in [
            r#"{"a":9}"#,
            r#"{"a":1,"s":"xy"}"#,
            r#"{"a":1,"s":"q"}"#,
            r#"{"a":1,"s":"z"}"#,
            r#"{}"#,
        ] {
            let doc = json(doc);
            assert_eq!(compiled.matches(&doc), matches(&doc, &filter).unwrap());
        }
        assert!(Filter::compile(&json(r#"{"a":{"$nope":1}}"#)).is_err());

        let cond = Value::Document(json(r#"{"$gt":1}"#));
        assert!(Filter::on("a.b", &cond).unwrap().matches(&json(r#"{"a":{"b":2}}"#)));
    }

    #[test]
    fn a_list_of_many_patterns_is_built_once_and_works() {
        let patterns: Vec<Value> = (0..200)
            .map(|i|
                Value::Document(Document::from_pairs(vec![("$regex", s(&format!("^item{}$", i)))]))
            )
            .collect();
        let filter = Document::from_pairs(vec![("a", op("$in", list(patterns)))]);
        let compiled = Filter::compile(&filter).unwrap();
        for i in [0, 63, 64, 199] {
            assert!(compiled.matches(&json(&format!(r#"{{"a":"item{}"}}"#, i))));
        }
        assert!(!compiled.matches(&json(r#"{"a":"item200"}"#)));
    }

    #[test]
    #[ignore]
    fn scan_bench() {
        let cities = ["leeds", "york", "hull", "bath", "ely"];
        let docs: Vec<Document> = (0..100_000i64)
            .map(|n| {
                Document::from_pairs(
                    vec![
                        ("name", s(&format!("user{}", n))),
                        ("age", Value::Int(n % 100)),
                        ("city", s(cities[(n % 5) as usize])),
                        ("tags", list(vec![s(&format!("t{}", n % 50)), s("x")]))
                    ]
                )
            })
            .collect();
        let many_patterns = list(
            (0..80)
                .map(|i| {
                    Value::Document(
                        Document::from_pairs(vec![("$regex", s(&format!("^zz{}$", i)))])
                    )
                })
                .collect()
        );
        let filters = [
            ("gt", r#"{"age":{"$gt":50}}"#.to_string()),
            ("eq", r#"{"city":"york"}"#.to_string()),
            ("or", r#"{"$or":[{"age":{"$lt":10}},{"name":"user77"}]}"#.to_string()),
            ("in", r#"{"city":{"$in":["a","b","c","d","e","hull"]}}"#.to_string()),
            ("regex", r#"{"name":{"$regex":"^user9"}}"#.to_string()),
            ("type", r#"{"age":{"$type":["double","int"]}}"#.to_string()),
            ("tags", r#"{"tags":"t7"}"#.to_string()),
        ];
        let mut all = filters
            .iter()
            .map(|(name, text)| (*name, json(text)))
            .collect::<Vec<_>>();
        all.push(("80 regexes", Document::from_pairs(vec![("city", op("$in", many_patterns))])));

        for (name, filter) in &all {
            let few = if *name == "80 regexes" { &docs[..200] } else { &docs[..] };
            let start = std::time::Instant::now();
            let mut hits = 0;
            for doc in few {
                if matches(doc, filter).unwrap() {
                    hits += 1;
                }
            }
            let per_doc =
                (start.elapsed().as_secs_f64() * 1000.0 * (docs.len() as f64)) / (few.len() as f64);
            println!("{:12} matches  {:9.2} ms  {} hits", name, per_doc, hits);

            let start = std::time::Instant::now();
            let compiled = Filter::compile(filter).unwrap();
            let hits = docs
                .iter()
                .filter(|doc| compiled.matches(doc))
                .count();
            println!(
                "{:12} compiled {:9.2} ms  {} hits",
                name,
                start.elapsed().as_secs_f64() * 1000.0,
                hits
            );
        }
    }
}
