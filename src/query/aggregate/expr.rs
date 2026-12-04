use std::borrow::Cow;
use std::cmp::Ordering;

use crate::document::document::Document;
use crate::document::json::MAX_DEPTH;
use crate::document::value::Value;
use super::keys::{ check_size, cost };
use crate::error::Error;

pub enum Expr {
    Literal(Value),
    // no parts is the whole document, $$ROOT
    Path(Vec<String>),
    Object(Vec<(String, Expr)>),
    Array(Vec<Expr>),
    Cond(Box<[Expr; 3]>),
    Call(Op, Vec<Expr>),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Op {
    Add,
    Subtract,
    Multiply,
    Divide,
    Mod,
    Concat,
    ToUpper,
    ToLower,
    StrLen,
    Substr,
    Size,
    ArrayElemAt,
    IfNull,
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    And,
    Or,
    Not,
    In,
    Type,
    IsArray,
    Round,
    Floor,
    Ceil,
    Abs,
}

const MANY: usize = usize::MAX;

const OPS: &[(&str, Op, usize, usize)] = &[
    ("$add", Op::Add, 1, MANY),
    ("$subtract", Op::Subtract, 2, 2),
    ("$multiply", Op::Multiply, 1, MANY),
    ("$divide", Op::Divide, 2, 2),
    ("$mod", Op::Mod, 2, 2),
    ("$concat", Op::Concat, 1, MANY),
    ("$toUpper", Op::ToUpper, 1, 1),
    ("$toLower", Op::ToLower, 1, 1),
    ("$strLenCP", Op::StrLen, 1, 1),
    ("$substrCP", Op::Substr, 3, 3),
    ("$size", Op::Size, 1, 1),
    ("$arrayElemAt", Op::ArrayElemAt, 2, 2),
    ("$ifNull", Op::IfNull, 2, MANY),
    ("$eq", Op::Eq, 2, 2),
    ("$ne", Op::Ne, 2, 2),
    ("$gt", Op::Gt, 2, 2),
    ("$gte", Op::Gte, 2, 2),
    ("$lt", Op::Lt, 2, 2),
    ("$lte", Op::Lte, 2, 2),
    ("$and", Op::And, 0, MANY),
    ("$or", Op::Or, 0, MANY),
    ("$not", Op::Not, 1, 1),
    ("$in", Op::In, 2, 2),
    ("$type", Op::Type, 1, 1),
    ("$isArray", Op::IsArray, 1, 1),
    ("$round", Op::Round, 1, 2),
    ("$floor", Op::Floor, 1, 1),
    ("$ceil", Op::Ceil, 1, 1),
    ("$abs", Op::Abs, 1, 1),
];

fn name_of(op: Op) -> &'static str {
    OPS.iter()
        .find(|entry| entry.1 == op)
        .map_or("?", |entry| entry.0)
}

impl Expr {
    pub fn compile(value: &Value) -> Result<Expr, Error> {
        compile(value, 0)
    }

    // a missing field gives None, which a stage leaves out of the document it builds
    pub fn get<'a>(&'a self, doc: &'a Document) -> Result<Option<Cow<'a, Value>>, Error> {
        Ok(match self {
            Expr::Literal(value) => Some(Cow::Borrowed(value)),
            Expr::Path(parts) => path_value(doc, parts),
            Expr::Object(fields) => {
                let (mut out, mut size) = (Document::new(), 0);
                for (name, expr) in fields {
                    if let Some(value) = expr.get(doc)? {
                        size += cost(&value);
                        check_size(size)?;
                        out.fields.insert(name.as_str(), value.into_owned());
                    }
                }
                Some(Cow::Owned(Value::Document(out)))
            }
            Expr::Array(items) => {
                let (mut out, mut size) = (Vec::with_capacity(items.len()), 0);
                for item in items {
                    let value = item.value(doc)?.into_owned();
                    size += cost(&value);
                    check_size(size)?;
                    out.push(value);
                }
                Some(Cow::Owned(Value::Array(out)))
            }
            Expr::Cond(parts) => {
                let condition = parts[0].value(doc)?;
                return parts[if truthy(&condition) { 1 } else { 2 }].get(doc);
            }
            Expr::Call(op, args) => {
                return call(*op, args, doc);
            }
        })
    }

    pub fn value<'a>(&'a self, doc: &'a Document) -> Result<Cow<'a, Value>, Error> {
        Ok(self.get(doc)?.unwrap_or(Cow::Owned(Value::Null)))
    }
}

// a stage's spec with each $$name that has a value put in as a $literal, so a value that starts with $ is not read as a path
pub fn bind(spec: &Value, vars: &[(String, Value)]) -> Value {
    match spec {
        Value::String(text) => variable(text, vars).map_or_else(|| spec.clone(), literal),
        Value::Array(items) => Value::Array(items.iter().map(|item| bind(item, vars)).collect()),
        Value::Document(doc) => {
            let mut out = Document::new();
            for (name, item) in &doc.fields {
                out.fields.insert(name, bind(item, vars));
            }
            Value::Document(out)
        }
        other => other.clone(),
    }
}

fn literal(value: Value) -> Value {
    Value::Document(Document::from_pairs(vec![("$literal", value)]))
}

