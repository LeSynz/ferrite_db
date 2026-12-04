use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{ HashMap, HashSet };
use std::mem::{ self, size_of };

use super::Docs;
use super::expr::{ Expr, truthy, type_name };
use super::keys::{ Budget, check_size, cost, document_cost, encode_key };
use crate::document::document::{ Document, bad_field_name };
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::engine::collection::Collection;
use crate::engine::database::Database;
use crate::error::Error;
use crate::query::find::{ Direction, FindOptions, key_cmp, sort_key };
use crate::query::projection::Projection;

pub(super) static NULL: Value = Value::Null;

pub(super) fn check_path(path: &str) -> Result<(), Error> {
    if path.split('.').any(bad_field_name) {
        return Err(Error::invalid(format!("{:?} is not a field path", path)));
    }
    Ok(())
}

pub(super) fn set(doc: &mut Document, path: &str, value: Value) -> Result<(), Error> {
    if path.contains('.') {
        doc.set_path(path, value)
    } else {
        doc.fields.insert(path, value);
        Ok(())
    }
}

pub(super) fn text<'a>(stage: &str, spec: &'a Document, name: &str) -> Result<&'a str, Error> {
    match spec.fields.get(name) {
        Some(Value::String(text)) if !text.is_empty() => Ok(text),
        _ => Err(Error::invalid(format!("{} needs {} as a string", stage, name))),
    }
}

fn field_path(stage: &str, name: &str, value: &Value) -> Result<String, Error> {
    match value {
        Value::String(text) if text.len() > 1 && text.starts_with('$') => {
            check_path(&text[1..])?;
            Ok(text[1..].to_string())
        }
        _ => Err(Error::invalid(format!("{} needs {} as a field path like \"$a.b\"", stage, name))),
    }
}

pub struct Project {
    projection: Option<Projection>,
    keep_id: bool,
    computed: Vec<(String, Expr)>,
}

impl Project {
    pub fn parse(spec: &Value) -> Result<Project, Error> {
        let Value::Document(spec) = spec else {
            return Err(Error::invalid("$project takes a document"));
        };
        let mut flags = Document::new();
        let mut computed = Vec::new();
        for (name, value) in &spec.fields {
            match value {
                Value::Bool(_) | Value::Int(_) | Value::Float(_) => {
                    flags.fields.insert(name, value.clone());
                }
                expression => {
                    check_path(name)?;
                    computed.push((name.to_string(), Expr::compile(expression)?));
                }
            }
        }
        if computed.is_empty() {
            return Ok(Project {
                projection: Some(Projection::parse(&flags)?),
                keep_id: true,
                computed,
            });
        }

        let mut inclusions = false;
        for (name, flag) in &flags.fields {
            if name != "_id" && !truthy(flag) {
                return Err(
                    Error::invalid("$project can't leave fields out and compute fields together")
                );
            }
            inclusions |= name != "_id";
        }
        let keep_id = flags.fields.get("_id").is_none_or(truthy);
        let projection = if inclusions { Some(Projection::parse(&flags)?) } else { None };
        Ok(Project { projection, keep_id, computed })
    }

    pub fn apply(&self, doc: &Document) -> Result<Document, Error> {
        let mut out = match &self.projection {
            Some(projection) => projection.apply(doc),
            None => {
                let mut out = Document::new();
                if let (true, Some(id)) = (self.keep_id, doc.fields.get("_id")) {
                    out.fields.insert("_id", id.clone());
                }
                out
            }
        };
        let mut size = 0;
        for (path, expr) in &self.computed {
            if let Some(value) = expr.get(doc)? {
                size += cost(&value);
                check_size(size)?;
                set(&mut out, path, value.into_owned())?;
            }
        }
        Ok(out)
    }
}

pub struct AddFields {
    fields: Vec<(String, Expr)>,
}

impl AddFields {
    pub fn parse(spec: &Value) -> Result<AddFields, Error> {
        let Value::Document(spec) = spec else {
            return Err(Error::invalid("$addFields takes a document"));
        };
        let mut fields = Vec::with_capacity(spec.fields.len());
        for (name, value) in &spec.fields {
            check_path(name)?;
            fields.push((name.to_string(), Expr::compile(value)?));
        }
        Ok(AddFields { fields })
    }

