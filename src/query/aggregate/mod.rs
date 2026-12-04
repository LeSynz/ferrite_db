use std::borrow::Cow;

use crate::document::document::Document;
use crate::document::value::Value;
use crate::engine::collection::Collection;
use crate::engine::database::Database;
use crate::error::Error;
use crate::query::filter::{ Filter, validate };
use crate::query::find::{ Direction, FindOptions };

mod bucket;
mod expr;
mod facet;
mod graph;
mod group;
mod keys;
mod lookup_pipeline;
mod output;
mod stages;
#[cfg(test)]
mod tests;

use bucket::{ Bucket, BucketAuto };
use expr::{ Expr, truthy };
use facet::Facet;
use graph::GraphLookup;
use group::Group;
use keys::Budget;
use lookup_pipeline::PipelineLookup;
use stages::{ AddFields, Lookup, Project, ReplaceRoot, Sort, Unset, Unwind, sort_docs };

pub use keys::document_cost;
pub use output::{ Change, Merge, Output };

const MAX_STAGES: usize = 100;

pub type Docs<'a> = Box<dyn Iterator<Item = Result<Cow<'a, Document>, Error>> + 'a>;

pub struct Pipeline {
    lead: Document,
    options: FindOptions,
    stages: Vec<Stage>,
    output: Option<Output>,
}

enum Stage {
    Match(Document, Option<Expr>),
    Project(Project),
    AddFields(AddFields),
    Unset(Unset),
    Sort {
        keys: Vec<(String, Direction)>,
        keep: Option<usize>,
    },
    Skip(usize),
    Limit(usize),
    Count(String),
    Group(Group),
    SortByCount(Group),
    Unwind(Unwind),
    Lookup(Lookup),
    PipelineLookup(PipelineLookup),
    GraphLookup(GraphLookup),
    ReplaceRoot(ReplaceRoot),
    Facet(Facet),
    Bucket(Bucket),
    BucketAuto(BucketAuto),
    Output(Output),
}

impl Stage {
    // these take the lock of another collection, so a request has to let go of its own first
    fn reads_others(&self) -> bool {
        match self {
            Stage::Lookup(_) | Stage::PipelineLookup(_) | Stage::GraphLookup(_) => true,
            Stage::Facet(facet) => facet.reads_others(),
            _ => false,
        }
    }

    fn collect_from<'a>(&'a self, found: &mut Vec<&'a str>) {
        match self {
            Stage::Lookup(lookup) => found.push(lookup.from()),
            Stage::PipelineLookup(lookup) => {
                found.push(lookup.from());
                found.extend(lookup.pipeline().lookups());
            }
            Stage::GraphLookup(graph) => found.push(graph.from()),
            Stage::Facet(facet) => facet.collect_from(found),
            _ => {}
        }
    }
}

pub fn named(stage: &str, error: Error) -> Error {
    let message = format!("{}: {}", stage, error.message());
    match error {
        Error::BadRequest(_) => Error::BadRequest(message),
        Error::Invalid(_) => Error::Invalid(message),
        Error::Duplicate(_) => Error::Duplicate(message),
        Error::DuplicateKey(_) => Error::DuplicateKey(message),
        Error::Unauthorized(_) => Error::Unauthorized(message),
        Error::Limit(_) => Error::Limit(message),
        Error::Conflict(_) => Error::Conflict(message),
        Error::ReadOnly(_) => Error::ReadOnly(message),
        Error::Storage(_) => Error::Storage(message),
    }
}

impl Pipeline {
    // the other collections it reads, in every kind of stage and in the pipelines inside them
    pub fn lookups(&self) -> Vec<&str> {
        let mut found = Vec::new();
        for stage in &self.stages {
            stage.collect_from(&mut found);
        }
        found
    }

    pub fn parse(pipeline: Option<&Value>) -> Result<Pipeline, Error> {
        let Some(Value::Array(items)) = pipeline else {
            return Err(Error::bad_request("aggregate needs a pipeline, a list of stages"));
        };
        Pipeline::from_items(items, false)
    }

    // the pipeline of a $lookup, which is run on another collection and can't write
    fn nested(pipeline: &Value) -> Result<Pipeline, Error> {
        let Value::Array(items) = pipeline else {
            return Err(Error::invalid("a pipeline is a list of stages"));
        };
        Pipeline::from_items(items, true)
    }

