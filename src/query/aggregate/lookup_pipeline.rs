use std::borrow::Cow;

use super::expr::{ Expr, bind, check_variable };
use super::keys::{ check_size, document_cost };
use super::stages::{ check_path, set, text };
use super::{ Docs, Pipeline, named, run };
use crate::document::document::Document;
use crate::document::value::Value;
use crate::engine::database::Database;
use crate::error::Error;

// $lookup with a pipeline, run on the other collection for each document. `let` gives it values from that document, as $$name
pub struct PipelineLookup {
    from: String,
    as_field: String,
    lets: Vec<(String, Expr)>,
    spec: Value,
    // checked with empty variables, and what runs when there are none
    checked: Pipeline,
}

impl PipelineLookup {
    pub fn parse(spec: &Document) -> Result<PipelineLookup, Error> {
        const STAGE: &str = "$lookup";
        for name in spec.fields.keys() {
            if !["from", "as", "pipeline", "let"].contains(&name) {
                return Err(
                    Error::invalid(
                        format!(
                            "{:?} is not supported in $lookup with a pipeline, only from, as, let and pipeline",
                            name
                        )
                    )
                );
            }
        }
        let Some(pipeline) = spec.fields.get("pipeline") else {
            return Err(Error::invalid("$lookup with let needs a pipeline"));
        };
        let from = text(STAGE, spec, "from")?.to_string();
        let as_field = text(STAGE, spec, "as")?.to_string();
        check_path(&as_field)?;

        let mut lets = Vec::new();
        match spec.fields.get("let") {
            None => {}
            Some(Value::Document(vars)) => {
                for (name, value) in &vars.fields {
                    check_variable(name)?;
                    lets.push((name.to_string(), Expr::compile(value)?));
                }
            }
            Some(_) => {
                return Err(Error::invalid("let in $lookup takes a document of expressions"));
            }
        }

        // checked once with empty variables so a mistake is found before any document is read
        let empty: Vec<(String, Value)> = lets
            .iter()
            .map(|(name, _)| (name.clone(), Value::Null))
            .collect();
        let checked = Pipeline::nested(&bind_stages(pipeline, &empty))?;
        Ok(PipelineLookup { from, as_field, lets, spec: pipeline.clone(), checked })
    }

    pub fn from(&self) -> &str {
        &self.from
    }

    pub fn pipeline(&self) -> &Pipeline {
        &self.checked
    }

    pub fn apply<'a>(&'a self, input: Docs<'a>, db: &'a Database) -> Docs<'a> {
        Box::new(
            input.map(move |item| {
                item.and_then(|doc| self.join(doc, db).map_err(|e| named("$lookup", e)))
            })
        )
    }

    fn join<'a>(&self, doc: Cow<'a, Document>, db: &Database) -> Result<Cow<'a, Document>, Error> {
        let mut vars = Vec::with_capacity(self.lets.len());
        for (name, expr) in &self.lets {
            vars.push((name.clone(), expr.value(&doc)?.into_owned()));
        }
        let bound;
        let pipeline = if self.lets.is_empty() {
            &self.checked
        } else {
            bound = Pipeline::nested(&bind_stages(&self.spec, &vars))?;
            &bound
        };

        let found = run(db, &self.from, pipeline, |docs| {
            let mut size = 0;
            let mut found = Vec::new();
            for item in docs {
                let doc = item?.into_owned();
                size += document_cost(&doc);
                check_size(size)?;
                found.push(Value::Document(doc));
            }
            Ok::<_, Error>(found)
        })??;
        let mut out = doc.into_owned();
        set(&mut out, &self.as_field, Value::Array(found))?;
        Ok(Cow::Owned(out))
    }
}

// $$name is only read where a stage takes an expression. In the filter of a $match, a field name, a collection name or a sort key it is just text
fn bind_stages(pipeline: &Value, vars: &[(String, Value)]) -> Value {
    let Value::Array(stages) = pipeline else {
        return pipeline.clone();
    };
    Value::Array(
        stages
            .iter()
            .map(|stage| bind_stage(stage, vars))
            .collect()
    )
}

fn bind_stage(stage: &Value, vars: &[(String, Value)]) -> Value {
    let Value::Document(stage) = stage else {
        return stage.clone();
    };
    let mut out = Document::new();
    for (name, spec) in &stage.fields {
        let bound = match (name, spec) {
            ("$match", Value::Document(filter)) => {
                let mut filter = filter.clone();
                if let Some(expr) = filter.fields.get("$expr") {
                    let expr = bind(expr, vars);
                    filter.fields.insert("$expr", expr);
                }
                Value::Document(filter)
            }
            ("$lookup", Value::Document(lookup)) => bind_lookup(lookup, vars),
            ("$graphLookup", Value::Document(graph)) => {
                let mut graph = graph.clone();
                if let Some(start) = graph.fields.get("startWith") {
                    let start = bind(start, vars);
                    graph.fields.insert("startWith", start);
                }
                Value::Document(graph)
            }
            ("$facet", Value::Document(branches)) => {
                let mut out = Document::new();
                for (branch, pipeline) in &branches.fields {
                    out.fields.insert(branch, bind_stages(pipeline, vars));
                }
                Value::Document(out)
            }
            | ("$sort" | "$skip" | "$limit" | "$count" | "$unset" | "$unwind", _)
            | ("$out" | "$merge", _) => spec.clone(),
            _ => bind(spec, vars),
        };
        out.fields.insert(name, bound);
    }
    Value::Document(out)
}

// a $lookup inside: its own `let` reads the variables around it, and its pipeline reads those and its own
fn bind_lookup(lookup: &Document, vars: &[(String, Value)]) -> Value {
    let mut out = lookup.clone();
    let mut inner: Vec<(String, Value)> = vars.to_vec();
    if let Some(lets) = lookup.fields.get("let") {
        out.fields.insert("let", bind(lets, vars));
        if let Value::Document(lets) = lets {
            inner.retain(|(name, _)| !lets.fields.contains_key(name));
        }
    }
    if let Some(pipeline) = lookup.fields.get("pipeline") {
        out.fields.insert("pipeline", bind_stages(pipeline, &inner));
    }
    Value::Document(out)
}