    // every expression reads the document as it came in
    pub fn apply<'a>(&self, doc: Cow<'a, Document>) -> Result<Cow<'a, Document>, Error> {
        let mut values = Vec::with_capacity(self.fields.len());
        let mut size = 0;
        for (_, expr) in &self.fields {
            let value = expr.get(&doc)?;
            size += value.as_deref().map_or(0, cost);
            check_size(size)?;
            values.push(value.map(Cow::into_owned));
        }
        let mut out = doc.into_owned();
        for ((path, _), value) in self.fields.iter().zip(values) {
            if let Some(value) = value {
                set(&mut out, path, value)?;
            }
        }
        Ok(Cow::Owned(out))
    }
}

pub struct Unset {
    paths: Vec<String>,
}

impl Unset {
    pub fn parse(spec: &Value) -> Result<Unset, Error> {
        let wrong = || Error::invalid("$unset takes a field path or a list of them");
        let names: Vec<&Value> = match spec {
            Value::String(_) => vec![spec],
            Value::Array(items) if !items.is_empty() => items.iter().collect(),
            _ => {
                return Err(wrong());
            }
        };
        let mut paths = Vec::with_capacity(names.len());
        for name in names {
            let Value::String(path) = name else {
                return Err(wrong());
            };
            check_path(path)?;
            paths.push(path.clone());
        }
        Ok(Unset { paths })
    }

    pub fn apply<'a>(&self, doc: Cow<'a, Document>) -> Cow<'a, Document> {
        let mut out = doc.into_owned();
        for path in &self.paths {
            out.remove_path(path);
        }
        Cow::Owned(out)
    }
}

pub struct ReplaceRoot {
    stage: &'static str,
    root: Expr,
}

impl ReplaceRoot {
    pub fn parse(stage: &'static str, spec: &Value) -> Result<ReplaceRoot, Error> {
        let root = if stage == "$replaceRoot" {
            match spec {
                Value::Document(spec) if spec.fields.len() == 1 => {
                    spec.fields
                        .get("newRoot")
                        .ok_or_else(|| Error::invalid("$replaceRoot takes {newRoot: expression}"))?
                }
                _ => {
                    return Err(Error::invalid("$replaceRoot takes {newRoot: expression}"));
                }
            }
        } else {
            spec
        };
        Ok(ReplaceRoot { stage, root: Expr::compile(root)? })
    }

    pub fn apply<'a>(&self, doc: &Document) -> Result<Cow<'a, Document>, Error> {
        match self.root.value(doc)?.into_owned() {
            Value::Document(root) => Ok(Cow::Owned(root)),
            other => {
                Err(
                    Error::invalid(
                        format!(
                            "{} needs a document, the expression gave {}",
                            self.stage,
                            type_name(&other)
                        )
                    )
                )
            }
        }
    }
}

pub struct Sort {
    pub keys: Vec<(String, Direction)>,
}

impl Sort {
    pub fn parse(spec: &Value) -> Result<Sort, Error> {
        let direction = |value: &Value| {
            match value {
                Value::Int(1) => Ok(Direction::Ascending),
                Value::Int(-1) => Ok(Direction::Descending),
                _ => Err(Error::invalid("a sort direction is 1 or -1")),
            }
        };
        let keys = match spec {
            Value::Document(fields) if fields.fields.len() == 1 => {
                let mut keys = Vec::new();
                for (name, value) in &fields.fields {
                    keys.push((name.to_string(), direction(value)?));
                }
                keys
            }
            Value::Document(_) => {
                return Err(
                    Error::invalid(
                        "sorting on several fields takes a list, [[\"age\", 1], [\"name\", -1]]"
                    )
                );
            }
            Value::Array(pairs) => {
                let mut keys = Vec::new();
                for pair in pairs {
                    match pair {
                        Value::Array(pair) =>
                            match pair.as_slice() {
                                [Value::String(name), value] => {
                                    keys.push((name.clone(), direction(value)?));
                                }
                                _ => {
                                    return Err(
                                        Error::invalid("each sort entry is [field, direction]")
                                    );
                                }
                            }
                        _ => {
                            return Err(Error::invalid("each sort entry is [field, direction]"));
                        }
                    }
                }
                keys
            }
            _ => {
                return Err(Error::invalid("$sort takes a document or a list"));
            }
        };
        if keys.is_empty() {
            return Err(Error::invalid("$sort needs at least one field"));
        }
        for (name, _) in &keys {
            check_path(name)?;
        }
        Ok(Sort { keys })
    }
}