    fn from_items(items: &[Value], nested: bool) -> Result<Pipeline, Error> {
        let mut stages = parse_stages(items, nested)?;
        let output = match stages.pop() {
            Some(Stage::Output(output)) => Some(output),
            Some(other) => {
                stages.push(other);
                None
            }
            None => None,
        };

        let mut rest = stages.into_iter().peekable();
        let mut options = FindOptions::default();
        let lead = match rest.next_if(|stage| matches!(stage, Stage::Match(_, None))) {
            Some(Stage::Match(filter, _)) => filter,
            _ => Document::new(),
        };
        if
            let Some(Stage::Sort { keys, .. }) = rest.next_if(|stage|
                matches!(stage, Stage::Sort { .. })
            )
        {
            options.sort = keys;
        }
        if let Some(Stage::Skip(skip)) = rest.next_if(|stage| matches!(stage, Stage::Skip(_))) {
            options.skip = skip;
        }
        if let Some(Stage::Limit(limit)) = rest.next_if(|stage| matches!(stage, Stage::Limit(_))) {
            options.limit = Some(limit);
        }
        Ok(Pipeline { lead, options, stages: rest.collect(), output })
    }

    pub fn output(&self) -> Option<&Output> {
        self.output.as_ref()
    }
}

// $out and $merge write, so they have to be the last stage, and a $lookup or $facet has none
fn parse_stages(items: &[Value], nested: bool) -> Result<Vec<Stage>, Error> {
    if items.len() > MAX_STAGES {
        return Err(Error::limit(format!("a pipeline has at most {} stages", MAX_STAGES)));
    }
    let mut stages = Vec::with_capacity(items.len());
    for item in items {
        stages.push(parse_stage(item)?);
    }
    for (at, stage) in stages.iter().enumerate() {
        if let Stage::Output(output) = stage {
            let message = if nested {
                "can't be used inside $lookup or $facet"
            } else if at + 1 < stages.len() {
                "must be the last stage"
            } else {
                continue;
            };
            return Err(named(output.name(), Error::invalid(message)));
        }
    }
    for at in 0..stages.len() {
        if let Stage::Sort { .. } = stages[at] {
            let keep = match (stages.get(at + 1), stages.get(at + 2)) {
                (Some(Stage::Limit(n)), _) => Some(*n),
                (Some(Stage::Skip(skip)), Some(Stage::Limit(n))) => Some(skip.saturating_add(*n)),
                _ => None,
            };
            if let Stage::Sort { keep: slot, .. } = &mut stages[at] {
                *slot = keep;
            }
        }
    }
    Ok(stages)
}

fn parse_stage(item: &Value) -> Result<Stage, Error> {
    let mut entries = match item {
        Value::Document(doc) => doc.fields.iter(),
        _ => {
            return Err(Error::bad_request("each stage is a document like {\"$match\": {...}}"));
        }
    };
    let (Some((name, spec)), None) = (entries.next(), entries.next()) else {
        return Err(Error::bad_request("each stage is a document with one field, the stage name"));
    };
    parse_named(name, spec).map_err(|e| named(name, e))
}

fn parse_named(name: &str, spec: &Value) -> Result<Stage, Error> {
    Ok(match name {
        "$match" => {
            let Value::Document(filter) = spec else {
                return Err(Error::invalid("$match takes a filter document"));
            };
            let mut filter = filter.clone();
            let expr = filter.fields.remove("$expr").map(|expr| Expr::compile(&expr)).transpose()?;
            validate(&filter)?;
            Stage::Match(filter, expr)
        }
        "$project" => Stage::Project(Project::parse(spec)?),
        "$addFields" | "$set" => Stage::AddFields(AddFields::parse(spec)?),
        "$unset" => Stage::Unset(Unset::parse(spec)?),
        "$sort" => Stage::Sort { keys: Sort::parse(spec)?.keys, keep: None },
        "$skip" => Stage::Skip(count(spec, 0, "$skip")?),
        "$limit" => Stage::Limit(count(spec, 1, "$limit")?),
        "$count" => {
            match spec {
                Value::String(field) if
                    !field.is_empty() &&
                    !field.contains('.') &&
                    !field.starts_with('$')
                => Stage::Count(field.clone()),
                _ => {
                    return Err(Error::invalid("$count takes the name of the field for the count"));
                }
            }
        }
        "$group" => Stage::Group(Group::parse(spec)?),
        "$sortByCount" => Stage::SortByCount(Group::counting(spec)?),
        "$unwind" => Stage::Unwind(Unwind::parse(spec)?),
        "$lookup" => {
            match spec {
                Value::Document(doc) if
                    doc.fields.contains_key("pipeline") ||
                    doc.fields.contains_key("let")
                => Stage::PipelineLookup(PipelineLookup::parse(doc)?),
                _ => Stage::Lookup(Lookup::parse(spec)?),
            }
        }
        "$graphLookup" => Stage::GraphLookup(GraphLookup::parse(spec)?),
        "$facet" => Stage::Facet(Facet::parse(spec)?),
        "$bucket" => Stage::Bucket(Bucket::parse(spec)?),
        "$bucketAuto" => Stage::BucketAuto(BucketAuto::parse(spec)?),
        "$out" => Stage::Output(Output::parse_out(spec)?),
        "$merge" => Stage::Output(Output::parse_merge(spec)?),
        "$replaceRoot" => Stage::ReplaceRoot(ReplaceRoot::parse("$replaceRoot", spec)?),
        "$replaceWith" => Stage::ReplaceRoot(ReplaceRoot::parse("$replaceWith", spec)?),
        other => {
            return Err(Error::invalid(format!("{} is not a supported pipeline stage", other)));
        }
    })
}