fn variable(text: &str, vars: &[(String, Value)]) -> Option<Value> {
    let body = text.strip_prefix("$$")?;
    let (name, path) = match body.split_once('.') {
        Some((name, path)) => (name, Some(path)),
        None => (body, None),
    };
    let mut current = &vars.iter().find(|(known, _)| known == name)?.1;
    for part in path.into_iter().flat_map(|path| path.split('.')) {
        current = match current {
            Value::Document(doc) => doc.fields.get(part).unwrap_or(&Value::Null),
            _ => &Value::Null,
        };
    }
    Some(current.clone())
}

// a variable of $lookup's let: a lower case letter, then letters, digits and _
pub fn check_variable(name: &str) -> Result<(), Error> {
    let mut chars = name.chars();
    let first = chars.next().is_some_and(|c| c.is_ascii_lowercase());
    if !first || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(Error::invalid(format!("{:?} is not a variable name", name)));
    }
    Ok(())
}

fn compile(value: &Value, depth: usize) -> Result<Expr, Error> {
    if depth > MAX_DEPTH {
        return Err(Error::limit("an expression is nested too deeply"));
    }
    match value {
        Value::String(text) if text.starts_with('$') => path(text),
        Value::Array(items) => {
            let items = items
                .iter()
                .map(|item| compile(item, depth + 1))
                .collect::<Result<_, _>>()?;
            Ok(Expr::Array(items))
        }
        Value::Document(doc) => object(doc, depth),
        other => Ok(Expr::Literal(other.clone())),
    }
}

fn path(text: &str) -> Result<Expr, Error> {
    let body = match text.strip_prefix("$$") {
        Some(variable) => {
            let (name, rest) = match variable.split_once('.') {
                Some((name, rest)) => (name, Some(rest)),
                None => (variable, None),
            };
            if name != "ROOT" && name != "CURRENT" {
                return Err(Error::invalid(format!("unknown variable $${}", name)));
            }
            match rest {
                Some(rest) => rest,
                None => {
                    return Ok(Expr::Path(Vec::new()));
                }
            }
        }
        None => &text[1..],
    };
    let parts: Vec<String> = body.split('.').map(str::to_string).collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(Error::invalid(format!("{:?} is not a field path", text)));
    }
    Ok(Expr::Path(parts))
}

fn object(doc: &Document, depth: usize) -> Result<Expr, Error> {
    if doc.fields.keys().any(|name| name.starts_with('$')) {
        let mut entries = doc.fields.iter();
        return match (entries.next(), entries.next()) {
            (Some((name, argument)), None) => operator(name, argument, depth),
            _ => Err(Error::invalid("an expression with an operator has no other fields")),
        };
    }

    let mut fields = Vec::with_capacity(doc.fields.len());
    for (name, value) in &doc.fields {
        if name.is_empty() || name.contains('.') {
            return Err(Error::invalid(format!("{:?} is not allowed as a field name", name)));
        }
        fields.push((name.to_string(), compile(value, depth + 1)?));
    }
    Ok(Expr::Object(fields))
}

fn operator(name: &str, argument: &Value, depth: usize) -> Result<Expr, Error> {
    match name {
        "$literal" => {
            return Ok(Expr::Literal(argument.clone()));
        }
        "$cond" => {
            return cond(argument, depth);
        }
        _ => {}
    }
    let Some(&(_, op, least, most)) = OPS.iter().find(|entry| entry.0 == name) else {
        return Err(Error::invalid(format!("unknown expression operator {}", name)));
    };
    let args = match argument {
        Value::Array(items) =>
            items
                .iter()
                .map(|item| compile(item, depth + 1))
                .collect::<Result<Vec<_>, _>>()?,
        single => vec![compile(single, depth + 1)?],
    };
    if args.len() < least || args.len() > most {
        let wanted = match (least, most) {
            (a, b) if a == b => format!("{}", a),
            (a, MANY) => format!("at least {}", a),
            (a, b) => format!("{} to {}", a, b),
        };
        return Err(Error::invalid(format!("{} takes {} arguments", name, wanted)));
    }
    Ok(Expr::Call(op, args))
}

fn cond(argument: &Value, depth: usize) -> Result<Expr, Error> {
    let wrong = || Error::invalid("$cond takes [if, then, else] or {if, then, else}");
    let parts: Vec<&Value> = match argument {
        Value::Array(items) if items.len() == 3 => items.iter().collect(),
        Value::Document(doc) if doc.fields.len() == 3 => {
            let named = ["if", "then", "else"].map(|name| doc.fields.get(name));
            let [Some(a), Some(b), Some(c)] = named else {
                return Err(wrong());
            };
            vec![a, b, c]
        }
        _ => {
            return Err(wrong());
        }
    };
    let mut compiled = Vec::with_capacity(3);
    for part in parts {
        compiled.push(compile(part, depth + 1)?);
    }
    let Ok(parts) = <[Expr; 3]>::try_from(compiled) else {
        return Err(wrong());
    };
    Ok(Expr::Cond(Box::new(parts)))
}

fn path_value<'a>(doc: &'a Document, parts: &[String]) -> Option<Cow<'a, Value>> {
    let Some((first, rest)) = parts.split_first() else {
        return Some(Cow::Owned(Value::Document(doc.clone())));
    };
    let mut current = doc.fields.get(first)?;
    for (at, part) in rest.iter().enumerate() {
        match current {
            Value::Document(inner) => {
                current = inner.fields.get(part)?;
            }
            Value::Array(_) => {
                let mut found = Vec::new();
                gather(current, &rest[at..], &mut found);
                return Some(Cow::Owned(Value::Array(found)));
            }
            _ => {
                return None;
            }
        }
    }
    Some(Cow::Borrowed(current))
}