// with a limit after it only the first `keep` are sorted, equal keys keep the order they came in
pub fn sort_docs<'a>(
    input: Docs<'a>,
    keys: &[(String, Direction)],
    keep: Option<usize>,
    budget: &mut Budget
) -> Result<Vec<Cow<'a, Document>>, Error> {
    let mut docs = Vec::new();
    for item in input {
        let doc = item?;
        if let Cow::Owned(owned) = &doc {
            budget.charge(document_cost(owned))?;
        }
        docs.push(doc);
    }

    let width = keys.len();
    let mut table = Vec::with_capacity(docs.len() * width);
    for doc in &docs {
        for (path, direction) in keys {
            table.push(sort_key(doc, path, *direction == Direction::Descending));
        }
    }
    let order = |a: &usize, b: &usize| {
        for (i, (_, direction)) in keys.iter().enumerate() {
            let (x, y) = (table[a * width + i], table[b * width + i]);
            let order = match direction {
                Direction::Ascending => key_cmp(x, y),
                Direction::Descending => key_cmp(y, x),
            };
            if order != Ordering::Equal {
                return order;
            }
        }
        a.cmp(b)
    };

    let mut rows: Vec<usize> = (0..docs.len()).collect();
    match keep {
        Some(keep) if keep < rows.len() => {
            rows.select_nth_unstable_by(keep, order);
            rows.truncate(keep);
        }
        _ => {}
    }
    rows.sort_unstable_by(order);

    let mut slots: Vec<Option<Cow<Document>>> = docs.into_iter().map(Some).collect();
    Ok(
        rows
            .into_iter()
            .filter_map(|row| slots[row].take())
            .collect()
    )
}

pub struct Unwind {
    path: String,
    preserve: bool,
    index_field: Option<String>,
}

impl Unwind {
    pub fn parse(spec: &Value) -> Result<Unwind, Error> {
        const STAGE: &str = "$unwind";
        match spec {
            Value::String(_) => {
                Ok(Unwind {
                    path: field_path(STAGE, "path", spec)?,
                    preserve: false,
                    index_field: None,
                })
            }
            Value::Document(spec) => {
                let mut unwind = Unwind {
                    path: match spec.fields.get("path") {
                        Some(path) => field_path(STAGE, "path", path)?,
                        None => {
                            return Err(Error::invalid("$unwind needs a path"));
                        }
                    },
                    preserve: false,
                    index_field: None,
                };
                for (name, value) in &spec.fields {
                    match (name, value) {
                        ("path", _) => {}
                        ("preserveNullAndEmptyArrays", Value::Bool(preserve)) => {
                            unwind.preserve = *preserve;
                        }
                        ("includeArrayIndex", Value::String(field)) => {
                            check_path(field)?;
                            unwind.index_field = Some(field.clone());
                        }
                        _ => {
                            return Err(
                                Error::invalid(
                                    format!(
                                        "{:?} is not an option of $unwind, or has the wrong type",
                                        name
                                    )
                                )
                            );
                        }
                    }
                }
                Ok(unwind)
            }
            _ => Err(Error::invalid("$unwind takes a field path or a document")),
        }
    }

    pub fn apply<'a>(&'a self, input: Docs<'a>) -> Docs<'a> {
        Box::new(Unwinding { input, spec: self, pending: None })
    }
}

struct Unwinding<'a> {
    input: Docs<'a>,
    spec: &'a Unwind,
    pending: Option<Pending>,
}

struct Pending {
    base: Document,
    items: std::vec::IntoIter<Value>,
    index: i64,
}

enum Operand {
    Items,
    Empty,
    Nothing,
    Single,
}

impl Unwinding<'_> {
    fn element(&mut self, mut pending: Pending) -> Option<Result<Cow<'static, Document>, Error>> {
        let item = pending.items.next()?;
        let index = pending.index;
        let mut doc = if pending.items.len() == 0 {
            pending.base
        } else {
            let copy = pending.base.clone();
            pending.index += 1;
            self.pending = Some(pending);
            copy
        };
        if let Some(slot) = doc.get_path_mut(&self.spec.path) {
            *slot = item;
        }
        Some(self.with_index(doc, Value::Int(index)).map(Cow::Owned))
    }

    fn with_index(&self, mut doc: Document, index: Value) -> Result<Document, Error> {
        if let Some(field) = &self.spec.index_field {
            set(&mut doc, field, index).map_err(|e| super::named("$unwind", e))?;
        }
        Ok(doc)
    }
}

