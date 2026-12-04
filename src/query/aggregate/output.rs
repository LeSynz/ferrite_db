use super::named;
use crate::document::document::{ Document, bad_field_name };
use crate::document::json::MAX_DOC_DEPTH;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::engine::collection::Collection;
use crate::engine::database::Database;
use crate::engine::databases::check_name;
use crate::error::Error;
use crate::query::find::FindOptions;

const ON_MAX: usize = 32;

// the last stage of a pipeline, which writes what the others made
pub struct Output {
    database: Option<String>,
    collection: String,
    kind: Kind,
}

enum Kind {
    Out,
    Merge(Merge),
}

pub struct Merge {
    on: Vec<String>,
    matched: Matched,
    missing: Missing,
}

enum Matched {
    Replace,
    Merge,
    KeepExisting,
    Fail,
}

enum Missing {
    Insert,
    Discard,
    Fail,
}

// what a merge did, which is what gets logged
pub enum Change {
    Inserted(Document),
    Replaced(Document),
}

enum Undo {
    Remove(ObjectId),
    Restore(Document),
}

impl Output {
    pub fn parse_out(spec: &Value) -> Result<Output, Error> {
        let (database, collection) = target(spec)?;
        Ok(Output { database, collection, kind: Kind::Out })
    }

    pub fn parse_merge(spec: &Value) -> Result<Output, Error> {
        let Value::Document(spec) = spec else {
            let (database, collection) = target(spec)?;
            return Ok(Output { database, collection, kind: Kind::Merge(Merge::default()) });
        };
        for name in spec.fields.keys() {
            if !["into", "on", "whenMatched", "whenNotMatched"].contains(&name) {
                return Err(Error::invalid(format!("{:?} is not supported in $merge", name)));
            }
        }
        let Some(into) = spec.fields.get("into") else {
            return Err(Error::invalid("$merge needs into, the collection to write to"));
        };
        let (database, collection) = target(into)?;
        let mut merge = Merge::default();
        if let Some(on) = spec.fields.get("on") {
            merge.on = on_fields(on)?;
        }
        merge.matched = match spec.fields.get("whenMatched") {
            None => Matched::Merge,
            Some(Value::String(text)) =>
                match text.as_str() {
                    "replace" => Matched::Replace,
                    "merge" => Matched::Merge,
                    "keepExisting" => Matched::KeepExisting,
                    "fail" => Matched::Fail,
                    _ => {
                        return Err(
                            Error::invalid(
                                "whenMatched is replace, merge, keepExisting or fail"
                            )
                        );
                    }
                }
            Some(Value::Array(_)) => {
                return Err(Error::invalid("a pipeline in whenMatched is not supported"));
            }
            Some(_) => {
                return Err(Error::invalid("whenMatched is replace, merge, keepExisting or fail"));
            }
        };
        merge.missing = match spec.fields.get("whenNotMatched") {
            None => Missing::Insert,
            Some(Value::String(text)) =>
                match text.as_str() {
                    "insert" => Missing::Insert,
                    "discard" => Missing::Discard,
                    "fail" => Missing::Fail,
                    _ => {
                        return Err(Error::invalid("whenNotMatched is insert, discard or fail"));
                    }
                }
            Some(_) => {
                return Err(Error::invalid("whenNotMatched is insert, discard or fail"));
            }
        };
        Ok(Output { database, collection, kind: Kind::Merge(merge) })
    }

    pub fn name(&self) -> &'static str {
        match self.kind {
            Kind::Out => "$out",
            Kind::Merge(_) => "$merge",
        }
    }

    pub fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    pub fn collection(&self) -> &str {
        &self.collection
    }

    // how many documents were written, the collection has to be there
    pub fn write(&self, db: &Database, docs: Vec<Document>) -> Result<usize, Error> {
        let written = check_all(&docs).and_then(|_| {
            match &self.kind {
                Kind::Out => db.replace_all_in(&self.collection, docs),
                Kind::Merge(merge) => db.merge_in(&self.collection, docs, merge),
            }
        });
        written.map_err(|e| named(self.name(), e))
    }
}

fn target(spec: &Value) -> Result<(Option<String>, String), Error> {
    let wrong = || Error::invalid("the target is a collection name, or {db, coll}");
    match spec {
        Value::String(name) if !name.is_empty() => Ok((None, name.clone())),
        Value::Document(spec) if spec.fields.len() == 2 => {
            match (spec.fields.get("db"), spec.fields.get("coll")) {
                (Some(Value::String(db)), Some(Value::String(name))) if !name.is_empty() => {
                    check_name(db)?;
                    Ok((Some(db.clone()), name.clone()))
                }
                _ => Err(wrong()),
            }
        }
        _ => Err(wrong()),
    }
}

fn on_fields(spec: &Value) -> Result<Vec<String>, Error> {
    let wrong = || Error::invalid("on is a field, or a list of fields");
    let names = match spec {
        Value::String(name) => vec![name.clone()],
        Value::Array(items) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                let Value::String(name) = item else {
                    return Err(wrong());
                };
                names.push(name.clone());
            }
            names
        }
        _ => {
            return Err(wrong());
        }
    };
    if names.is_empty() || names.len() > ON_MAX {
        return Err(Error::invalid(format!("on takes 1 to {} fields", ON_MAX)));
    }
    for name in &names {
        if name.split('.').any(bad_field_name) {
            return Err(Error::invalid(format!("{:?} is not a field path", name)));
        }
    }
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    if sorted.len() != names.len() {
        return Err(Error::invalid("on names a field twice"));
    }
    Ok(names)
}

