use std::borrow::Cow;

use crate::document::document::Document;
use crate::document::value::Value;
use crate::engine::collection::Collection;
use crate::engine::database::Database;
use crate::error::Error;
use crate::query::filter::{ Filter, validate };
use crate::query::find::{ Direction, FindOptions };

mod expr;
mod group;
mod keys;
mod stages;
#[cfg(test)]
mod tests;

use group::Group;
use keys::{ Budget, document_cost };
use stages::{ AddFields, Lookup, Project, ReplaceRoot, Sort, Unset, Unwind, sort_docs };

const MAX_STAGES: usize = 100;

pub type Docs<'a> = Box<dyn Iterator<Item = Result<Cow<'a, Document>, Error>> + 'a>;

pub struct Pipeline {
    lead: Document,
    options: FindOptions,
    stages: Vec<Stage>,
}

enum Stage {
    Match(Document),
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
    ReplaceRoot(ReplaceRoot),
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
        Error::Storage(_) => Error::Storage(message),
    }
}

impl Pipeline {
    pub fn parse(pipeline: Option<&Value>) -> Result<Pipeline, Error> {
        let Some(Value::Array(items)) = pipeline else {
            return Err(Error::bad_request("aggregate needs a pipeline, a list of stages"));
        };
        if items.len() > MAX_STAGES {
            return Err(Error::limit(format!("a pipeline has at most {} stages", MAX_STAGES)));
        }

        let mut stages = Vec::with_capacity(items.len());
        for item in items {
            stages.push(parse_stage(item)?);
        }
        for at in 0..stages.len() {
            if let Stage::Sort { .. } = stages[at] {
                let keep = match (stages.get(at + 1), stages.get(at + 2)) {
                    (Some(Stage::Limit(n)), _) => Some(*n),
                    (Some(Stage::Skip(skip)), Some(Stage::Limit(n))) =>
                        Some(skip.saturating_add(*n)),
                    _ => None,
                };
                if let Stage::Sort { keep: slot, .. } = &mut stages[at] {
                    *slot = keep;
                }
            }
        }

        let mut rest = stages.into_iter().peekable();
        let mut options = FindOptions::default();
        let lead = match rest.next_if(|stage| matches!(stage, Stage::Match(_))) {
            Some(Stage::Match(filter)) => filter,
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
        Ok(Pipeline { lead, options, stages: rest.collect() })
    }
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
            validate(filter)?;
            Stage::Match(filter.clone())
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
        "$lookup" => Stage::Lookup(Lookup::parse(spec)?),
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

// `finish` runs with the collection's read lock held, as a find does. A $lookup reads another collection, so what
// comes before it is copied out and the lock released first: a request never holds two collection locks
pub fn run<R>(
    db: &Database,
    collection: &str,
    pipeline: &Pipeline,
    finish: impl FnOnce(Docs<'_>) -> R
) -> Result<R, Error> {
    let stages = &pipeline.stages;
    let Some(at) = stages.iter().position(|stage| matches!(stage, Stage::Lookup(_))) else {
        return db.collection_with(collection, |found| {
            let docs = source(found, pipeline)?;
            Ok(finish(apply_all(db, &stages[..], docs)?))
        });
    };

    let held = db.collection_with(collection, |found| {
        let docs = apply_all(db, &stages[..at], source(found, pipeline)?)?;
        let mut budget = Budget::new(db.full_flag());
        let mut held = Vec::new();
        for item in docs {
            let doc = item?;
            budget.charge(document_cost(&doc)).map_err(|e| named("$lookup", e))?;
            held.push(doc.into_owned());
        }
        Ok::<_, Error>(held)
    })?;
    let docs: Docs = Box::new(held.into_iter().map(|doc| Ok(Cow::Owned(doc))));
    Ok(finish(apply_all(db, &stages[at..], docs)?))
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
        Stage::Match(filter) => {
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