impl<'a> Unwinding<'a> {
    fn unchanged(&self, doc: Cow<'a, Document>) -> Result<Cow<'a, Document>, Error> {
        if self.spec.index_field.is_none() {
            return Ok(doc);
        }
        self.with_index(doc.into_owned(), Value::Null).map(Cow::Owned)
    }
}

impl<'a> Iterator for Unwinding<'a> {
    type Item = Result<Cow<'a, Document>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(pending) = self.pending.take() {
                if let Some(item) = self.element(pending) {
                    return Some(item);
                }
            }
            let doc = match self.input.next()? {
                Ok(doc) => doc,
                Err(e) => {
                    return Some(Err(e));
                }
            };
            let spec = self.spec;
            let path = &spec.path;
            let operand = match doc.get_path(path) {
                Some(Value::Array(items)) if !items.is_empty() => Operand::Items,
                Some(Value::Array(_)) => Operand::Empty,
                Some(Value::Null) | None => Operand::Nothing,
                Some(_) => Operand::Single,
            };
            match operand {
                Operand::Items => {
                    let mut base = doc.into_owned();
                    let taken = base.get_path_mut(path).map(|slot| mem::replace(slot, Value::Null));
                    if let Some(Value::Array(items)) = taken {
                        self.pending = Some(Pending { base, items: items.into_iter(), index: 0 });
                    }
                }
                Operand::Empty if spec.preserve => {
                    let mut doc = doc.into_owned();
                    doc.remove_path(path);
                    return Some(self.with_index(doc, Value::Null).map(Cow::Owned));
                }
                Operand::Single => {
                    return Some(self.unchanged(doc));
                }
                Operand::Nothing if spec.preserve => {
                    return Some(self.unchanged(doc));
                }
                _ => {}
            }
        }
    }
}

pub struct Lookup {
    from: String,
    local: String,
    foreign: String,
    as_field: String,
}

impl Lookup {
    pub fn parse(spec: &Value) -> Result<Lookup, Error> {
        const STAGE: &str = "$lookup";
        let Value::Document(spec) = spec else {
            return Err(Error::invalid("$lookup takes a document"));
        };
        for name in spec.fields.keys() {
            if !["from", "localField", "foreignField", "as"].contains(&name) {
                return Err(
                    Error::invalid(
                        format!(
                            "{:?} is not supported in $lookup, only from, localField, foreignField and as",
                            name
                        )
                    )
                );
            }
        }
        let lookup = Lookup {
            from: text(STAGE, spec, "from")?.to_string(),
            local: text(STAGE, spec, "localField")?.to_string(),
            foreign: text(STAGE, spec, "foreignField")?.to_string(),
            as_field: text(STAGE, spec, "as")?.to_string(),
        };
        check_path(&lookup.local)?;
        check_path(&lookup.foreign)?;
        check_path(&lookup.as_field)?;
        Ok(lookup)
    }

    pub fn from(&self) -> &str {
        &self.from
    }

    pub fn apply<'a>(&'a self, input: Docs<'a>, db: &'a Database) -> Docs<'a> {
        Box::new(Joining { input, spec: self, db, how: None })
    }
}

// a scan of the other collection for each document is cheaper than a table for a few of them
const SCANS_BEFORE_TABLE: usize = 8;

struct Joining<'a> {
    input: Docs<'a>,
    spec: &'a Lookup,
    db: &'a Database,
    how: Option<How>,
}

enum How {
    Find,
    Scan(usize),
    Table(Table),
}

// ids by key, for a foreignField without an index, each checked again when fetched
struct Table {
    rows: HashMap<Vec<u8>, Vec<ObjectId>>,
}