fn gather(value: &Value, parts: &[String], found: &mut Vec<Value>) {
    let Some((part, rest)) = parts.split_first() else {
        found.push(value.clone());
        return;
    };
    match value {
        Value::Document(doc) => {
            if let Some(next) = doc.fields.get(part) {
                gather(next, rest, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                gather(item, parts, found);
            }
        }
        _ => {}
    }
}

pub fn truthy(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false) | Value::Int(0)) &&
        !matches!(value, Value::Float(f) if *f == 0.0)
}

pub fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Int(_) => "int",
        Value::Float(_) => "double",
        Value::String(_) => "string",
        Value::ObjectId(_) => "objectId",
        Value::Date(_) => "date",
        Value::Regex(_) => "regex",
        Value::Array(_) => "array",
        Value::Document(_) => "object",
    }
}

#[derive(Clone, Copy)]
pub enum Num {
    Int(i64),
    Float(f64),
}

impl Num {
    pub fn of(value: &Value) -> Option<Num> {
        match value {
            Value::Int(n) => Some(Num::Int(*n)),
            Value::Float(f) => Some(Num::Float(*f)),
            _ => None,
        }
    }

    pub fn float(self) -> f64 {
        match self {
            Num::Int(n) => n as f64,
            Num::Float(f) => f,
        }
    }

    // a whole number kept as an Int overflows into a Float, as MongoDB's long does into a double
    pub fn add(self, other: Num) -> Num {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) =>
                a.checked_add(b).map_or(Num::Float((a as f64) + (b as f64)), Num::Int),
            _ => Num::Float(self.float() + other.float()),
        }
    }

    fn subtract(self, other: Num) -> Num {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) =>
                a.checked_sub(b).map_or(Num::Float((a as f64) - (b as f64)), Num::Int),
            _ => Num::Float(self.float() - other.float()),
        }
    }

    fn multiply(self, other: Num) -> Num {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) =>
                a.checked_mul(b).map_or(Num::Float((a as f64) * (b as f64)), Num::Int),
            _ => Num::Float(self.float() * other.float()),
        }
    }

    // a result that is not finite is an error, since the wire can't carry it
    pub fn value(self, op: &str) -> Result<Value, Error> {
        match self {
            Num::Int(n) => Ok(Value::Int(n)),
            Num::Float(f) if f.is_finite() => Ok(Value::Float(f)),
            Num::Float(_) =>
                Err(Error::invalid(format!("{} gave a number that is not finite", op))),
        }
    }
}

fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Int(n) => Some(*n),
        Value::Float(f) if f.fract() == 0.0 && f.abs() < 9.0e18 => Some(*f as i64),
        _ => None,
    }
}

fn wrong_type(op: Op, expected: &str, got: &Value) -> Error {
    Error::invalid(format!("{} needs {}, not {}", name_of(op), expected, type_name(got)))
}

fn number(op: Op, value: &Value) -> Result<Num, Error> {
    Num::of(value).ok_or_else(|| wrong_type(op, "numbers", value))
}

fn call<'a>(op: Op, args: &'a [Expr], doc: &'a Document) -> Result<Option<Cow<'a, Value>>, Error> {
    let value = match op {
        Op::And => {
            for arg in args {
                let value = arg.value(doc)?;
                if !truthy(&value) {
                    return Ok(Some(Cow::Owned(Value::Bool(false))));
                }
            }
            Value::Bool(true)
        }
        Op::Or => {
            for arg in args {
                let value = arg.value(doc)?;
                if truthy(&value) {
                    return Ok(Some(Cow::Owned(Value::Bool(true))));
                }
            }
            Value::Bool(false)
        }
        Op::Not => {
            let value = args[0].value(doc)?;
            Value::Bool(!truthy(&value))
        }
        Op::IfNull => {
            let Some((last, rest)) = args.split_last() else {
                return Ok(None);
            };
            for arg in rest {
                if let Some(value) = arg.get(doc)? {
                    if !matches!(*value, Value::Null) {
                        return Ok(Some(value));
                    }
                }
            }
            return last.get(doc);
        }
        Op::Eq | Op::Ne | Op::Gt | Op::Gte | Op::Lt | Op::Lte => {
            let (a, b) = (args[0].value(doc)?, args[1].value(doc)?);
            let order = a.sort_cmp(&b);
            Value::Bool(match op {
                Op::Eq => order == Ordering::Equal,
                Op::Ne => order != Ordering::Equal,
                Op::Gt => order == Ordering::Greater,
                Op::Gte => order != Ordering::Less,
                Op::Lt => order == Ordering::Less,
                _ => order != Ordering::Greater,
            })
        }
        Op::In => {
            let (needle, haystack) = (args[0].value(doc)?, args[1].value(doc)?);
            let Value::Array(items) = &*haystack else {
                return Err(wrong_type(op, "an array as its second argument", &haystack));
            };
            Value::Bool(items.iter().any(|item| item.sort_cmp(&needle) == Ordering::Equal))
        }
        Op::Type => {
            let value = args[0].get(doc)?;
            Value::String(value.map_or("missing", |value| type_name(&value)).to_string())
        }
        Op::IsArray => Value::Bool(matches!(*args[0].value(doc)?, Value::Array(_))),
        Op::Add | Op::Multiply => {
            return arithmetic(op, args, doc).map(|value| Some(Cow::Owned(value)));
        }
        Op::Concat => {
            return concat(args, doc).map(|value| Some(Cow::Owned(value)));
        }
        _ => {
            return other(op, args, doc).map(|value| Some(Cow::Owned(value)));
        }
    };
    Ok(Some(Cow::Owned(value)))
}

