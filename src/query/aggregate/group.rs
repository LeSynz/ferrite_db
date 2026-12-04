use std::borrow::Cow;
use std::collections::{ HashMap, HashSet };

use super::Docs;
use super::expr::{ Expr, Num };
use super::keys::{ Budget, cost, encode_key };
use crate::document::document::Document;
use crate::document::value::Value;
use crate::error::Error;

pub struct Group {
    id: Expr,
    fields: Vec<(String, Accumulator)>,
}

struct Accumulator {
    kind: Kind,
    expr: Expr,
}

#[derive(Clone, Copy)]
enum Kind {
    Sum,
    Avg,
    Min,
    Max,
    First,
    Last,
    Push,
    AddToSet,
    Count,
}

pub(super) enum State {
    Sum(Num),
    Avg(Num, i64),
    Best(Option<Value>, bool),
    Single(Option<Value>, bool),
    List(Vec<Value>),
    Set(Vec<Value>, HashSet<Vec<u8>>),
    Count(i64),
}

const GROUP_SIZE: usize = 96;

impl Group {
    pub fn parse(spec: &Value) -> Result<Group, Error> {
        let Value::Document(spec) = spec else {
            return Err(Error::invalid("$group takes a document"));
        };
        let Some(id) = spec.fields.get("_id") else {
            return Err(Error::invalid("$group needs an _id, null to put everything in one group"));
        };
        Ok(Group { id: Expr::compile(id)?, fields: accumulators(spec)? })
    }

    // the output of $bucket and $bucketAuto, which have no _id of their own and count by default
    pub fn output(spec: Option<&Value>) -> Result<Group, Error> {
        let fields = match spec {
            None => {
                let one = Accumulator { kind: Kind::Sum, expr: Expr::Literal(Value::Int(1)) };
                vec![(String::from("count"), one)]
            }
            Some(Value::Document(spec)) if !spec.fields.contains_key("_id") => accumulators(spec)?,
            Some(_) => {
                return Err(Error::invalid("output takes a document of accumulators, with no _id"));
            }
        };
        Ok(Group { id: Expr::Literal(Value::Null), fields })
    }

    pub(super) fn start(&self, budget: &mut Budget) -> Result<Vec<State>, Error> {
        budget.charge(GROUP_SIZE * (1 + self.fields.len()))?;
        Ok(
            self.fields
                .iter()
                .map(|(_, accumulator)| State::new(accumulator.kind))
                .collect()
        )
    }

    pub(super) fn add(
        &self,
        states: &mut [State],
        doc: &Document,
        budget: &mut Budget
    ) -> Result<(), Error> {
        for ((_, accumulator), state) in self.fields.iter().zip(states) {
            state.add(accumulator.expr.get(doc)?, budget)?;
        }
        Ok(())
    }

    pub(super) fn finish(&self, id: Value, states: Vec<State>) -> Result<Document, Error> {
        let mut doc = Document::new();
        doc.fields.insert("_id", id);
        for ((name, _), state) in self.fields.iter().zip(states) {
            doc.fields.insert(name.as_str(), state.finish()?);
        }
        Ok(doc)
    }

    pub fn counting(id: &Value) -> Result<Group, Error> {
        let count = Accumulator { kind: Kind::Count, expr: Expr::Literal(Value::Null) };
        Ok(Group { id: Expr::compile(id)?, fields: vec![(String::from("count"), count)] })
    }

    pub fn run(&self, input: Docs<'_>, mut budget: Budget) -> Result<Vec<Document>, Error> {
        let mut at_key: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut groups: Vec<(Value, Vec<State>)> = Vec::new();
        let mut key = Vec::new();
        for item in input {
            let doc = item?;
            let id = self.id.value(&doc)?;
            key.clear();
            encode_key(&id, &mut key);
            let at = match at_key.get(key.as_slice()) {
                Some(at) => *at,
                None => {
                    let states = self.fields
                        .iter()
                        .map(|(_, accumulator)| State::new(accumulator.kind))
                        .collect();
                    budget.charge(
                        2 * key.len() + cost(&id) + GROUP_SIZE * (1 + self.fields.len())
                    )?;
                    groups.push((id.into_owned(), states));
                    at_key.insert(key.clone(), groups.len() - 1);
                    groups.len() - 1
                }
            };
            for ((_, accumulator), state) in self.fields.iter().zip(&mut groups[at].1) {
                state.add(accumulator.expr.get(&doc)?, &mut budget)?;
            }
        }

        let mut out = Vec::with_capacity(groups.len());
        for (id, states) in groups {
            let mut doc = Document::new();
            doc.fields.insert("_id", id);
            for ((name, _), state) in self.fields.iter().zip(states) {
                doc.fields.insert(name.as_str(), state.finish()?);
            }
            out.push(doc);
        }
        Ok(out)
    }
}

