use std::cmp::Ordering;

use super::Docs;
use super::expr::{ Expr, type_name };
use super::group::{ Group, State };
use super::keys::{ Budget, cost, document_cost };
use crate::document::document::Document;
use crate::document::value::Value;
use crate::error::Error;

fn known(spec: &Document, stage: &str, names: &[&str]) -> Result<(), Error> {
    for name in spec.fields.keys() {
        if !names.contains(&name) {
            return Err(Error::invalid(format!("{:?} is not an option of {}", name, stage)));
        }
    }
    Ok(())
}

fn group_by(spec: &Document, stage: &str) -> Result<Expr, Error> {
    match spec.fields.get("groupBy") {
        Some(by) => Expr::compile(by),
        None => Err(Error::invalid(format!("{} needs groupBy", stage))),
    }
}

// all numbers are one kind, as they compare with each other
fn kind(value: &Value) -> &'static str {
    match value {
        Value::Int(_) | Value::Float(_) => "number",
        other => type_name(other),
    }
}

fn id_of(doc: &Document) -> &Value {
    doc.fields.get("_id").unwrap_or(&Value::Null)
}

pub struct Bucket {
    by: Expr,
    boundaries: Vec<Value>,
    default: Option<Value>,
    output: Group,
}

impl Bucket {
    pub fn parse(spec: &Value) -> Result<Bucket, Error> {
        let Value::Document(spec) = spec else {
            return Err(Error::invalid("$bucket takes a document"));
        };
        known(spec, "$bucket", &["groupBy", "boundaries", "default", "output"])?;
        let Some(Value::Array(boundaries)) = spec.fields.get("boundaries") else {
            return Err(Error::invalid("$bucket needs boundaries, a list of values"));
        };
        if boundaries.len() < 2 {
            return Err(Error::invalid("$bucket needs at least two boundaries"));
        }
        for bound in boundaries {
            if matches!(bound, Value::Null | Value::Array(_) | Value::Document(_)) {
                return Err(Error::invalid("a boundary is a number, string, date, id or boolean"));
            }
        }
        for pair in boundaries.windows(2) {
            if kind(&pair[0]) != kind(&pair[1]) {
                return Err(Error::invalid("the boundaries must all be of one type"));
            }
            if pair[0].sort_cmp(&pair[1]) != Ordering::Less {
                return Err(Error::invalid("the boundaries must be in ascending order"));
            }
        }
        let default = spec.fields.get("default").cloned();
        if let Some(default) = &default {
            let inside =
                default.sort_cmp(&boundaries[0]).is_ge() &&
                default.sort_cmp(&boundaries[boundaries.len() - 1]).is_lt();
            if inside {
                return Err(Error::invalid("the default must be outside the boundaries"));
            }
        }
        Ok(Bucket {
            by: group_by(spec, "$bucket")?,
            boundaries: boundaries.clone(),
            default,
            output: Group::output(spec.fields.get("output"))?,
        })
    }

    pub fn run(&self, input: Docs<'_>, mut budget: Budget) -> Result<Vec<Document>, Error> {
        // one slot for each bucket, and the last one for the default
        let mut slots: Vec<Option<Vec<State>>> = self.boundaries.iter().map(|_| None).collect();
        for item in input {
            let doc = item?;
            let at = self.slot(&*self.by.value(&doc)?)?;
            if slots[at].is_none() {
                slots[at] = Some(self.output.start(&mut budget)?);
            }
            if let Some(states) = &mut slots[at] {
                self.output.add(states, &doc, &mut budget)?;
            }
        }

        let mut out = Vec::new();
        for (at, states) in slots.into_iter().enumerate() {
            let Some(states) = states else {
                continue;
            };
            let id = if at + 1 < self.boundaries.len() {
                self.boundaries[at].clone()
            } else {
                self.default.clone().unwrap_or(Value::Null)
            };
            out.push(self.output.finish(id, states)?);
        }
        out.sort_by(|a, b| id_of(a).sort_cmp(id_of(b)));
        Ok(out)
    }

    fn slot(&self, value: &Value) -> Result<usize, Error> {
        let last = self.boundaries.len();
        let passed = self.boundaries.partition_point(|bound| bound.sort_cmp(value).is_le());
        if passed == 0 || passed == last {
            if self.default.is_some() {
                return Ok(last - 1);
            }
            return Err(
                Error::invalid("a value is outside the boundaries, give a default to catch those")
            );
        }
        Ok(passed - 1)
    }
}

pub struct BucketAuto {
    by: Expr,
    buckets: usize,
    output: Group,
}

impl BucketAuto {
    pub fn parse(spec: &Value) -> Result<BucketAuto, Error> {
        let Value::Document(spec) = spec else {
            return Err(Error::invalid("$bucketAuto takes a document"));
        };
        known(spec, "$bucketAuto", &["groupBy", "buckets", "output", "granularity"])?;
        if spec.fields.contains_key("granularity") {
            return Err(Error::invalid("granularity is not supported in $bucketAuto"));
        }
        let buckets = match spec.fields.get("buckets") {
            Some(Value::Int(n)) if *n >= 1 => *n as usize,
            _ => {
                return Err(
                    Error::invalid("$bucketAuto needs buckets, a whole number of at least 1")
                );
            }
        };
        Ok(BucketAuto {
            by: group_by(spec, "$bucketAuto")?,
            buckets,
            output: Group::output(spec.fields.get("output"))?,
        })
    }

    // sorted by the value, cut into buckets of about the same size, with equal values kept together
    pub fn run(&self, input: Docs<'_>, mut budget: Budget) -> Result<Vec<Document>, Error> {
        let mut held = Vec::new();
        for item in input {
            let doc = item?;
            let value = self.by.value(&doc)?.into_owned();
            budget.charge(cost(&value) + document_cost(&doc))?;
            held.push((value, doc));
        }
        held.sort_by(|a, b| a.0.sort_cmp(&b.0));

        let total = held.len();
        let wanted = self.buckets.min(total);
        let mut out = Vec::new();
        let mut start = 0;
        for at in 0..wanted {
            if start >= total {
                break;
            }
            let mut end = total;
            if at + 1 < wanted {
                end = ((at + 1) * total / wanted).max(start + 1);
                while end < total && held[end].0.equals(&held[end - 1].0) {
                    end += 1;
                }
            }
            let mut states = self.output.start(&mut budget)?;
            for (_, doc) in &held[start..end] {
                self.output.add(&mut states, doc, &mut budget)?;
            }
            let upper = if end < total { &held[end].0 } else { &held[end - 1].0 };
            let range = Document::from_pairs(
                vec![("min", held[start].0.clone()), ("max", upper.clone())]
            );
            out.push(self.output.finish(Value::Document(range), states)?);
            start = end;
        }
        Ok(out)
    }
}
