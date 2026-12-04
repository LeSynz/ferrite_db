use std::borrow::Cow;
use std::collections::HashSet;

use super::Docs;
use super::expr::Expr;
use super::keys::{ check_size, document_cost, encode_key };
use super::stages::{ by_id, check_path, in_filter, set, text };
use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::engine::collection::Collection;
use crate::engine::database::Database;
use crate::error::Error;
use crate::query::filter::validate;
use crate::query::find::FindOptions;

// each level is a search of the other collection, so a long chain is cut off
const DEPTH_MAX: usize = 100;

// $graphLookup: from the documents that startWith finds, the documents they point to, and so on
pub struct GraphLookup {
    from: String,
    start: Expr,
    connect_from: String,
    connect_to: String,
    as_field: String,
    max_depth: Option<usize>,
    depth_field: Option<String>,
    restrict: Option<Document>,
}

impl GraphLookup {
    pub fn from(&self) -> &str {
        &self.from
    }

    pub fn parse(spec: &Value) -> Result<GraphLookup, Error> {
        const STAGE: &str = "$graphLookup";
        let Value::Document(spec) = spec else {
            return Err(Error::invalid("$graphLookup takes a document"));
        };
        let known = [
            "from",
            "startWith",
            "connectFromField",
            "connectToField",
            "as",
            "maxDepth",
            "depthField",
            "restrictSearchWithMatch",
        ];
        for name in spec.fields.keys() {
            if !known.contains(&name) {
                return Err(Error::invalid(format!("{:?} is not an option of $graphLookup", name)));
            }
        }
        let Some(start) = spec.fields.get("startWith") else {
            return Err(Error::invalid("$graphLookup needs startWith"));
        };
        let max_depth = match spec.fields.get("maxDepth") {
            None => None,
            Some(Value::Int(n)) if *n >= 0 && (*n as usize) <= DEPTH_MAX => Some(*n as usize),
            Some(_) => {
                return Err(
                    Error::invalid(
                        format!("maxDepth is a whole number from 0 to {}", DEPTH_MAX)
                    )
                );
            }
        };
        let depth_field = match spec.fields.get("depthField") {
            None => None,
            Some(Value::String(field)) => {
                check_path(field)?;
                Some(field.clone())
            }
            Some(_) => {
                return Err(Error::invalid("depthField is a field name"));
            }
        };
        let restrict = match spec.fields.get("restrictSearchWithMatch") {
            None => None,
            Some(Value::Document(filter)) => {
                validate(filter)?;
                Some(filter.clone())
            }
            Some(_) => {
                return Err(Error::invalid("restrictSearchWithMatch takes a filter document"));
            }
        };
        let graph = GraphLookup {
            from: text(STAGE, spec, "from")?.to_string(),
            start: Expr::compile(start)?,
            connect_from: text(STAGE, spec, "connectFromField")?.to_string(),
            connect_to: text(STAGE, spec, "connectToField")?.to_string(),
            as_field: text(STAGE, spec, "as")?.to_string(),
            max_depth,
            depth_field,
            restrict,
        };
        check_path(&graph.connect_from)?;
        check_path(&graph.connect_to)?;
        check_path(&graph.as_field)?;
        Ok(graph)
    }

    pub fn apply<'a>(&'a self, input: Docs<'a>, db: &'a Database) -> Docs<'a> {
        Box::new(
            input.map(move |item| {
                item.and_then(|doc| self.join(doc, db).map_err(|e| super::named("$graphLookup", e)))
            })
        )
    }

    fn join<'a>(&self, doc: Cow<'a, Document>, db: &Database) -> Result<Cow<'a, Document>, Error> {
        let mut asked = HashSet::new();
        let first = match self.start.value(&doc)?.into_owned() {
            Value::Array(items) => items,
            other => vec![other],
        };
        let mut frontier = not_asked(first, &mut asked);
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        let mut size = 0;
        let mut depth = 0;
        while !frontier.is_empty() {
            if self.max_depth.is_some_and(|most| depth > most) {
                break;
            }
            if depth > DEPTH_MAX {
                return Err(
                    Error::limit(
                        format!(
                            "went more than {} levels deep, give a maxDepth to stop earlier",
                            DEPTH_MAX
                        )
                    )
                );
            }
            let level = db.collection_with(&self.from, |other| {
                self.level(other, &frontier, depth, &mut seen, &mut size)
            })?;
            let mut next = Vec::new();
            for hit in level {
                for value in hit.resolve(&self.connect_from) {
                    match value {
                        Value::Array(items) => next.extend(items.iter().cloned()),
                        other => next.push(other.clone()),
                    }
                }
                found.push(Value::Document(hit));
            }
            frontier = not_asked(next, &mut asked);
            depth += 1;
        }
        let mut out = doc.into_owned();
        set(&mut out, &self.as_field, Value::Array(found))?;
        Ok(Cow::Owned(out))
    }

    // the documents of one level that no earlier level found, in the order of their ids
    fn level(
        &self,
        other: Option<&Collection>,
        frontier: &[Value],
        depth: usize,
        seen: &mut HashSet<ObjectId>,
        size: &mut usize
    ) -> Result<Vec<Document>, Error> {
        let Some(other) = other else {
            return Ok(Vec::new());
        };
        let values: Vec<&Value> = frontier.iter().collect();
        let reached = in_filter(&self.connect_to, &values);
        let filter = match &self.restrict {
            Some(restrict) => {
                let both = vec![Value::Document(reached), Value::Document(restrict.clone())];
                Document::from_pairs(vec![("$and", Value::Array(both))])
            }
            None => reached,
        };
        let mut hits = other.find(&filter, &FindOptions::default())?;
        hits.sort_by(|a, b| by_id(a, b));

        let mut level = Vec::new();
        for hit in hits {
            let Some(Value::ObjectId(id)) = hit.fields.get("_id") else {
                continue;
            };
            if !seen.insert(*id) {
                continue;
            }
            *size += document_cost(hit);
            check_size(*size)?;
            let mut hit = hit.clone();
            if let Some(field) = &self.depth_field {
                set(&mut hit, field, Value::Int(depth as i64))?;
            }
            level.push(hit);
        }
        Ok(level)
    }
}

fn not_asked(values: Vec<Value>, asked: &mut HashSet<Vec<u8>>) -> Vec<Value> {
    let mut key = Vec::new();
    values
        .into_iter()
        .filter(|value| {
            key.clear();
            encode_key(value, &mut key);
            asked.insert(key.clone())
        })
        .collect()
}