fn accumulators(spec: &Document) -> Result<Vec<(String, Accumulator)>, Error> {
    let mut fields = Vec::new();
    for (name, accumulator) in &spec.fields {
        if name == "_id" {
            continue;
        }
        if name.is_empty() || name.contains('.') || name.starts_with('$') {
            return Err(Error::invalid(format!("{:?} is not allowed as a field name", name)));
        }
        fields.push((name.to_string(), accumulator_from(name, accumulator)?));
    }
    Ok(fields)
}

fn accumulator_from(name: &str, spec: &Value) -> Result<Accumulator, Error> {
    let wrong = || {
        Error::invalid(
            format!("{} in $group needs one accumulator, like {{\"$sum\": \"$x\"}}", name)
        )
    };
    let Value::Document(spec) = spec else {
        return Err(wrong());
    };
    let mut entries = spec.fields.iter();
    let (Some((operator, argument)), None) = (entries.next(), entries.next()) else {
        return Err(wrong());
    };
    let kind = match operator {
        "$sum" => Kind::Sum,
        "$avg" => Kind::Avg,
        "$min" => Kind::Min,
        "$max" => Kind::Max,
        "$first" => Kind::First,
        "$last" => Kind::Last,
        "$push" => Kind::Push,
        "$addToSet" => Kind::AddToSet,
        "$count" => {
            if !matches!(argument, Value::Document(empty) if empty.fields.is_empty()) {
                return Err(Error::invalid("the $count accumulator takes {}"));
            }
            Kind::Count
        }
        other => {
            return Err(Error::invalid(format!("unknown accumulator {}", other)));
        }
    };
    Ok(Accumulator { kind, expr: Expr::compile(argument)? })
}

impl State {
    fn new(kind: Kind) -> State {
        match kind {
            Kind::Sum => State::Sum(Num::Int(0)),
            Kind::Avg => State::Avg(Num::Int(0), 0),
            Kind::Min => State::Best(None, false),
            Kind::Max => State::Best(None, true),
            Kind::First => State::Single(None, false),
            Kind::Last => State::Single(None, true),
            Kind::Push => State::List(Vec::new()),
            Kind::AddToSet => State::Set(Vec::new(), HashSet::new()),
            Kind::Count => State::Count(0),
        }
    }

    fn add(&mut self, value: Option<Cow<Value>>, budget: &mut Budget) -> Result<(), Error> {
        match self {
            State::Count(n) => {
                *n += 1;
            }
            State::Sum(total) => {
                if let Some(n) = value.as_deref().and_then(Num::of) {
                    *total = total.add(n);
                }
            }
            State::Avg(total, count) => {
                if let Some(n) = value.as_deref().and_then(Num::of) {
                    *total = total.add(n);
                    *count += 1;
                }
            }
            State::Best(best, highest) => {
                let Some(value) = value.filter(|value| !matches!(**value, Value::Null)) else {
                    return Ok(());
                };
                let replaces = best.as_ref().is_none_or(|held| {
                    let order = value.sort_cmp(held);
                    if *highest {
                        order.is_gt()
                    } else {
                        order.is_lt()
                    }
                });
                if replaces {
                    if best.is_none() {
                        budget.charge(cost(&value))?;
                    }
                    *best = Some(value.into_owned());
                }
            }
            State::Single(held, last) => {
                if held.is_none() {
                    budget.charge(value.as_deref().map_or(0, cost))?;
                }
                if held.is_none() || *last {
                    *held = Some(value.map_or(Value::Null, Cow::into_owned));
                }
            }
            State::List(items) => {
                if let Some(value) = value {
                    budget.charge(cost(&value))?;
                    items.push(value.into_owned());
                }
            }
            State::Set(items, seen) => {
                if let Some(value) = value {
                    let mut key = Vec::new();
                    encode_key(&value, &mut key);
                    if !seen.contains(&key) {
                        budget.charge(cost(&value) + 2 * key.len())?;
                        seen.insert(key);
                        items.push(value.into_owned());
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Value, Error> {
        match self {
            State::Count(n) => Ok(Value::Int(n)),
            State::Sum(total) => total.value("$sum"),
            State::Avg(_, 0) => Ok(Value::Null),
            State::Avg(total, count) => Num::Float(total.float() / (count as f64)).value("$avg"),
            State::Best(held, _) | State::Single(held, _) => Ok(held.unwrap_or(Value::Null)),
            State::List(items) | State::Set(items, _) => Ok(Value::Array(items)),
        }
    }
}