fn count(spec: &Value, least: i64, stage: &str) -> Result<usize, Error> {
    match spec {
        Value::Int(n) if *n >= least => Ok(*n as usize),
        _ => Err(Error::invalid(format!("{} takes a whole number of at least {}", stage, least))),
    }
}

// $lookup, $graphLookup and a $facet with one of them read another collection, so the output is copied and the lock dropped first: a request never holds two collection locks
pub fn run<R>(
    db: &Database,
    collection: &str,
    pipeline: &Pipeline,
    finish: impl FnOnce(Docs<'_>) -> R
) -> Result<R, Error> {
    let stages = &pipeline.stages;
    let Some(at) = stages.iter().position(Stage::reads_others) else {
        return db.collection_with(collection, |found| {
            let docs = source(found, pipeline)?;
            Ok(finish(apply_all(db, &stages[..], docs)?))
        });
    };

    let held = db.collection_with(collection, |found| {
        let docs = apply_all(db, &stages[..at], source(found, pipeline)?)?;
        let stage = match &stages[at] {
            Stage::Facet(_) => "$facet",
            Stage::GraphLookup(_) => "$graphLookup",
            _ => "$lookup",
        };
        let mut budget = Budget::new(db.full_flag());
        let mut held = Vec::new();
        for item in docs {
            let doc = item?;
            budget.charge(document_cost(&doc)).map_err(|e| named(stage, e))?;
            held.push(doc.into_owned());
        }
        Ok::<_, Error>(held)
    })?;
    let docs: Docs = Box::new(held.into_iter().map(|doc| Ok(Cow::Owned(doc))));
    Ok(finish(apply_all(db, &stages[at..], docs)?))
}

// what a pipeline with an $out or $merge writes, copied out of the collection first
pub fn collect(
    db: &Database,
    collection: &str,
    pipeline: &Pipeline
) -> Result<Vec<Document>, Error> {
    let name = pipeline.output().map_or("aggregate", Output::name);
    run(db, collection, pipeline, |docs| {
        let mut budget = Budget::new(db.full_flag());
        let mut out = Vec::new();
        for item in docs {
            let doc = item?.into_owned();
            budget.charge(document_cost(&doc)).map_err(|e| named(name, e))?;
            out.push(doc);
        }
        Ok(out)
    })?
}

fn source<'a>(found: Option<&'a Collection>, pipeline: &'a Pipeline) -> Result<Docs<'a>, Error> {
    let Some(collection) = found else {
        validate(&pipeline.lead)?;
        return Ok(Box::new(std::iter::empty()));
    };
    let docs = collection.find(&pipeline.lead, &pipeline.options)?;
    Ok(Box::new(docs.into_iter().map(|doc| Ok(Cow::Borrowed(doc)))))
}

fn apply_all<'a>(
    db: &'a Database,
    stages: &'a [Stage],
    mut docs: Docs<'a>
) -> Result<Docs<'a>, Error> {
    for stage in stages {
        docs = apply(db, stage, docs)?;
    }
    Ok(docs)
}

