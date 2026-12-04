use std::borrow::Cow;

use super::keys::{ Budget, check_size, document_cost };
use super::{ Docs, Stage, apply_all, parse_stages };
use crate::document::document::Document;
use crate::document::value::Value;
use crate::engine::database::Database;
use crate::error::Error;

// pipelines that all read the same input and each give an array in one document
pub struct Facet {
    branches: Vec<(String, Vec<Stage>)>,
}

impl Facet {
    pub fn parse(spec: &Value) -> Result<Facet, Error> {
        let Value::Document(spec) = spec else {
            return Err(Error::invalid("$facet takes a document of pipelines"));
        };
        if spec.fields.is_empty() {
            return Err(Error::invalid("$facet needs at least one pipeline"));
        }
        let mut branches = Vec::with_capacity(spec.fields.len());
        for (name, pipeline) in &spec.fields {
            if name.is_empty() || name.contains('.') || name.starts_with('$') {
                return Err(Error::invalid(format!("{:?} is not allowed as a field name", name)));
            }
            let Value::Array(items) = pipeline else {
                return Err(Error::invalid(format!("{} in $facet needs a list of stages", name)));
            };
            let stages = parse_stages(items, true)?;
            if stages.iter().any(|stage| matches!(stage, Stage::Facet(_))) {
                return Err(Error::invalid("$facet can't be inside a $facet"));
            }
            branches.push((name.to_string(), stages));
        }
        Ok(Facet { branches })
    }

    pub fn reads_others(&self) -> bool {
        self.branches.iter().any(|(_, stages)| stages.iter().any(Stage::reads_others))
    }

    pub fn collect_from<'a>(&'a self, found: &mut Vec<&'a str>) {
        for (_, stages) in &self.branches {
            for stage in stages {
                stage.collect_from(found);
            }
        }
    }

    // the input is held once and each pipeline reads it in turn. The output is one document, so it has the size limit of one
    pub fn run<'a>(&self, db: &'a Database, input: Docs<'a>) -> Result<Document, Error> {
        let mut budget = Budget::new(db.full_flag());
        let mut held = Vec::new();
        for item in input {
            let doc = item?;
            budget.charge(document_cost(&doc))?;
            held.push(doc);
        }

        let mut out = Document::new();
        let mut size = 0;
        for (name, stages) in &self.branches {
            let docs: Docs = Box::new(held.iter().map(|doc| Ok(Cow::Borrowed(doc.as_ref()))));
            let mut values = Vec::new();
            for item in apply_all(db, stages, docs)? {
                let doc = item?.into_owned();
                size += document_cost(&doc);
                check_size(size)?;
                values.push(Value::Document(doc));
            }
            out.fields.insert(name.as_str(), Value::Array(values));
        }
        Ok(out)
    }
}