fn arithmetic(op: Op, args: &[Expr], doc: &Document) -> Result<Value, Error> {
    let adding = op == Op::Add;
    let mut total = Num::Int(if adding { 0 } else { 1 });
    let mut date = None;
    for arg in args {
        let value = arg.value(doc)?;
        match &*value {
            Value::Null => {
                return Ok(Value::Null);
            }
            Value::Date(ms) if adding && date.is_none() => {
                date = Some(*ms);
            }
            other => {
                let n = number(op, other)?;
                total = if adding { total.add(n) } else { total.multiply(n) };
            }
        }
    }
    match date {
        Some(ms) => {
            let shift = match total {
                Num::Int(n) => n,
                Num::Float(f) if f.abs() < 9.0e18 => f.round() as i64,
                Num::Float(_) => {
                    return Err(Error::invalid("$add moved a date out of range"));
                }
            };
            ms.checked_add(shift)
                .map(Value::Date)
                .ok_or_else(|| Error::invalid("$add moved a date out of range"))
        }
        None => total.value(name_of(op)),
    }
}

fn concat(args: &[Expr], doc: &Document) -> Result<Value, Error> {
    let mut out = String::new();
    for arg in args {
        match &*arg.value(doc)? {
            Value::String(text) => {
                out.push_str(text);
                check_size(out.len())?;
            }
            Value::Null => {
                return Ok(Value::Null);
            }
            other => {
                return Err(wrong_type(Op::Concat, "strings", other));
            }
        }
    }
    Ok(Value::String(out))
}

fn other(op: Op, args: &[Expr], doc: &Document) -> Result<Value, Error> {
    let first = args[0].value(doc)?;
    match op {
        Op::ToUpper | Op::ToLower => {
            match &*first {
                Value::String(text) => {
                    Ok(
                        Value::String(
                            if op == Op::ToUpper {
                                text.to_uppercase()
                            } else {
                                text.to_lowercase()
                            }
                        )
                    )
                }
                Value::Null => Ok(Value::String(String::new())),
                other => Err(wrong_type(op, "a string", other)),
            }
        }
        Op::StrLen => {
            match &*first {
                Value::String(text) => Ok(Value::Int(text.chars().count() as i64)),
                other => Err(wrong_type(op, "a string", other)),
            }
        }
        Op::Substr => {
            let (start, length) = (args[1].value(doc)?, args[2].value(doc)?);
            substring(&first, &start, &length)
        }
        Op::Size => {
            match &*first {
                Value::Array(items) => Ok(Value::Int(items.len() as i64)),
                other => Err(wrong_type(op, "an array", other)),
            }
        }
        Op::ArrayElemAt => {
            let index = args[1].value(doc)?;
            let items = match &*first {
                Value::Array(items) => items,
                Value::Null => {
                    return Ok(Value::Null);
                }
                other => {
                    return Err(wrong_type(op, "an array", other));
                }
            };
            if matches!(*index, Value::Null) {
                return Ok(Value::Null);
            }
            let Some(at) = whole(&index) else {
                return Err(wrong_type(op, "a whole number as its index", &index));
            };
            let at = if at < 0 { (items.len() as i64).checked_add(at) } else { Some(at) };
            Ok(
                at
                    .and_then(|at| items.get(at as usize))
                    .cloned()
                    .unwrap_or(Value::Null)
            )
        }
        Op::Subtract => {
            let second = args[1].value(doc)?;
            subtract(&first, &second)
        }
        Op::Divide | Op::Mod => {
            let second = args[1].value(doc)?;
            if matches!(*first, Value::Null) || matches!(*second, Value::Null) {
                return Ok(Value::Null);
            }
            let (a, b) = (number(op, &first)?, number(op, &second)?);
            if b.float() == 0.0 {
                return Err(Error::invalid(format!("{} can't divide by zero", name_of(op))));
            }
            match (op, a, b) {
                (Op::Mod, Num::Int(a), Num::Int(b)) => Ok(Value::Int(a.wrapping_rem(b))),
                (Op::Mod, a, b) => Num::Float(a.float() % b.float()).value("$mod"),
                (_, a, b) => Num::Float(a.float() / b.float()).value("$divide"),
            }
        }
        Op::Round => {
            let place = match args.get(1) {
                Some(arg) => arg.value(doc)?.into_owned(),
                None => Value::Int(0),
            };
            let Some(place) = whole(&place).filter(|place| (-20..=100).contains(place)) else {
                return Err(Error::invalid("$round takes a place from -20 to 100"));
            };
            match &*first {
                Value::Null => Ok(Value::Null),
                value => round(number(op, value)?, place).value("$round"),
            }
        }
        Op::Floor | Op::Ceil | Op::Abs => {
            match &*first {
                Value::Null => Ok(Value::Null),
                value => {
                    match (op, number(op, value)?) {
                        (_, Num::Int(n)) if op != Op::Abs => Ok(Value::Int(n)),
                        (Op::Abs, Num::Int(n)) =>
                            Ok(n.checked_abs().map_or(Value::Float(-(n as f64)), Value::Int)),
                        (Op::Floor, Num::Float(f)) => Num::Float(f.floor()).value("$floor"),
                        (Op::Ceil, Num::Float(f)) => Num::Float(f.ceil()).value("$ceil"),
                        (_, other) => Num::Float(other.float().abs()).value("$abs"),
                    }
                }
            }
        }
        _ => Err(Error::invalid(format!("{} is not an operator here", name_of(op)))),
    }
}