// what the log can read back, and what a collection takes
fn check_all(docs: &[Document]) -> Result<(), Error> {
    for doc in docs {
        doc.check_names()?;
        if !matches!(doc.fields.get("_id"), None | Some(Value::ObjectId(_))) {
            return Err(
                Error::invalid("_id must be an ObjectId, leave it out with $unset to get a new one")
            );
        }
        let depth = 1 + doc.fields.values().map(Value::depth).max().unwrap_or(0);
        if depth > MAX_DOC_DEPTH {
            return Err(
                Error::limit(format!("a document is nested more than {} levels", MAX_DOC_DEPTH))
            );
        }
    }
    Ok(())
}

impl Default for Merge {
    fn default() -> Merge {
        Merge {
            on: vec![String::from("_id")],
            matched: Matched::Merge,
            missing: Missing::Insert,
        }
    }
}

impl Merge {
    // all or nothing: a document that fails undoes the ones before it
    pub fn apply(
        &self,
        target: &mut Collection,
        docs: Vec<Document>
    ) -> Result<Vec<Change>, Error> {
        self.check_index(target)?;
        let mut changes = Vec::new();
        let mut undo = Vec::new();
        for doc in docs {
            if let Err(e) = self.one(target, doc, &mut changes, &mut undo) {
                for step in undo.into_iter().rev() {
                    match step {
                        Undo::Remove(id) => {
                            target.delete(&id);
                        }
                        Undo::Restore(old) => {
                            if let Ok(id) = old.id_field("_id") {
                                let _ = target.replay_replace(&id, old);
                            }
                        }
                    }
                }
                return Err(e);
            }
        }
        Ok(changes)
    }

    fn by_id(&self) -> bool {
        self.on.len() == 1 && self.on[0] == "_id"
    }

    // the documents are found by these fields, so no two may share them
    fn check_index(&self, target: &Collection) -> Result<(), Error> {
        if self.by_id() {
            return Ok(());
        }
        let mut wanted = self.on.clone();
        wanted.sort();
        let found = target.index_specs().into_iter().any(|(mut fields, unique)| {
            fields.sort();
            unique && fields == wanted
        });
        if !found {
            return Err(
                Error::invalid(format!("on needs a unique index on {}", self.on.join(", ")))
            );
        }
        Ok(())
    }

    fn existing(&self, target: &Collection, doc: &Document) -> Result<Option<Document>, Error> {
        if self.by_id() {
            return match doc.fields.get("_id") {
                Some(Value::ObjectId(id)) => Ok(target.get(id).cloned()),
                _ => Err(Error::invalid("on _id needs an _id in every document")),
            };
        }
        let mut filter = Document::new();
        for field in &self.on {
            match doc.get_path(field) {
                None | Some(Value::Null) | Some(Value::Array(_)) => {
                    return Err(
                        Error::invalid(
                            format!("{} must be in every document, and not null or an array", field)
                        )
                    );
                }
                // $eq so a regex is compared as a value and not run as a pattern. Only a regex needs it, and the indexes do not plan an $eq
                Some(value @ Value::Regex(_)) => {
                    let equals = Document::from_pairs(vec![("$eq", value.clone())]);
                    filter.fields.insert(field.as_str(), Value::Document(equals));
                }
                Some(value) => {
                    filter.fields.insert(field.as_str(), value.clone());
                }
            }
        }
        let found = target.find(&filter, &FindOptions::default())?;
        Ok(found.first().map(|doc| (*doc).clone()))
    }

    fn one(
        &self,
        target: &mut Collection,
        mut doc: Document,
        changes: &mut Vec<Change>,
        undo: &mut Vec<Undo>
    ) -> Result<(), Error> {
        let Some(old) = self.existing(target, &doc)? else {
            match self.missing {
                Missing::Discard => {}
                Missing::Fail => {
                    return Err(Error::invalid("no document in the target matches"));
                }
                Missing::Insert => {
                    doc.ensure_id();
                    let id = target.insert(doc.clone())?;
                    undo.push(Undo::Remove(id));
                    changes.push(Change::Inserted(doc));
                }
            }
            return Ok(());
        };
        let id = old.id_field("_id")?;
        let mut new = match self.matched {
            Matched::KeepExisting => {
                return Ok(());
            }
            Matched::Fail => {
                return Err(Error::duplicate_key("a document in the target already matches"));
            }
            Matched::Replace => doc,
            Matched::Merge => {
                let mut merged = old.clone();
                for (name, value) in doc.fields {
                    merged.fields.insert(name, value);
                }
                merged
            }
        };
        match new.fields.get("_id") {
            None => {
                new.fields.insert("_id", Value::ObjectId(id));
            }
            Some(Value::ObjectId(given)) if *given == id => {}
            Some(_) => {
                return Err(Error::invalid("the _id of a document in the target can't be changed"));
            }
        }
        target.replace(&id, new.clone())?;
        undo.push(Undo::Restore(old));
        changes.push(Change::Replaced(new));
        Ok(())
    }
}