fn apply<'a>(db: &'a Database, stage: &'a Stage, input: Docs<'a>) -> Result<Docs<'a>, Error> {
    Ok(match stage {
        Stage::Match(filter, Some(expr)) => {
            let filter = Filter::compile(filter)?;
            Box::new(
                input.filter_map(move |item| {
                    let doc = match item {
                        Ok(doc) => doc,
                        Err(e) => {
                            return Some(Err(e));
                        }
                    };
                    if !filter.matches(&doc) {
                        return None;
                    }
                    let keep = expr.value(&doc).map(|value| truthy(&value));
                    match keep {
                        Ok(true) => Some(Ok(doc)),
                        Ok(false) => None,
                        Err(e) => Some(Err(named("$match", e))),
                    }
                })
            )
        }
        Stage::Match(filter, None) => {
            let filter = Filter::compile(filter)?;
            Box::new(
                input.filter(move |item| {
                    match item {
                        Ok(doc) => filter.matches(doc),
                        Err(_) => true,
                    }
                })
            )
        }
        Stage::Project(project) => {
            Box::new(
                input.map(move |item| {
                    item.and_then(|doc| {
                        project
                            .apply(&doc)
                            .map(Cow::Owned)
                            .map_err(|e| named("$project", e))
                    })
                })
            )
        }
        Stage::AddFields(fields) => {
            Box::new(
                input.map(move |item| {
                    item.and_then(|doc| fields.apply(doc).map_err(|e| named("$addFields", e)))
                })
            )
        }
        Stage::Unset(unset) => Box::new(input.map(move |item| item.map(|doc| unset.apply(doc)))),
        Stage::ReplaceRoot(root) => {
            Box::new(
                input.map(move |item| {
                    item.and_then(|doc| root.apply(&doc).map_err(|e| named("$replaceRoot", e)))
                })
            )
        }
        Stage::Skip(n) => Box::new(input.skip(*n)),
        Stage::Limit(n) => Box::new(input.take(*n)),
        Stage::Unwind(unwind) => unwind.apply(input),
        Stage::Lookup(lookup) => lookup.apply(input, db),
        Stage::PipelineLookup(lookup) => lookup.apply(input, db),
        Stage::GraphLookup(graph) => graph.apply(input, db),
        Stage::Facet(facet) => {
            let doc = facet.run(db, input).map_err(|e| named("$facet", e))?;
            Box::new(std::iter::once(Ok(Cow::Owned(doc))))
        }
        Stage::Bucket(bucket) => {
            let budget = Budget::new(db.full_flag());
            let docs = bucket.run(input, budget).map_err(|e| named("$bucket", e))?;
            Box::new(docs.into_iter().map(|doc| Ok(Cow::Owned(doc))))
        }
        Stage::BucketAuto(bucket) => {
            let budget = Budget::new(db.full_flag());
            let docs = bucket.run(input, budget).map_err(|e| named("$bucketAuto", e))?;
            Box::new(docs.into_iter().map(|doc| Ok(Cow::Owned(doc))))
        }
        Stage::Output(output) => {
            return Err(named(output.name(), Error::invalid("must be the last stage")));
        }
        Stage::Sort { keys, keep } => {
            let mut budget = Budget::new(db.full_flag());
            let docs = sort_docs(input, keys, *keep, &mut budget).map_err(|e| named("$sort", e))?;
            Box::new(docs.into_iter().map(Ok))
        }
        Stage::Count(field) => {
            let mut total: i64 = 0;
            for item in input {
                item?;
                total += 1;
            }
            let counted = (total > 0).then(|| {
                let mut doc = Document::new();
                doc.fields.insert(field.as_str(), Value::Int(total));
                Ok::<_, Error>(Cow::Owned(doc))
            });
            Box::new(counted.into_iter())
        }
        Stage::Group(group) => {
            let budget = Budget::new(db.full_flag());
            let docs = group.run(input, budget).map_err(|e| named("$group", e))?;
            Box::new(docs.into_iter().map(|doc| Ok(Cow::Owned(doc))))
        }
        Stage::SortByCount(group) => {
            let budget = Budget::new(db.full_flag());
            let mut docs = group.run(input, budget).map_err(|e| named("$sortByCount", e))?;
            docs.sort_by(|a, b| {
                let count = |doc: &Document| {
                    match doc.fields.get("count") {
                        Some(Value::Int(n)) => *n,
                        _ => 0,
                    }
                };
                count(b).cmp(&count(a))
            });
            Box::new(docs.into_iter().map(|doc| Ok(Cow::Owned(doc))))
        }
    })
}