impl Joining<'_> {
    fn start(&self) -> How {
        self.db.collection_with(&self.spec.from, |other| {
            let foreign = self.spec.foreign.as_str();
            match other {
                Some(other) if
                    foreign != "_id" &&
                    !other.index_fields().any(|field| field == foreign)
                => How::Scan(0),
                _ => How::Find,
            }
        })
    }

    fn matches(&mut self, values: &[&Value]) -> Result<Vec<Value>, Error> {
        let how = match self.how.take() {
            Some(how) => how,
            None => self.start(),
        };
        self.how = Some(match how {
            How::Scan(scans) if scans >= SCANS_BEFORE_TABLE => How::Table(self.build()?),
            How::Scan(scans) => How::Scan(scans + 1),
            other => other,
        });

        let (from, foreign) = (&self.spec.from, self.spec.foreign.as_str());
        match &self.how {
            Some(How::Table(table)) => {
                Ok(self.db.collection_with(from, |other| table.matches(other, foreign, values)))
            }
            _ => self.db.collection_with(from, |other| find_in(other, foreign, values)),
        }
    }

    fn build(&self) -> Result<Table, Error> {
        let foreign = self.spec.foreign.as_str();
        let built = self.db.collection_with(&self.spec.from, |other| {
            let mut rows: HashMap<Vec<u8>, Vec<ObjectId>> = HashMap::new();
            let Some(other) = other else {
                return Ok(Table { rows });
            };
            let mut budget = Budget::new(self.db.full_flag());
            let mut key = Vec::new();
            for doc in other.docs() {
                let Some(Value::ObjectId(id)) = doc.fields.get("_id") else {
                    continue;
                };
                for value in join_values(doc, foreign) {
                    key.clear();
                    encode_key(value, &mut key);
                    let ids = match rows.get_mut(key.as_slice()) {
                        Some(ids) => ids,
                        None => {
                            budget.charge(2 * key.len() + 64)?;
                            rows.entry(key.clone()).or_default()
                        }
                    };
                    if ids.last() != Some(id) {
                        budget.charge(size_of::<ObjectId>())?;
                        ids.push(*id);
                    }
                }
            }
            Ok(Table { rows })
        });
        built.map_err(|e: Error| {
            let hint = format!(
                "add an index on {}.{} to join without reading it all",
                self.spec.from,
                self.spec.foreign
            );
            Error::limit(format!("{} ({})", e.message(), hint))
        })
    }

    fn join<'a>(&mut self, doc: Cow<'a, Document>) -> Result<Cow<'a, Document>, Error> {
        let values = join_values(&doc, &self.spec.local);
        let found = self.matches(&values)?;
        let mut out = doc.into_owned();
        set(&mut out, &self.spec.as_field, Value::Array(found))?;
        Ok(Cow::Owned(out))
    }
}

impl<'a> Iterator for Joining<'a> {
    type Item = Result<Cow<'a, Document>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let doc = match self.input.next()? {
            Ok(doc) => doc,
            Err(e) => {
                return Some(Err(e));
            }
        };
        Some(self.join(doc).map_err(|e| super::named("$lookup", e)))
    }
}

pub(super) fn join_values<'a>(doc: &'a Document, path: &str) -> Vec<&'a Value> {
    let mut values = Vec::new();
    for value in doc.resolve(path) {
        match value {
            Value::Array(items) => values.extend(items),
            other => values.push(other),
        }
    }
    if values.is_empty() {
        values.push(&NULL);
    }
    values
}

fn id_of(doc: &Document) -> &Value {
    doc.fields.get("_id").unwrap_or(&NULL)
}

pub(super) fn by_id(a: &Document, b: &Document) -> Ordering {
    id_of(a).sort_cmp(id_of(b))
}

// stored documents have no names that start with $, and one in the filter would be read as an operator
pub(super) fn in_filter(foreign: &str, values: &[&Value]) -> Document {
    let candidates = values
        .iter()
        .filter(
            |value|
                !matches!(value, Value::Document(doc) if doc.fields.keys().any(|name| name.starts_with('$')))
        )
        .map(|value| (*value).clone())
        .collect();
    let in_list = Document::from_pairs(vec![("$in", Value::Array(candidates))]);
    Document::from_pairs(vec![(foreign, Value::Document(in_list))])
}

fn find_in(
    other: Option<&Collection>,
    foreign: &str,
    values: &[&Value]
) -> Result<Vec<Value>, Error> {
    let Some(other) = other else {
        return Ok(Vec::new());
    };
    let filter = in_filter(foreign, values);
    let mut found = other.find(&filter, &FindOptions::default())?;
    found.sort_by(|a, b| by_id(a, b));
    Ok(
        found
            .into_iter()
            .map(|doc| Value::Document(doc.clone()))
            .collect()
    )
}

impl Table {
    fn matches(&self, other: Option<&Collection>, foreign: &str, values: &[&Value]) -> Vec<Value> {
        let Some(other) = other else {
            return Vec::new();
        };
        let mut wanted = HashSet::new();
        let mut ids = Vec::new();
        for value in values {
            let mut key = Vec::new();
            encode_key(value, &mut key);
            if let Some(found) = self.rows.get(&key) {
                ids.extend(found);
            }
            wanted.insert(key);
        }
        ids.sort_unstable();
        ids.dedup();

        let mut key = Vec::new();
        let mut found = Vec::new();
        for id in ids {
            let Some(doc) = other.get(&id) else {
                continue;
            };
            let still = join_values(doc, foreign)
                .into_iter()
                .any(|value| {
                    key.clear();
                    encode_key(value, &mut key);
                    wanted.contains(&key)
                });
            if still {
                found.push(Value::Document(doc.clone()));
            }
        }
        found
    }
}