fn subtract(first: &Value, second: &Value) -> Result<Value, Error> {
    let op = Op::Subtract;
    match (first, second) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::Date(a), Value::Date(b)) => {
            a.checked_sub(*b)
                .map(Value::Int)
                .ok_or_else(|| Error::invalid("$subtract gave a difference out of range"))
        }
        (Value::Date(ms), shift) => {
            let shift = whole(shift).ok_or_else(|| wrong_type(op, "whole milliseconds", shift))?;
            ms.checked_sub(shift)
                .map(Value::Date)
                .ok_or_else(|| Error::invalid("$subtract moved a date out of range"))
        }
        (a, b) => number(op, a)?.subtract(number(op, b)?).value("$subtract"),
    }
}

fn substring(text: &Value, start: &Value, length: &Value) -> Result<Value, Error> {
    let op = Op::Substr;
    let text = match text {
        Value::String(text) => text,
        Value::Null => {
            return Ok(Value::String(String::new()));
        }
        other => {
            return Err(wrong_type(op, "a string", other));
        }
    };
    let start = whole(start).ok_or_else(|| wrong_type(op, "a whole number start", start))?;
    let length = whole(length).ok_or_else(|| wrong_type(op, "a whole number length", length))?;
    if start < 0 {
        return Err(Error::invalid("$substrCP can't start before the first character"));
    }
    // a negative length is the rest of the string
    let take = if length < 0 { usize::MAX } else { length as usize };
    Ok(
        Value::String(
            text
                .chars()
                .skip(start as usize)
                .take(take)
                .collect()
        )
    )
}

fn round(value: Num, place: i64) -> Num {
    match value {
        Num::Int(n) if place >= 0 => Num::Int(n),
        Num::Int(n) => {
            let step = (10i128).pow(place.unsigned_abs() as u32);
            let n = n as i128;
            let (mut low, rest) = (n.div_euclid(step), n.rem_euclid(step));
            if rest * 2 > step || (rest * 2 == step && low % 2 != 0) {
                low += 1;
            }
            i64::try_from(low * step).map_or(Num::Float((low * step) as f64), Num::Int)
        }
        Num::Float(f) if place >= 0 => {
            let scale = (10f64).powi(place as i32);
            let scaled = f * scale;
            if scaled.is_finite() {
                Num::Float(scaled.round_ties_even() / scale)
            } else {
                value
            }
        }
        Num::Float(f) => {
            let step = (10f64).powi(place.unsigned_abs() as i32);
            Num::Float((f / step).round_ties_even() * step)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::json::from_json;

    fn parse(text: &str) -> Value {
        from_json(text).unwrap()
    }

    fn eval_on(expr: &str, doc: &str) -> Result<Option<Value>, Error> {
        let Value::Document(doc) = parse(doc) else { panic!("not a document") };
        let expr = Expr::compile(&parse(expr))?;
        Ok(expr.get(&doc)?.map(Cow::into_owned))
    }

    fn eval(expr: &str) -> Value {
        eval_on(expr, r#"{"s":"text","n":5,"a":[1,2,3]}"#).unwrap().unwrap()
    }

    fn json(value: &Value) -> String {
        crate::document::json::to_json(value)
    }

    fn is(expr: &str, expected: &str) {
        assert_eq!(json(&eval(expr)), expected, "{}", expr);
    }

    fn fails(expr: &str, needle: &str) {
        let result = eval_on(expr, r#"{"s":"text","n":5,"a":[1,2,3]}"#);
        match result {
            Err(error) => assert!(error.message().contains(needle), "{}: {}", expr, error),
            Ok(_) => panic!("{} should fail", expr),
        }
    }

    #[test]
    fn literals_arrays_and_documents() {
        is("5", "5");
        is(r#""text""#, r#""text""#);
        is("null", "null");
        is("[1, [2, 3]]", "[1,[2,3]]");
        is(r#"{"a": 1, "b": {"c": [1]}}"#, r#"{"a":1,"b":{"c":[1]}}"#);
        is(r#"{"$literal": "$notAPath"}"#, r#""$notAPath""#);
        is(r#"{"$literal": {"$add": [1]}}"#, r#"{"$add":[1]}"#);
    }

    #[test]
    fn field_paths() {
        let doc = r#"{"a":{"b":7},"s":"x","items":[{"p":1},{"p":2},{"q":3},5],"n":null}"#;
        let get = |path: &str|
            eval_on(path, doc)
                .unwrap()
                .map(|value| json(&value));
        assert_eq!(get(r#""$a.b""#), Some("7".to_string()));
        assert_eq!(get(r#""$a""#), Some(r#"{"b":7}"#.to_string()));
        assert_eq!(get(r#""$items.p""#), Some("[1,2]".to_string()));
        assert_eq!(get(r#""$items.z""#), Some("[]".to_string()));
        assert_eq!(get(r#""$n""#), Some("null".to_string()));
        assert_eq!(get(r#""$missing""#), None);
        assert_eq!(get(r#""$s.x""#), None);
        assert_eq!(get(r#""$a.b.c""#), None);
        assert!(get(r#""$$ROOT""#).unwrap().contains(r#""s":"x""#));
        assert_eq!(get(r#""$$CURRENT.a.b""#), Some("7".to_string()));
        assert_eq!(get(r#"{"x": "$missing", "y": "$s"}"#), Some(r#"{"y":"x"}"#.to_string()));
    }

    #[test]
    fn bad_paths_and_variables() {
        for expr in [r#""$""#, r#""$a..b""#, r#""$a.""#, r#""$$nope""#, r#""$$ROOT.""#] {
            assert!(Expr::compile(&parse(expr)).is_err(), "{}", expr);
        }
    }

    #[test]
    fn add_keeps_ints_and_turns_to_a_float_on_overflow() {
        is("{\"$add\": [1, 2]}", "3");
        is("{\"$add\": [1, 2.5]}", "3.5");
        is("{\"$add\": [5]}", "5");
        is("{\"$add\": [1, null]}", "null");
        is("{\"$add\": [1, \"$missing\"]}", "null");
        assert!(matches!(eval(r#"{"$add": [9223372036854775807, 1]}"#), Value::Float(_)));
        fails(r#"{"$add": [1, "x"]}"#, "$add needs numbers, not string");
        fails(r#"{"$add": []}"#, "at least 1");
    }

    #[test]
    fn dates_move_by_milliseconds() {
        is(r#"{"$add": [{"$date": 1000}, 500]}"#, r#"{"$date":1500}"#);
        is(r#"{"$add": [250, {"$date": 1000}]}"#, r#"{"$date":1250}"#);
        is(r#"{"$subtract": [{"$date": 1000}, {"$date": 400}]}"#, "600");
        is(r#"{"$subtract": [{"$date": 1000}, 1]}"#, r#"{"$date":999}"#);
        fails(r#"{"$add": [{"$date": 1}, {"$date": 2}]}"#, "needs numbers, not date");
        fails(r#"{"$add": [{"$date": 9223372036854775807}, 1]}"#, "out of range");
        fails(r#"{"$subtract": [5, {"$date": 1}]}"#, "needs numbers, not date");
    }

    #[test]
    fn subtract_and_multiply() {
        is(r#"{"$subtract": [10, 4]}"#, "6");
        is(r#"{"$subtract": [10, 4.5]}"#, "5.5");
        is(r#"{"$subtract": [null, 1]}"#, "null");
        assert!(
            matches!(
                eval(r#"{"$subtract": [-9223372036854775807, 9223372036854775807]}"#),
                Value::Float(_)
            )
        );
        is(r#"{"$multiply": [3, 4]}"#, "12");
        is(r#"{"$multiply": [2, 0.5, 4]}"#, "4.0");
        is(r#"{"$multiply": [2, null]}"#, "null");
        assert!(matches!(eval(r#"{"$multiply": [4611686018427387904, 4]}"#), Value::Float(_)));
        fails(r#"{"$multiply": [1e200, 1e200]}"#, "not finite");
        fails(r#"{"$subtract": [1]}"#, "takes 2 arguments");
    }

    #[test]
    fn divide_and_mod() {
        is(r#"{"$divide": [10, 4]}"#, "2.5");
        assert!(matches!(eval(r#"{"$divide": [10, 2]}"#), Value::Float(_)));
        is(r#"{"$divide": [null, 2]}"#, "null");
        fails(r#"{"$divide": [1, 0]}"#, "$divide can't divide by zero");
        fails(r#"{"$divide": [1, 0.0]}"#, "by zero");
        is(r#"{"$mod": [7, 3]}"#, "1");
        is(r#"{"$mod": [-7, 3]}"#, "-1");
        is(r#"{"$mod": [7, -3]}"#, "1");
        is(r#"{"$mod": [7.5, 2]}"#, "1.5");
        is(r#"{"$mod": [-9223372036854775808, -1]}"#, "0");
        fails(r#"{"$mod": [7, 0]}"#, "$mod can't divide by zero");
        fails(r#"{"$mod": ["a", 2]}"#, "needs numbers");
    }

    #[test]
    fn rounding() {
        is(r#"{"$round": [2.5]}"#, "2.0");
        is(r#"{"$round": [3.5]}"#, "4.0");
        is(r#"{"$round": [-2.5]}"#, "-2.0");
        is(r#"{"$round": [1.2345, 2]}"#, "1.23");
        is(r#"{"$round": [1234.5678, -2]}"#, "1200.0");
        is(r#"{"$round": [1234, -2]}"#, "1200");
        is(r#"{"$round": [1250, -2]}"#, "1200");
        is(r#"{"$round": [1350, -2]}"#, "1400");
        is(r#"{"$round": [-1250, -2]}"#, "-1200");
        is(r#"{"$round": [7, 3]}"#, "7");
        is(r#"{"$round": [null]}"#, "null");
        is(r#"{"$round": 5.5}"#, "6.0");
        fails(r#"{"$round": [1, 101]}"#, "from -20 to 100");
        fails(r#"{"$round": [1, 1.5]}"#, "from -20 to 100");
        fails(r#"{"$round": ["a"]}"#, "needs numbers");
        assert!(matches!(eval(r#"{"$round": [9223372036854775807, -19]}"#), Value::Float(_)));
    }

    #[test]
    fn floor_ceil_and_abs() {
        is(r#"{"$floor": 2.7}"#, "2.0");
        is(r#"{"$floor": -2.1}"#, "-3.0");
        is(r#"{"$floor": 4}"#, "4");
        is(r#"{"$ceil": 2.1}"#, "3.0");
        is(r#"{"$ceil": -2.7}"#, "-2.0");
        is(r#"{"$ceil": 4}"#, "4");
        is(r#"{"$abs": -3}"#, "3");
        is(r#"{"$abs": -3.5}"#, "3.5");
        is(r#"{"$abs": null}"#, "null");
        assert!(matches!(eval(r#"{"$abs": -9223372036854775808}"#), Value::Float(_)));
        fails(r#"{"$abs": "x"}"#, "needs numbers");
        fails(r#"{"$floor": [1, 2]}"#, "takes 1 arguments");
    }

    #[test]
    fn strings() {
        is(r#"{"$concat": ["a", "b", "c"]}"#, r#""abc""#);
        is(r#"{"$concat": ["a", null]}"#, "null");
        is(r#"{"$concat": ["a", "$missing"]}"#, "null");
        is(r#"{"$concat": "solo"}"#, r#""solo""#);
        fails(r#"{"$concat": ["a", 1]}"#, "$concat needs strings, not int");
        is(r#"{"$toUpper": "abc"}"#, r#""ABC""#);
        is(r#"{"$toLower": "ÀBC"}"#, r#""àbc""#);
        is(r#"{"$toUpper": null}"#, r#""""#);
        is(r#"{"$toUpper": "$missing"}"#, r#""""#);
        fails(r#"{"$toUpper": 5}"#, "needs a string");
        is(r#"{"$strLenCP": "héllo"}"#, "5");
        is(r#"{"$strLenCP": ""}"#, "0");
        fails(r#"{"$strLenCP": null}"#, "needs a string");
        is(r#"{"$substrCP": ["héllo", 1, 3]}"#, r#""éll""#);
        is(r#"{"$substrCP": ["abc", 1, 100]}"#, r#""bc""#);
        is(r#"{"$substrCP": ["abc", 5, 2]}"#, r#""""#);
        is(r#"{"$substrCP": ["abc", 1, -1]}"#, r#""bc""#);
        is(r#"{"$substrCP": [null, 0, 2]}"#, r#""""#);
        fails(r#"{"$substrCP": ["abc", -1, 2]}"#, "before the first");
        fails(r#"{"$substrCP": ["abc", "a", 2]}"#, "whole number start");
        fails(r#"{"$substrCP": [1, 0, 2]}"#, "needs a string");
    }

    #[test]
    fn arrays() {
        is(r#"{"$size": [[1, 2, 3]]}"#, "3");
        is(r#"{"$size": "$a"}"#, "3");
        fails(r#"{"$size": "$n"}"#, "$size needs an array");
        fails(r#"{"$size": "$missing"}"#, "needs an array, not null");
        is(r#"{"$arrayElemAt": ["$a", 0]}"#, "1");
        is(r#"{"$arrayElemAt": ["$a", -1]}"#, "3");
        is(r#"{"$arrayElemAt": ["$a", 2.0]}"#, "3");
        is(r#"{"$isArray": "$a"}"#, "true");
        is(r#"{"$isArray": "$n"}"#, "false");
        is(r#"{"$isArray": "$missing"}"#, "false");
        is(r#"{"$arrayElemAt": [null, 0]}"#, "null");
        is(r#"{"$arrayElemAt": ["$a", null]}"#, "null");
        fails(r#"{"$arrayElemAt": ["$a", 0.5]}"#, "whole number");
        fails(r#"{"$arrayElemAt": ["$s", 0]}"#, "needs an array");
        let doc = r#"{"a":[1,2,3]}"#;
        let at = |index: &str| {
            let expr = format!(r#"{{"$arrayElemAt": ["$a", {}]}}"#, index);
            json(&eval_on(&expr, doc).unwrap().unwrap())
        };
        assert_eq!(at("3"), "null");
        assert_eq!(at("-4"), "null");
        assert_eq!(at("-3"), "1");
        assert_eq!(at("-9223372036854775808"), "null");
    }

    #[test]
    fn comparisons_use_the_sort_order() {
        is(r#"{"$eq": [1, 1.0]}"#, "true");
        is(r#"{"$eq": ["a", "a"]}"#, "true");
        is(r#"{"$eq": [[1, 2], [1, 2.0]]}"#, "true");
        is(r#"{"$eq": [{"a": 1, "b": 2}, {"b": 2, "a": 1}]}"#, "true");
        is(r#"{"$ne": [1, 2]}"#, "true");
        is(r#"{"$gt": [2, 1]}"#, "true");
        is(r#"{"$gt": [1, 1]}"#, "false");
        is(r#"{"$gte": [1, 1]}"#, "true");
        is(r#"{"$lt": [1, 2.5]}"#, "true");
        is(r#"{"$lte": [3, 2]}"#, "false");
        is(r#"{"$gt": ["a", 5]}"#, "true");
        is(r#"{"$lt": [null, 0]}"#, "true");
        is(r#"{"$eq": ["$missing", null]}"#, "true");
        is(r#"{"$lt": [{"$date": 1}, {"$date": 2}]}"#, "true");
        fails(r#"{"$eq": [1]}"#, "takes 2 arguments");
    }

    #[test]
    fn logic_follows_truthiness() {
        is(r#"{"$and": [1, "x", [], {}]}"#, "true");
        is(r#"{"$and": [1, 0]}"#, "false");
        is(r#"{"$and": [true, null]}"#, "false");
        is(r#"{"$and": []}"#, "true");
        is(r#"{"$or": [0, null, false, 0.0, "$missing"]}"#, "false");
        is(r#"{"$or": [0, "x"]}"#, "true");
        is(r#"{"$or": []}"#, "false");
        is(r#"{"$not": [true]}"#, "false");
        is(r#"{"$not": 0}"#, "true");
        is(r#"{"$not": "$missing"}"#, "true");
        is(r#"{"$and": [false, {"$divide": [1, 0]}]}"#, "false");
        is(r#"{"$or": [true, {"$divide": [1, 0]}]}"#, "true");
    }

    #[test]
    fn cond_both_forms_and_if_null() {
        is(r#"{"$cond": [true, "yes", "no"]}"#, r#""yes""#);
        is(r#"{"$cond": [0, "yes", "no"]}"#, r#""no""#);
        is(r#"{"$cond": {"if": {"$gt": [5, 2]}, "then": "big", "else": "small"}}"#, r#""big""#);
        is(r#"{"$cond": [true, 1, {"$divide": [1, 0]}]}"#, "1");
        assert!(eval_on(r#"{"$cond": [false, 1, "$missing"]}"#, "{}").unwrap().is_none());
        fails(r#"{"$cond": [1, 2]}"#, "$cond takes");
        fails(r#"{"$cond": {"if": 1, "then": 2}}"#, "$cond takes");
        fails(r#"{"$cond": {"if": 1, "then": 2, "other": 3}}"#, "$cond takes");
        fails(r#"{"$cond": 5}"#, "$cond takes");
        is(r#"{"$ifNull": [null, "x"]}"#, r#""x""#);
        is(r#"{"$ifNull": ["$missing", 7]}"#, "7");
        is(r#"{"$ifNull": [0, 7]}"#, "0");
        is(r#"{"$ifNull": [null, null, 3]}"#, "3");
        assert!(eval_on(r#"{"$ifNull": [null, "$missing"]}"#, "{}").unwrap().is_none());
        fails(r#"{"$ifNull": [1]}"#, "at least 2");
    }

    #[test]
    fn in_and_type() {
        is(r#"{"$in": [2, [1, 2, 3]]}"#, "true");
        is(r#"{"$in": [2.0, [1, 2, 3]]}"#, "true");
        is(r#"{"$in": [5, [1, 2, 3]]}"#, "false");
        is(r#"{"$in": ["x", "$a"]}"#, "false");
        is(r#"{"$in": [null, [null]]}"#, "true");
        fails(r#"{"$in": [1, 5]}"#, "an array as its second argument");
        fails(r#"{"$in": [1, "$missing"]}"#, "array");
        for (expr, name) in [
            ("null", "null"),
            ("true", "bool"),
            ("1", "int"),
            ("1.5", "double"),
            (r#""s""#, "string"),
            ("[[]]", "array"),
            ("{}", "object"),
            (r#"{"$date": 1}"#, "date"),
            (r#"{"$oid": "000000000000000000000000"}"#, "objectId"),
            (r#""$missing""#, "missing"),
        ] {
            is(&format!(r#"{{"$type": {}}}"#, expr), &format!("{:?}", name));
        }
    }

    #[test]
    fn bad_expressions() {
        fails(r#"{"$nope": 1}"#, "unknown expression operator $nope");
        fails(r#"{"$add": [1], "x": 1}"#, "no other fields");
        fails(r#"{"x": 1, "$add": [1]}"#, "no other fields");
        fails(r#"{"a.b": 1}"#, "not allowed as a field name");
        fails(r#"{"": 1}"#, "not allowed as a field name");
        fails(r#"{"a": {"$nope": 1}}"#, "unknown expression operator");
        fails(r#"["$$bad"]"#, "unknown variable");
    }

    #[test]
    fn nesting_is_bounded() {
        let nest = |levels: usize| {
            let mut value = Value::Int(1);
            for _ in 0..levels {
                value = Value::Array(vec![value]);
            }
            value
        };
        assert!(Expr::compile(&nest(99)).is_ok());
        assert_eq!(
            Expr::compile(&nest(200))
                .err()
                .map(|e| e.code()),
            Some("limit")
        );
    }

    #[test]
    fn expressions_read_the_document() {
        let doc = r#"{"price": 4, "qty": 3, "name": "pen", "tags": ["a", "b"]}"#;
        let get = |expr: &str| json(&eval_on(expr, doc).unwrap().unwrap());
        assert_eq!(get(r#"{"$multiply": ["$price", "$qty"]}"#), "12");
        assert_eq!(get(r#"{"$concat": ["$name", "-", {"$toUpper": "$name"}]}"#), r#""pen-PEN""#);
        assert_eq!(get(r#"{"$size": "$tags"}"#), "2");
        assert_eq!(get(r#"{"$cond": [{"$gte": ["$qty", 3]}, "bulk", "single"]}"#), r#""bulk""#);
        assert_eq!(
            get(r#"{"total": {"$add": ["$price", 1]}, "tags": ["$name", "$qty"]}"#),
            r#"{"tags":["pen",3],"total":5}"#
        );
    }
}
