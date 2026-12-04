use crate::error::{ Error, Throttle };
use crate::document::document::Document;
use crate::document::json::from_json;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::engine::database::Database;
use crate::query::aggregate::{ self, Output, Pipeline };
use crate::query::filter::validate;
use crate::query::find::{ Direction, FindOptions };
use crate::query::projection::Projection;
use crate::users::store::UserStore;
use crate::users::{ check_grants, Grant, Role, User, ALL };

pub enum Request {
    Insert {
        collection: String,
        doc: Document,
    },
    Find {
        collection: String,
        filter: Document,
        options: FindOptions,
        projection: Option<Projection>,
    },
    Get {
        collection: String,
        id: ObjectId,
        projection: Option<Projection>,
    },
    Count {
        collection: String,
        filter: Document,
    },
    Aggregate {
        collection: String,
        pipeline: Pipeline,
    },
    Update {
        collection: String,
        filter: Document,
        update: Document,
        limit: Option<usize>,
        upsert: bool,
    },
    Delete {
        collection: String,
        id: ObjectId,
    },
    DeleteMany {
        collection: String,
        filter: Document,
        limit: Option<usize>,
    },
    CreateIndex {
        collection: String,
        fields: Vec<String>,
        unique: bool,
    },
    DropIndex {
        collection: String,
        fields: Vec<String>,
    },
    ListIndexes {
        collection: String,
    },
    Compact,
    Auth {
        token: String,
    },
    // the two messages of a login with a user name and a password, see users::scram
    ScramStart {
        payload: String,
    },
    ScramFinish {
        payload: String,
    },
    CreateUser {
        name: String,
        password: String,
        grants: Vec<Grant>,
    },
    UpdateUser {
        name: String,
        password: Option<String>,
        grants: Option<Vec<Grant>>,
    },
    DropUser {
        name: String,
    },
    Users,
    InsertMany {
        collection: String,
        docs: Vec<Document>,
    },
    Distinct {
        collection: String,
        field: String,
        filter: Document,
    },
    FindOneAndUpdate {
        collection: String,
        filter: Document,
        update: Document,
        options: FindOptions,
        upsert: bool,
        after: bool,
        projection: Option<Projection>,
    },
    FindOneAndDelete {
        collection: String,
        filter: Document,
        options: FindOptions,
        projection: Option<Projection>,
    },
    Replace {
        collection: String,
        filter: Document,
        doc: Document,
        options: FindOptions,
        upsert: bool,
    },
    Drop {
        collection: String,
    },
    DropDatabase,
    ListCollections,
    ListDatabases,
    Use,
    Begin,
    Commit,
    Abort,
    // the server keeps the connection and pushes a change at a time. `filter` is run on each event
    Watch {
        collection: Option<String>,
        filter: Document,
        resume: Option<String>,
    },
    // a follower asking for the logs of the server, each with how much of it the follower has: the length of the file and the checksum of its last record
    Replicate {
        logs: Vec<(String, u64, u32)>,
    },
    ReplicationStatus,
}

pub struct Call {
    pub db: Option<String>,
    pub request: Request,
}

impl Call {
    pub fn parse(line: &str) -> Result<Call, Error> {
        let Value::Document(msg) = from_json(line)? else {
            return Err(Error::bad_request("request must be a document"));
        };
        Call::from_document(msg)
    }

    pub fn from_document(mut msg: Document) -> Result<Call, Error> {
        let db = optional_text(&mut msg, "db")?;
        let request = Request::from_document(msg)?;
        if matches!(request, Request::Use) && db.is_none() {
            return Err(Error::bad_request("use needs a db"));
        }
        Ok(Call { db, request })
    }
}

impl Request {
    #[cfg(test)]
    pub fn parse(line: &str) -> Result<Request, Error> {
        let Value::Document(msg) = from_json(line)? else {
            return Err(Error::bad_request("request must be a document"));
        };
        Request::from_document(msg)
    }

    // the request as a document, which is what JSON text and the binary wire both come to
    pub fn from_document(mut msg: Document) -> Result<Request, Error> {
        let cmd = take_text(&mut msg, "cmd")?;
        match cmd.as_str() {
            "compact" => {
                return Ok(Request::Compact);
            }
            "auth" => {
                return Ok(Request::Auth { token: take_text(&mut msg, "token")? });
            }
            "scramStart" => {
                return Ok(Request::ScramStart { payload: take_text(&mut msg, "payload")? });
            }
            "scramFinish" => {
                return Ok(Request::ScramFinish { payload: take_text(&mut msg, "payload")? });
            }
            "users" => {
                return Ok(Request::Users);
            }
            "dropDatabase" => {
                return Ok(Request::DropDatabase);
            }
            "listCollections" => {
                return Ok(Request::ListCollections);
            }
            "listDatabases" => {
                return Ok(Request::ListDatabases);
            }
            "use" => {
                return Ok(Request::Use);
            }
            "begin" => {
                return Ok(Request::Begin);
            }
            "commit" => {
                return Ok(Request::Commit);
            }
            "abort" => {
                return Ok(Request::Abort);
            }
            "watch" => {
                return Ok(Request::Watch {
                    collection: optional_text(&mut msg, "collection")?,
                    filter: watch_filter(msg.fields.get("pipeline"))?,
                    resume: optional_text(&mut msg, "resumeAfter")?,
                });
            }
            "replicate" => {
                return Ok(Request::Replicate { logs: take_positions(&mut msg)? });
            }
            "replicationStatus" => {
                return Ok(Request::ReplicationStatus);
            }
            "createUser" => {
                let grants = take_grants(&mut msg)?.ok_or_else(|| {
                    Error::bad_request("createUser needs grants, or a role for all databases")
                })?;
                return Ok(Request::CreateUser {
                    name: take_text(&mut msg, "user")?,
                    password: take_text(&mut msg, "password")?,
                    grants,
                });
            }
            "updateUser" => {
                let password = optional_text(&mut msg, "password")?;
                let grants = take_grants(&mut msg)?;
                if password.is_none() && grants.is_none() {
                    return Err(Error::bad_request("updateUser needs a password or grants"));
                }
                return Ok(Request::UpdateUser {
                    name: take_text(&mut msg, "user")?,
                    password,
                    grants,
                });
            }
            "dropUser" => {
                return Ok(Request::DropUser { name: take_text(&mut msg, "user")? });
            }
            _ => {}
        }

        let collection = take_text(&mut msg, "collection")?;
        match cmd.as_str() {
            "insert" if msg.fields.contains_key("docs") => {
                if msg.fields.contains_key("doc") {
                    return Err(Error::bad_request("insert takes doc or docs, not both"));
                }
                Ok(Request::InsertMany { collection, docs: take_documents(&mut msg, "docs")? })
            }
            "distinct" => {
                Ok(Request::Distinct {
                    collection,
                    field: take_text(&mut msg, "field")?,
                    filter: optional_filter(&mut msg)?,
                })
            }
            "findOneAndUpdate" => {
                Ok(Request::FindOneAndUpdate {
                    collection,
                    options: one_match(&msg)?,
                    upsert: read_flag(&msg, "upsert")?,
                    after: returns_after(&msg)?,
                    projection: read_projection(&msg, None)?,
                    filter: take_document(&mut msg, "filter")?,
                    update: take_update(&mut msg)?,
                })
            }
            "findOneAndDelete" => {
                Ok(Request::FindOneAndDelete {
                    collection,
                    options: one_match(&msg)?,
                    projection: read_projection(&msg, None)?,
                    filter: take_document(&mut msg, "filter")?,
                })
            }
            "replace" => {
                Ok(Request::Replace {
                    collection,
                    options: one_match(&msg)?,
                    upsert: read_flag(&msg, "upsert")?,
                    filter: take_document(&mut msg, "filter")?,
                    doc: take_document(&mut msg, "doc")?,
                })
            }
            "drop" => Ok(Request::Drop { collection }),
            "insert" => Ok(Request::Insert { collection, doc: take_document(&mut msg, "doc")? }),
            "find" => {
                let options = FindOptions {
                    sort: sort_spec(&msg)?,
                    skip: whole_number(&msg, "skip", 0)?.unwrap_or(0),
                    limit: whole_number(&msg, "limit", 1)?,
                };
                let filter = optional_filter(&mut msg)?;
                let projection = read_projection(&msg, Some(&filter))?;
                Ok(Request::Find { collection, filter, options, projection })
            }
            "count" => Ok(Request::Count { collection, filter: optional_filter(&mut msg)? }),
            "aggregate" => {
                Ok(Request::Aggregate {
                    collection,
                    pipeline: Pipeline::parse(msg.fields.get("pipeline"))?,
                })
            }
            "get" => {
                Ok(Request::Get {
                    collection,
                    id: msg.id_field("id")?,
                    projection: read_projection(&msg, None)?,
                })
            }
            "update" => {
                let update = take_update(&mut msg)?;
                let upsert = read_flag(&msg, "upsert")?;
                Ok(Request::Update {
                    collection,
                    filter: take_document(&mut msg, "filter")?,
                    update,
                    limit: whole_number(&msg, "limit", 1)?,
                    upsert,
                })
            }
            "delete" => {
                match (msg.fields.contains_key("id"), msg.fields.contains_key("filter")) {
                    (true, false) => Ok(Request::Delete { collection, id: msg.id_field("id")? }),
                    (false, true) =>
                        Ok(Request::DeleteMany {
                            collection,
                            filter: take_document(&mut msg, "filter")?,
                            limit: whole_number(&msg, "limit", 1)?,
                        }),
                    (true, true) =>
                        Err(Error::bad_request("delete takes an id or a filter, not both")),
                    (false, false) => Err(Error::bad_request("delete needs an id or a filter")),
                }
            }
            "createIndex" => {
                let unique = match msg.fields.get("unique") {
                    None => false,
                    Some(Value::Bool(unique)) => *unique,
                    Some(_) => {
                        return Err(Error::bad_request("unique must be true or false"));
                    }
                };
                Ok(Request::CreateIndex { collection, fields: index_fields(&mut msg)?, unique })
            }
            "dropIndex" => Ok(Request::DropIndex { collection, fields: index_fields(&mut msg)? }),
            "listIndexes" => Ok(Request::ListIndexes { collection }),
            cmd => Err(Error::bad_request(format!("unknown command {}", shortened(cmd)))),
        }
    }

    pub fn is_write(&self) -> bool {
        if let Request::Aggregate { pipeline, .. } = self {
            return pipeline.output().is_some();
        }
        !matches!(
            self,
            Request::Find { .. } |
                Request::Get { .. } |
                Request::Count { .. } |
                Request::ListIndexes { .. } |
                Request::Users |
                Request::Distinct { .. } |
                Request::ListCollections |
                Request::ListDatabases |
                Request::Use |
                Request::Begin |
                Request::Commit |
                Request::Abort |
                Request::Watch { .. } |
                Request::Replicate { .. } |
                Request::ReplicationStatus
        )
    }

    // the commands about the server and not about one database, which take an admin on all of them
    pub fn at_server_level(&self) -> bool {
        matches!(
            self,
            Request::CreateUser { .. } |
                Request::UpdateUser { .. } |
                Request::DropUser { .. } |
                Request::Users |
                Request::Replicate { .. } |
                Request::ReplicationStatus
        )
    }

    // the collections it is about with the role each takes, none for what is about the database
    pub fn collections(&self) -> Vec<(&str, Role)> {
        match self {
            Request::Aggregate { collection, pipeline } => {
                // what a writing pipeline writes is the output's role, the source is only read
                let mut named = vec![(collection.as_str(), Role::Read)];
                named.extend(pipeline.lookups().into_iter().map(|from| (from, Role::Read)));
                if let Some(output) = pipeline.output() {
                    if output.database().is_none() {
                        named.push((output.collection(), Role::ReadWrite));
                    }
                }
                named
            }
            | Request::Insert { collection, .. }
            | Request::InsertMany { collection, .. }
            | Request::Find { collection, .. }
            | Request::Get { collection, .. }
            | Request::Count { collection, .. }
            | Request::Distinct { collection, .. }
            | Request::FindOneAndUpdate { collection, .. }
            | Request::FindOneAndDelete { collection, .. }
            | Request::Replace { collection, .. }
            | Request::Update { collection, .. }
            | Request::Delete { collection, .. }
            | Request::DeleteMany { collection, .. }
            | Request::CreateIndex { collection, .. }
            | Request::DropIndex { collection, .. }
            | Request::ListIndexes { collection, .. }
            | Request::Drop { collection } => vec![(collection.as_str(), self.needs())],
            Request::Watch { collection: Some(collection), .. } => vec![(collection, Role::Read)],
            _ => Vec::new(),
        }
    }

    pub fn output(&self) -> Option<&Output> {
        match self {
            Request::Aggregate { pipeline, .. } => pipeline.output(),
            _ => None,
        }
    }

    // the other database an $out or $merge writes to, which the user needs write access to as well
    pub fn output_database(&self) -> Option<&str> {
        match self {
            Request::Aggregate { pipeline, .. } => pipeline.output()?.database(),
            _ => None,
        }
    }

    pub fn in_transaction(&self) -> bool {
        match self {
            Request::Aggregate { pipeline, .. } => pipeline.output().is_none(),
            | Request::Insert { .. }
            | Request::InsertMany { .. }
            | Request::Find { .. }
            | Request::Get { .. }
            | Request::Count { .. }
            | Request::Distinct { .. }
            | Request::ListIndexes { .. }
            | Request::Update { .. }
            | Request::Delete { .. }
            | Request::DeleteMany { .. }
            | Request::FindOneAndUpdate { .. }
            | Request::FindOneAndDelete { .. }
            | Request::Replace { .. } => true,
            _ => false,
        }
    }

    pub fn needs(&self) -> Role {
        match self {
            | Request::Find { .. }
            | Request::Get { .. }
            | Request::Count { .. }
            | Request::ListIndexes { .. } => Role::Read,
            Request::Distinct { .. } | Request::ListCollections => Role::Read,
            | Request::ListDatabases
            | Request::Use
            | Request::Begin
            | Request::Commit
            | Request::Abort
            | Request::Watch { .. } => Role::Read,
            Request::Aggregate { pipeline, .. } if pipeline.output().is_none() => Role::Read,
            | Request::Aggregate { .. }
            | Request::Insert { .. }
            | Request::InsertMany { .. }
            | Request::FindOneAndUpdate { .. }
            | Request::FindOneAndDelete { .. }
            | Request::Replace { .. }
            | Request::Drop { .. }
            | Request::Update { .. }
            | Request::Delete { .. }
            | Request::DeleteMany { .. }
            | Request::CreateIndex { .. }
            | Request::DropIndex { .. } => Role::ReadWrite,
            _ => Role::Admin,
        }
    }
}

// `grants` is a list of {"db", "collection"?, "role"}. A `role` alone is one grant on all databases
fn take_grants(msg: &mut Document) -> Result<Option<Vec<Grant>>, Error> {
    let list = msg.fields.remove("grants");
    let role = optional_text(msg, "role")?;
    let grants = match (list, role) {
        (None, None) => {
            return Ok(None);
        }
        (Some(_), Some(_)) => {
            return Err(Error::bad_request("give grants or a role, not both"));
        }
        (None, Some(role)) => vec![Grant::all(Role::parse(&role)?)],
        (Some(Value::Array(items)), None) => {
            items.into_iter().map(grant).collect::<Result<Vec<Grant>, Error>>()?
        }
        (Some(_), None) => {
            return Err(Error::bad_request("grants must be a list of {\"db\", \"role\"}"));
        }
    };
    check_grants(&grants)?;
    Ok(Some(grants))
}

fn take_positions(msg: &mut Document) -> Result<Vec<(String, u64, u32)>, Error> {
    let bad = || Error::bad_request("logs must be {name: {\"pos\": bytes, \"crc\": checksum}}");
    let Some(Value::Document(logs)) = msg.fields.remove("logs") else {
        return Err(bad());
    };
    let mut positions = Vec::new();
    for (name, value) in logs.fields.iter() {
        let Value::Document(at) = value else {
            return Err(bad());
        };
        let (Some(Value::Int(pos)), Some(Value::Int(crc))) = (
            at.fields.get("pos"),
            at.fields.get("crc"),
        ) else {
            return Err(bad());
        };
        let (Ok(pos), Ok(crc)) = (u64::try_from(*pos), u32::try_from(*crc)) else {
            return Err(bad());
        };
        positions.push((name.to_string(), pos, crc));
    }
    Ok(positions)
}

fn grant(item: Value) -> Result<Grant, Error> {
    let Value::Document(mut item) = item else {
        return Err(Error::bad_request("grants must be a list of {\"db\", \"role\"}"));
    };
    Ok(Grant {
        db: take_text(&mut item, "db")?,
        collection: optional_text(&mut item, "collection")?,
        role: Role::parse(&take_text(&mut item, "role")?)?,
    })
}

// a watch pipeline is $match stages only, which all have to hold, and they are run on the event
fn watch_filter(pipeline: Option<&Value>) -> Result<Document, Error> {
    let stages = match pipeline {
        None => {
            return Ok(Document::new());
        }
        Some(Value::Array(stages)) => stages,
        Some(_) => {
            return Err(Error::bad_request("pipeline must be a list of $match stages"));
        }
    };
    let mut filters = Vec::with_capacity(stages.len());
    for stage in stages {
        let filter = match stage {
            Value::Document(stage) if stage.fields.len() == 1 => stage.fields.get("$match"),
            _ => None,
        };
        let Some(Value::Document(filter)) = filter else {
            return Err(Error::bad_request("a watch pipeline takes only $match stages"));
        };
        validate(filter)?;
        filters.push(filter.clone());
    }
    if filters.len() <= 1 {
        return Ok(filters.pop().unwrap_or_else(Document::new));
    }
    let all = filters.into_iter().map(Value::Document).collect();
    Ok(Document::from_pairs(vec![("$and", Value::Array(all))]))
}

fn index_fields(msg: &mut Document) -> Result<Vec<String>, Error> {
    let list = match msg.fields.remove("fields") {
        None => {
            return take_text(msg, "field").map(|field| vec![field]);
        }
        Some(Value::Array(list)) => list,
        Some(_) => {
            return Err(Error::bad_request("fields must be a list of text"));
        }
    };
    if msg.fields.contains_key("field") {
        return Err(Error::bad_request("an index takes field or fields, not both"));
    }
    list.into_iter()
        .map(|item| {
            match item {
                Value::String(field) => Ok(field),
                _ => Err(Error::bad_request("fields must be a list of text")),
            }
        })
        .collect()
}

// the filter is for the positional $, which only find takes
fn read_projection(msg: &Document, filter: Option<&Document>) -> Result<Option<Projection>, Error> {
    match msg.fields.get("projection") {
        None => Ok(None),
        Some(Value::Document(spec)) =>
            match filter {
                Some(filter) => Projection::parse_for_find(spec, filter).map(Some),
                None => Projection::parse(spec).map(Some),
            }
        Some(_) => Err(Error::bad_request("projection must be a document")),
    }
}

fn take_text(msg: &mut Document, name: &str) -> Result<String, Error> {
    match msg.fields.remove(name) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(Error::bad_request(format!("missing text field {}", name))),
    }
}

fn take_documents(msg: &mut Document, name: &str) -> Result<Vec<Document>, Error> {
    let Some(Value::Array(items)) = msg.fields.remove(name) else {
        return Err(Error::bad_request(format!("{} must be a list of documents", name)));
    };
    if items.is_empty() {
        return Err(Error::bad_request(format!("{} can't be empty", name)));
    }
    items
        .into_iter()
        .map(|item| {
            match item {
                Value::Document(doc) => Ok(doc),
                _ => Err(Error::bad_request(format!("{} must be a list of documents", name))),
            }
        })
        .collect()
}

fn take_document(msg: &mut Document, name: &str) -> Result<Document, Error> {
    match msg.fields.remove(name) {
        Some(Value::Document(doc)) => Ok(doc),
        _ => Err(Error::bad_request(format!("missing document field {}", name))),
    }
}

// the array filters travel inside the update, so that the log keeps them
fn take_update(msg: &mut Document) -> Result<Document, Error> {
    let mut update = take_document(msg, "update")?;
    if let Some(filters) = msg.fields.remove("arrayFilters") {
        if update.fields.contains_key("$arrayFilters") {
            return Err(Error::bad_request("arrayFilters is given twice"));
        }
        update.fields.insert("$arrayFilters", filters);
    }
    Ok(update)
}

fn read_flag(msg: &Document, name: &str) -> Result<bool, Error> {
    match msg.fields.get(name) {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(Error::bad_request(format!("{} must be true or false", name))),
    }
}

fn returns_after(msg: &Document) -> Result<bool, Error> {
    match msg.fields.get("return") {
        None => Ok(false),
        Some(Value::String(when)) if when == "before" => Ok(false),
        Some(Value::String(when)) if when == "after" => Ok(true),
        Some(_) => Err(Error::bad_request("return must be \"before\" or \"after\"")),
    }
}

fn one_match(msg: &Document) -> Result<FindOptions, Error> {
    Ok(FindOptions { sort: sort_spec(msg)?, skip: 0, limit: Some(1) })
}

fn optional_text(msg: &mut Document, name: &str) -> Result<Option<String>, Error> {
    if msg.fields.contains_key(name) { take_text(msg, name).map(Some) } else { Ok(None) }
}

fn optional_filter(msg: &mut Document) -> Result<Document, Error> {
    if msg.fields.contains_key("filter") {
        take_document(msg, "filter")
    } else {
        Ok(Document::new())
    }
}

// client text that goes into an error is cut, so a request can't get a big reply by being wrong
fn shortened(text: &str) -> String {
    match text.char_indices().nth(64) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_string(),
    }
}

// {"sort": {"age": -1}}, or [["age", -1], ["name", 1]] for more than one field,
// since the fields of a document have no order
fn sort_spec(msg: &Document) -> Result<Vec<(String, Direction)>, Error> {
    let direction = |value: &Value| {
        match value {
            Value::Int(1) => Ok(Direction::Ascending),
            Value::Int(-1) => Ok(Direction::Descending),
            _ => Err(Error::bad_request("a sort direction is 1 or -1")),
        }
    };

    match msg.fields.get("sort") {
        None => Ok(Vec::new()),
        Some(Value::Document(fields)) if fields.fields.len() <= 1 => {
            fields.fields
                .iter()
                .map(|(name, value)| Ok((name.to_string(), direction(value)?)))
                .collect()
        }
        Some(Value::Document(_)) => {
            Err(
                Error::bad_request(
                    "sorting on several fields takes a list, [[\"age\", 1], [\"name\", -1]]"
                )
            )
        }
        Some(Value::Array(pairs)) => {
            pairs
                .iter()
                .map(|pair| {
                    match pair {
                        Value::Array(pair) =>
                            match pair.as_slice() {
                                [Value::String(name), value] =>
                                    Ok((name.clone(), direction(value)?)),
                                _ =>
                                    Err(
                                        Error::bad_request("each sort entry is [field, direction]")
                                    ),
                            }
                        _ => Err(Error::bad_request("each sort entry is [field, direction]")),
                    }
                })
                .collect()
        }
        Some(_) => Err(Error::bad_request("sort must be a document or a list")),
    }
}

// None if the field is not there, an error if it is there and not a whole number of at least `min`
fn whole_number(msg: &Document, name: &str, min: i64) -> Result<Option<usize>, Error> {
    match msg.fields.get(name) {
        None => Ok(None),
        Some(Value::Int(n)) if *n >= min => Ok(Some(*n as usize)),
        Some(_) =>
            Err(Error::bad_request(format!("{} must be a whole number of at least {}", name, min))),
    }
}

pub fn read(db: &Database, request: &Request) -> Document {
    match request {
        Request::Find { collection, filter, options, projection } => {
            // the reply is built while the collection is locked, and a projection copies
            let found = db.find_with(collection, filter, options, |docs| {
                let mut size = 0;
                let mut copies = Vec::with_capacity(docs.len());
                for doc in docs {
                    let doc = match projection {
                        Some(projection) => projection.apply(doc),
                        None => doc.clone(),
                    };
                    size += weigh_document(&doc);
                    if size > MAX_REPLY {
                        return too_big();
                    }
                    copies.push(Value::Document(doc));
                }
                ok("docs", Value::Array(copies))
            });
            found.unwrap_or_else(|e| error(&e))
        }
        Request::Get { collection, id, projection } => {
            db.get_with(collection, id, |doc| {
                match doc {
                    Some(doc) => {
                        let doc = match projection {
                            Some(projection) => projection.apply(doc),
                            None => doc.clone(),
                        };
                        ok("doc", Value::Document(doc))
                    }
                    None => ok("doc", Value::Null),
                }
            })
        }
        Request::Count { collection, filter } =>
            match db.count(collection, filter) {
                Ok(count) => ok("count", Value::Int(count as i64)),
                Err(e) => error(&e),
            }
        Request::Distinct { collection, field, filter } => {
            let values = match db.distinct(collection, field, filter) {
                Ok(values) => values,
                Err(e) => {
                    return error(&e);
                }
            };
            if values.iter().map(weigh).sum::<usize>() > MAX_REPLY {
                return too_big();
            }
            ok("values", Value::Array(values))
        }
        Request::ListCollections => {
            let names = db
                .collection_names()
                .into_iter()
                .map(|name| Value::String(name.to_string()))
                .collect();
            ok("collections", Value::Array(names))
        }
        Request::Aggregate { collection, pipeline } => {
            let reply = aggregate::run(db, collection, pipeline, |docs| {
                let mut size = 0;
                let mut out = Vec::new();
                for doc in docs {
                    let doc = doc?.into_owned();
                    size += weigh_document(&doc);
                    if size > MAX_REPLY {
                        return Ok(too_big());
                    }
                    out.push(Value::Document(doc));
                }
                Ok(ok("docs", Value::Array(out)))
            });
            match reply {
                Ok(Ok(reply)) => reply,
                Ok(Err(e)) | Err(e) => error(&e),
            }
        }
        Request::ListIndexes { collection } => {
            let indexes = db
                .list_indexes(collection)
                .into_iter()
                .map(|(fields, unique)| {
                    let fields = fields.into_iter().map(Value::String).collect();
                    Value::Document(
                        Document::from_pairs(
                            vec![("fields", Value::Array(fields)), ("unique", Value::Bool(unique))]
                        )
                    )
                })
                .collect();
            ok("indexes", Value::Array(indexes))
        }
        _ => error(&Error::bad_request("not a read request")),
    }
}

pub fn read_users(users: &UserStore) -> Document {
    let users = users
        .users()
        .into_iter()
        .map(|(name, grants)| {
            let mut pairs = vec![("name", Value::String(name.to_string()))];
            // what a client from before grants reads
            if let [Grant { db, collection: None, role }] = grants {
                if db == ALL {
                    pairs.push(("role", Value::String(role.name().to_string())));
                }
            }
            let list = grants
                .iter()
                .map(|grant| {
                    let mut pairs = vec![
                        ("db", Value::String(grant.db.clone())),
                        ("role", Value::String(grant.role.name().to_string()))
                    ];
                    if let Some(collection) = &grant.collection {
                        pairs.push(("collection", Value::String(collection.clone())));
                    }
                    Value::Document(Document::from_pairs(pairs))
                })
                .collect();
            pairs.push(("grants", Value::Array(list)));
            Value::Document(Document::from_pairs(pairs))
        })
        .collect();
    ok("users", Value::Array(users))
}

// no one reply is bigger than this, which a few big documents can come to
pub const MAX_REPLY: usize = 64 << 20;

fn weigh(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) => 4,
        Value::Int(n) => {
            let digits = n
                .unsigned_abs()
                .checked_ilog10()
                .map_or(1, |log| (log as usize) + 1);
            digits + usize::from(*n < 0)
        }
        Value::Float(_) => 3,
        Value::String(text) => text.len() + 2,
        Value::ObjectId(_) => 35,
        Value::Date(_) => 10,
        Value::Regex(re) => re.pattern.len() + re.options.len() + 60,
        Value::Array(items) => {
            2 + items.len().saturating_sub(1) + items.iter().map(weigh).sum::<usize>()
        }
        Value::Document(doc) => weigh_document(doc),
    }
}

fn weigh_document(doc: &Document) -> usize {
    let fields: usize = doc.fields
        .iter()
        .map(|(name, value)| name.len() + 3 + weigh(value))
        .sum();
    2 + doc.fields.len().saturating_sub(1) + fields
}

pub fn too_big() -> Document {
    error(&Error::limit("the reply would be too large, ask for fewer documents with limit"))
}

// whole log, and not one collection.
impl Request {
    pub fn exclusive(&self) -> bool {
        matches!(self, Request::Compact | Request::Drop { .. })
    }

    pub fn keys(&self) -> Result<Option<User>, Error> {
        match self {
            Request::CreateUser { password, grants, .. } => {
                User::with_grants(password, grants.clone()).map(Some)
            }
            Request::UpdateUser { password: Some(password), .. } => {
                User::with_grants(password, Vec::new()).map(Some)
            }
            _ => Ok(None),
        }
    }

    // the collection that has to exist before it runs, since only a caller with the whole database makes one
    pub fn creates(&self) -> Option<&str> {
        match self {
            | Request::Insert { collection, .. }
            | Request::InsertMany { collection, .. }
            | Request::CreateIndex { collection, .. } => Some(collection),
            Request::Aggregate { pipeline, .. } => pipeline.output().map(Output::collection),
            | Request::Update { collection, upsert: true, .. }
            | Request::FindOneAndUpdate { collection, upsert: true, .. }
            | Request::Replace { collection, upsert: true, .. } => Some(collection),
            _ => None,
        }
    }
}

#[cfg(test)]
pub fn write(db: &mut Database, request: Request) -> Document {
    if let Some(collection) = request.creates() {
        db.ensure_collection(collection);
    }
    let response = if request.exclusive() {
        write_exclusive(db, request)
    } else {
        write_shared(db, request)
    };
    db.compact_if_wanted();
    response
}

pub fn write_exclusive(db: &mut Database, request: Request) -> Document {
    let result = match request {
        Request::Compact => db.compact().map(|_| ("compacted", Value::Bool(true))),
        Request::Drop { collection } => {
            db.drop_collection(&collection).map(|dropped| ("dropped", Value::Bool(dropped)))
        }
        _ => Err(Error::bad_request("not a write that needs the whole database")),
    };

    match result {
        Ok((name, value)) => ok(name, value),
        Err(e) => error(&e),
    }
}

pub fn write_users(
    users: &mut UserStore,
    request: Request,
    keys: Result<Option<User>, Error>
) -> Document {
    let result = match request {
        Request::CreateUser { name, .. } => {
            match keys {
                Ok(Some(user)) =>
                    users.create_user(&name, user).map(|_| ("created", Value::Bool(true))),
                Ok(None) => Err(Error::bad_request("a user needs keys")),
                Err(e) => Err(e),
            }
        }
        Request::UpdateUser { name, grants, .. } => {
            keys.and_then(|keys| users.update_user(&name, keys, grants)).map(|_| (
                "updated",
                Value::Bool(true),
            ))
        }
        Request::DropUser { name } => {
            users.drop_user(&name).map(|_| ("dropped", Value::Bool(true)))
        }
        _ => Err(Error::bad_request("not a write to the users")),
    };

    match result {
        Ok((name, value)) => ok(name, value),
        Err(e) => error(&e),
    }
}

// the writes to one collection, which can run while others do. The collection has to exist if the request `creates` it
pub fn write_shared(db: &Database, request: Request) -> Document {
    let result = match request {
        Request::Insert { collection, doc } => {
            db.insert_in(&collection, doc).map(|id| ("id", Value::ObjectId(id)))
        }
        Request::Update { collection, filter, update, limit, upsert } => {
            let result = if upsert {
                db.upsert_in(&collection, &filter, &update, limit)
            } else {
                db.update_in(&collection, &filter, &update, limit).map(|count| (count, None))
            };
            return counted(result);
        }
        Request::InsertMany { collection, docs } => {
            db.insert_many_in(&collection, docs).map(|ids| (
                "ids",
                Value::Array(ids.into_iter().map(Value::ObjectId).collect()),
            ))
        }
        Request::FindOneAndUpdate {
            collection,
            filter,
            update,
            options,
            upsert,
            after,
            projection,
        } => {
            db.find_one_and_update_in(&collection, &filter, &update, &options, upsert, after).map(
                |doc| ("doc", projected(doc, &projection))
            )
        }
        Request::FindOneAndDelete { collection, filter, options, projection } => {
            db.find_one_and_delete_in(&collection, &filter, &options).map(|doc| (
                "doc",
                projected(doc, &projection),
            ))
        }
        Request::Replace { collection, filter, doc, options, upsert } => {
            return counted(db.replace_in(&collection, &filter, doc, &options, upsert));
        }
        Request::Aggregate { collection, pipeline } => {
            let written = match pipeline.output() {
                Some(output) =>
                    aggregate::collect(db, &collection, &pipeline).and_then(|docs| {
                        output.write(db, docs)
                    }),
                None => Err(Error::bad_request("not a write to a collection")),
            };
            return written_reply(written);
        }
        Request::Delete { collection, id } => {
            db.delete_in(&collection, &id).map(|deleted| ("deleted", Value::Int(deleted as i64)))
        }
        Request::DeleteMany { collection, filter, limit } => {
            db.delete_many_in(&collection, &filter, limit).map(|count| (
                "deleted",
                Value::Int(count as i64),
            ))
        }
        Request::CreateIndex { collection, fields, unique } => {
            db.create_index_in(&collection, &fields, unique).map(|created| (
                "created",
                Value::Bool(created),
            ))
        }
        Request::DropIndex { collection, fields } => {
            db.drop_index_in(&collection, &fields).map(|dropped| ("dropped", Value::Bool(dropped)))
        }
        _ => Err(Error::bad_request("not a write to a collection")),
    };

    match result {
        Ok((name, value)) => ok(name, value),
        Err(e) => error(&e),
    }
}

// like the reply to an aggregate that has no documents to give back
pub fn written_reply(result: Result<usize, Error>) -> Document {
    match result {
        Ok(count) => {
            ok_all(vec![("docs", Value::Array(Vec::new())), ("count", Value::Int(count as i64))])
        }
        Err(e) => error(&e),
    }
}

fn counted(result: Result<(usize, Option<ObjectId>), Error>) -> Document {
    match result {
        Ok((count, Some(id))) => {
            ok_all(vec![("count", Value::Int(count as i64)), ("upserted", Value::ObjectId(id))])
        }
        Ok((count, None)) => ok("count", Value::Int(count as i64)),
        Err(e) => error(&e),
    }
}

fn projected(doc: Option<Document>, projection: &Option<Projection>) -> Value {
    match (doc, projection) {
        (Some(doc), Some(projection)) => Value::Document(projection.apply(&doc)),
        (Some(doc), None) => Value::Document(doc),
        (None, _) => Value::Null,
    }
}

fn ok(name: &str, value: Value) -> Document {
    ok_all(vec![(name, value)])
}

fn ok_all(mut pairs: Vec<(&str, Value)>) -> Document {
    pairs.insert(0, ("ok", Value::Bool(true)));
    Document::from_pairs(pairs)
}

pub fn began() -> Document {
    ok("began", Value::Bool(true))
}

pub fn committed(ops: usize) -> Document {
    ok_all(vec![("committed", Value::Bool(true)), ("ops", Value::Int(ops as i64))])
}

pub fn aborted() -> Document {
    ok("aborted", Value::Bool(true))
}

pub fn ended(e: &Error) -> Document {
    with_ended(error(e))
}

pub fn with_ended(mut reply: Document) -> Document {
    reply.fields.insert("aborted", Value::Bool(true));
    reply
}

pub fn is_error(reply: &Document) -> bool {
    matches!(reply.fields.get("ok"), Some(Value::Bool(false)))
}

pub fn watching(token: &str) -> Document {
    ok_all(vec![("watching", Value::Bool(true)), ("token", Value::String(token.to_string()))])
}

pub fn replicating() -> Document {
    ok("replicating", Value::Bool(true))
}

pub fn selected_database(name: &str) -> Document {
    ok("db", Value::String(name.to_string()))
}

pub fn database_list(names: Vec<String>) -> Document {
    ok("databases", Value::Array(names.into_iter().map(Value::String).collect()))
}

pub fn dropped_database(count: usize) -> Document {
    ok("dropped", Value::Int(count as i64))
}

pub fn authenticated() -> Document {
    ok("authenticated", Value::Bool(true))
}

pub fn scram_reply(payload: &str) -> Document {
    ok("payload", Value::String(payload.to_string()))
}

// what a storage error says is for the log of the server, it can have paths in it
fn log_storage(detail: &str) {
    static LOG: Throttle = Throttle::new();
    if LOG.ready() {
        eprintln!("storage error: {}", detail);
    }
}

fn failure(code: &str, message: &str) -> Document {
    Document::from_pairs(
        vec![
            ("ok", Value::Bool(false)),
            ("code", Value::String(code.to_string())),
            ("error", Value::String(message.to_string()))
        ]
    )
}

pub fn error(error: &Error) -> Document {
    if let Error::Storage(detail) = error {
        log_storage(detail);
        return failure(error.code(), "storage error, the cause is in the output of the server");
    }
    failure(error.code(), error.message())
}

pub fn unconfirmed(error: &Error) -> Document {
    log_storage(error.message());
    failure(error.code(), "applied, but not confirmed on disk")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::json::to_json;

    fn run(db: &mut Database, line: &str) -> Document {
        match Request::parse(line) {
            Ok(request) if request.is_write() => write(db, request),
            Ok(request) => read(db, &request),
            Err(e) => error(&e),
        }
    }

    fn succeeded(reply: &Document) -> bool {
        matches!(reply.fields.get("ok"), Some(Value::Bool(true)))
    }

    fn inserted_id(db: &mut Database, doc: &str) -> String {
        let line = format!(r#"{{"cmd":"insert","collection":"users","doc":{}}}"#, doc);
        let reply = run(db, &line);
        assert!(succeeded(&reply));
        to_json(&reply.fields["id"])
    }

    #[test]
    fn insert_then_get() {
        let mut db = Database::new();
        let id = inserted_id(&mut db, r#"{"name":"Dylan"}"#);

        let reply = run(&mut db, &format!(r#"{{"cmd":"get","collection":"users","id":{}}}"#, id));
        assert!(succeeded(&reply));
        let Some(Value::Document(doc)) = reply.fields.get("doc") else { panic!("no doc") };
        assert!(doc.fields["name"].equals(&Value::String(String::from("Dylan"))));
    }

    #[test]
    fn get_of_a_missing_id_is_null() {
        let mut db = Database::new();
        let id = ObjectId::new();
        let reply = run(
            &mut db,
            &format!(r#"{{"cmd":"get","collection":"users","id":{{"$oid":"{}"}}}}"#, id)
        );
        assert!(succeeded(&reply));
        assert!(matches!(reply.fields.get("doc"), Some(Value::Null)));
    }

    #[test]
    fn find_with_and_without_a_filter() {
        let mut db = Database::new();
        inserted_id(&mut db, r#"{"age":10}"#);
        inserted_id(&mut db, r#"{"age":30}"#);

        let all = run(&mut db, r#"{"cmd":"find","collection":"users"}"#);
        assert!(matches!(all.fields.get("docs"), Some(Value::Array(docs)) if docs.len() == 2));

        let adults = run(
            &mut db,
            r#"{"cmd":"find","collection":"users","filter":{"age":{"$gt":18}}}"#
        );
        assert!(matches!(adults.fields.get("docs"), Some(Value::Array(docs)) if docs.len() == 1));
    }

    #[test]
    fn update_reports_the_count() {
        let mut db = Database::new();
        inserted_id(&mut db, r#"{"age":10}"#);
        inserted_id(&mut db, r#"{"age":30}"#);

        let line =
            r#"{"cmd":"update","collection":"users","filter":{"age":{"$gt":18}},"update":{"$inc":{"age":1}}}"#;
        let reply = run(&mut db, line);
        assert!(matches!(reply.fields.get("count"), Some(Value::Int(1))));
    }

    #[test]
    fn delete_reports_whether_it_removed_anything() {
        let mut db = Database::new();
        let id = inserted_id(&mut db, r#"{"name":"Dylan"}"#);
        let line = format!(r#"{{"cmd":"delete","collection":"users","id":{}}}"#, id);

        assert!(matches!(run(&mut db, &line).fields.get("deleted"), Some(Value::Int(1))));
        assert!(matches!(run(&mut db, &line).fields.get("deleted"), Some(Value::Int(0))));
    }

    #[test]
    fn bad_requests_get_an_error_reply() {
        let mut db = Database::new();
        let bad = [
            "not json",
            "[]",
            r#"{"collection":"users"}"#,
            r#"{"cmd":"find"}"#,
            r#"{"cmd":"explode","collection":"users"}"#,
            r#"{"cmd":"insert","collection":"users"}"#,
            r#"{"cmd":"get","collection":"users","id":"nope"}"#,
            r#"{"cmd":"createIndex","collection":"users"}"#,
            r#"{"cmd":"createIndex","collection":"users","field":"$x"}"#,
            r#"{"cmd":"find","collection":"users","filter":{"$nope":1}}"#,
            r#"{"cmd":"update","collection":"users","filter":{},"update":{"$nope":{"a":1}}}"#,
        ];
        for line in bad {
            if line.contains("$nope") {
                inserted_id(&mut db, r#"{"a":1}"#);
            }
            let reply = run(&mut db, line);
            assert!(!succeeded(&reply), "should fail: {}", line);
            assert!(matches!(reply.fields.get("error"), Some(Value::String(_))), "{}", line);
        }
    }

    #[test]
    fn create_index_reports_whether_it_was_new() {
        let mut db = Database::new();
        let line = r#"{"cmd":"createIndex","collection":"users","field":"age"}"#;
        assert!(matches!(run(&mut db, line).fields.get("created"), Some(Value::Bool(true))));
        assert!(matches!(run(&mut db, line).fields.get("created"), Some(Value::Bool(false))));

        inserted_id(&mut db, r#"{"age":30}"#);
        let found = run(&mut db, r#"{"cmd":"find","collection":"users","filter":{"age":30}}"#);
        assert!(matches!(found.fields.get("docs"), Some(Value::Array(docs)) if docs.len() == 1));
    }

    fn listed(reply: &Document) -> Vec<(Vec<String>, bool)> {
        let Some(Value::Array(indexes)) = reply.fields.get("indexes") else {
            panic!("no indexes in the reply");
        };
        indexes
            .iter()
            .map(|index| {
                let Value::Document(index) = index else {
                    panic!("an index is a document");
                };
                let Some(Value::Array(fields)) = index.fields.get("fields") else {
                    panic!("an index has fields");
                };
                let fields = fields
                    .iter()
                    .map(|field| to_json(field).trim_matches('"').to_string())
                    .collect();
                (fields, matches!(index.fields.get("unique"), Some(Value::Bool(true))))
            })
            .collect()
    }

    fn flag(reply: &Document, name: &str) -> bool {
        matches!(reply.fields.get(name), Some(Value::Bool(true)))
    }

    #[test]
    fn indexes_can_be_unique_or_compound_and_are_listed_and_dropped() {
        let mut db = Database::new();
        let make = |extra: &str| {
            format!(r#"{{"cmd":"createIndex","collection":"users","fields":["a","b"]{}}}"#, extra)
        };
        let unique = make(r#","unique":true"#);

        let reply = run(&mut db, &unique);
        assert!(succeeded(&reply) && flag(&reply, "created"));
        let reply = run(&mut db, &unique);
        assert!(succeeded(&reply) && !flag(&reply, "created"));
        assert_eq!(code(&run(&mut db, &make(""))), "invalid");
        let one = r#"{"cmd":"createIndex","collection":"users","field":"c","unique":false}"#;
        assert!(flag(&run(&mut db, one), "created"));
        assert!(!flag(&run(&mut db, one), "created"));

        let list = r#"{"cmd":"listIndexes","collection":"users"}"#;
        let names = |names: &[&str]|
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>();
        assert_eq!(
            listed(&run(&mut db, list)),
            vec![(names(&["a", "b"]), true), (names(&["c"]), false)]
        );
        inserted_id(&mut db, r#"{"a":1,"b":2}"#);
        let insert = r#"{"cmd":"insert","collection":"users","doc":{"a":1,"b":2}}"#;
        assert_eq!(code(&run(&mut db, insert)), "duplicate_key");

        let drop = r#"{"cmd":"dropIndex","collection":"users","fields":["a","b"]}"#;
        assert!(flag(&run(&mut db, drop), "dropped"));
        let reply = run(&mut db, drop);
        assert!(succeeded(&reply) && !flag(&reply, "dropped"));
        inserted_id(&mut db, r#"{"a":1,"b":2}"#);
        let drop_one = r#"{"cmd":"dropIndex","collection":"users","field":"c"}"#;
        assert!(flag(&run(&mut db, drop_one), "dropped"));
        assert!(listed(&run(&mut db, list)).is_empty());
        let nothing = run(&mut db, r#"{"cmd":"listIndexes","collection":"nope"}"#);
        assert!(listed(&nothing).is_empty());
        let missing = run(&mut db, r#"{"cmd":"dropIndex","collection":"nope","field":"a"}"#);
        assert!(succeeded(&missing) && !flag(&missing, "dropped"));
    }

    #[test]
    fn a_unique_index_cannot_be_made_over_duplicates_and_nothing_is_made() {
        let mut db = Database::new();
        inserted_id(&mut db, r#"{"a":1}"#);
        inserted_id(&mut db, r#"{"a":1}"#);
        let line = r#"{"cmd":"createIndex","collection":"users","field":"a","unique":true}"#;
        assert_eq!(code(&run(&mut db, line)), "duplicate_key");
        let list = run(&mut db, r#"{"cmd":"listIndexes","collection":"users"}"#);
        assert!(
            matches!(list.fields.get("indexes"), Some(Value::Array(found)) if found.is_empty())
        );
    }

    #[test]
    fn bad_index_requests_are_refused() {
        let mut db = Database::new();
        for line in [
            r#"{"cmd":"createIndex","collection":"c","field":"a","fields":["a","b"]}"#,
            r#"{"cmd":"createIndex","collection":"c","fields":"a"}"#,
            r#"{"cmd":"createIndex","collection":"c","fields":["a",1]}"#,
            r#"{"cmd":"createIndex","collection":"c","fields":[]}"#,
            r#"{"cmd":"createIndex","collection":"c","fields":["a","a"]}"#,
            r#"{"cmd":"createIndex","collection":"c","fields":["a","$b"]}"#,
            r#"{"cmd":"createIndex","collection":"c","field":"a","unique":1}"#,
            r#"{"cmd":"dropIndex","collection":"c"}"#,
            r#"{"cmd":"dropIndex","collection":"c","fields":[]}"#,
            r#"{"cmd":"listIndexes"}"#,
        ] {
            assert!(!succeeded(&run(&mut db, line)), "{}", line);
        }
    }

    #[test]
    fn compact_works_on_a_database_with_a_log() {
        let path = std::path::PathBuf::from(
            format!("target/ferrite_proto_{}.log", std::process::id())
        );
        let _ = std::fs::remove_file(&path);

        let mut db = Database::open(&path, crate::storage::log::SyncPolicy::Always).unwrap();
        inserted_id(&mut db, r#"{"name":"Dylan"}"#);
        assert!(succeeded(&run(&mut db, r#"{"cmd":"compact"}"#)));

        assert!(!succeeded(&run(&mut Database::new(), r#"{"cmd":"compact"}"#)));
        drop(db);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn auth_needs_a_token_and_no_collection() {
        assert!(
            matches!(Request::parse(r#"{"cmd":"auth","token":"abc"}"#), Ok(Request::Auth { token }) if token == "abc")
        );
        assert!(Request::parse(r#"{"cmd":"auth"}"#).is_err());
        assert!(Request::parse(r#"{"cmd":"auth","token":5}"#).is_err());
    }

    fn number(reply: &Document, name: &str) -> i64 {
        match reply.fields.get(name) {
            Some(Value::Int(n)) => *n,
            other =>
                panic!(
                    "{} is not a number: {}",
                    name,
                    other.map_or(String::from("missing"), to_json)
                ),
        }
    }

    fn people(db: &mut Database) {
        for age in [10, 20, 30, 40] {
            inserted_id(db, &format!(r#"{{"age":{}}}"#, age));
        }
    }

    #[test]
    fn count_with_and_without_a_filter() {
        let mut db = Database::new();
        people(&mut db);

        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"users"}"#), "count"), 4);
        let line = r#"{"cmd":"count","collection":"users","filter":{"age":{"$gt":15}}}"#;
        assert_eq!(number(&run(&mut db, line), "count"), 3);
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"nope"}"#), "count"), 0);
        assert!(
            !succeeded(&run(&mut db, r#"{"cmd":"count","collection":"users","filter":{"$x":1}}"#))
        );
    }

    #[test]
    fn delete_by_filter() {
        let mut db = Database::new();
        people(&mut db);

        let line = r#"{"cmd":"delete","collection":"users","filter":{"age":{"$gt":15}}}"#;
        assert_eq!(number(&run(&mut db, line), "deleted"), 3);
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"users"}"#), "count"), 1);
        assert_eq!(number(&run(&mut db, line), "deleted"), 0);
    }

    #[test]
    fn delete_with_a_limit_removes_that_many() {
        let mut db = Database::new();
        people(&mut db);

        let line = r#"{"cmd":"delete","collection":"users","filter":{"age":{"$gt":0}},"limit":1}"#;
        assert_eq!(number(&run(&mut db, line), "deleted"), 1);
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"users"}"#), "count"), 3);

        let line = r#"{"cmd":"delete","collection":"users","filter":{},"limit":10}"#;
        assert_eq!(number(&run(&mut db, line), "deleted"), 3);
    }

    #[test]
    fn delete_with_an_empty_filter_removes_everything() {
        let mut db = Database::new();
        people(&mut db);
        let line = r#"{"cmd":"delete","collection":"users","filter":{}}"#;
        assert_eq!(number(&run(&mut db, line), "deleted"), 4);
    }

    #[test]
    fn update_with_a_limit_changes_that_many() {
        let mut db = Database::new();
        people(&mut db);

        let line =
            r#"{"cmd":"update","collection":"users","filter":{"age":{"$gt":0}},"update":{"$set":{"seen":true}},"limit":2}"#;
        assert_eq!(number(&run(&mut db, line), "count"), 2);
        let seen = run(&mut db, r#"{"cmd":"count","collection":"users","filter":{"seen":true}}"#);
        assert_eq!(number(&seen, "count"), 2);

        let all =
            r#"{"cmd":"update","collection":"users","filter":{},"update":{"$set":{"seen":true}}}"#;
        assert_eq!(number(&run(&mut db, all), "count"), 4);
    }

    #[test]
    fn delete_needs_exactly_one_of_id_and_filter() {
        let mut db = Database::new();
        let id = inserted_id(&mut db, r#"{"a":1}"#);

        let both = format!(r#"{{"cmd":"delete","collection":"users","id":{},"filter":{{}}}}"#, id);
        assert!(!succeeded(&run(&mut db, &both)));
        assert!(!succeeded(&run(&mut db, r#"{"cmd":"delete","collection":"users"}"#)));
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"users"}"#), "count"), 1);
    }

    #[test]
    fn limit_has_to_be_a_whole_number_of_at_least_one() {
        let mut db = Database::new();
        people(&mut db);

        for limit in ["0", "-1", "1.5", "\"2\"", "null", "true"] {
            let delete =
                format!(r#"{{"cmd":"delete","collection":"users","filter":{{}},"limit":{}}}"#, limit);
            let update =
                format!(r#"{{"cmd":"update","collection":"users","filter":{{}},"update":{{"$set":{{"a":1}}}},"limit":{}}}"#, limit);
            assert!(!succeeded(&run(&mut db, &delete)), "{}", delete);
            assert!(!succeeded(&run(&mut db, &update)), "{}", update);
        }
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"users"}"#), "count"), 4);
    }

    fn ages_in(reply: &Document) -> Vec<i64> {
        let Some(Value::Array(docs)) = reply.fields.get("docs") else { panic!("no docs") };
        docs.iter()
            .map(|d| {
                match d {
                    Value::Document(d) =>
                        match d.fields.get("age") {
                            Some(Value::Int(n)) => *n,
                            _ => -1,
                        }
                    _ => -2,
                }
            })
            .collect()
    }

    #[test]
    fn find_with_sort_skip_and_limit() {
        let mut db = Database::new();
        people(&mut db);

        let find = |db: &mut Database, extra: &str| {
            ages_in(&run(db, &format!(r#"{{"cmd":"find","collection":"users"{}}}"#, extra)))
        };

        assert_eq!(find(&mut db, r#","sort":{"age":1}"#), vec![10, 20, 30, 40]);
        assert_eq!(find(&mut db, r#","sort":{"age":-1}"#), vec![40, 30, 20, 10]);
        assert_eq!(find(&mut db, r#","sort":{"age":-1},"limit":2"#), vec![40, 30]);
        assert_eq!(find(&mut db, r#","sort":{"age":1},"skip":1,"limit":2"#), vec![20, 30]);
        assert_eq!(find(&mut db, r#","sort":{"age":1},"skip":3"#), vec![40]);
        assert_eq!(find(&mut db, r#","sort":{"age":1},"skip":9"#), Vec::<i64>::new());
        assert_eq!(find(&mut db, r#","sort":[["age",-1]],"limit":1"#), vec![40]);
        assert_eq!(find(&mut db, r#","sort":[],"limit":1"#).len(), 1);
        assert_eq!(find(&mut db, r#","skip":0"#).len(), 4);
        assert_eq!(
            find(&mut db, r#","filter":{"age":{"$gt":15}},"sort":{"age":1},"limit":1"#),
            vec![20]
        );
    }

    #[test]
    fn find_sorts_on_several_fields_with_a_list() {
        let mut db = Database::new();
        for (a, b) in [
            (1, 2),
            (1, 1),
            (2, 5),
            (2, 4),
        ] {
            let doc = format!(r#"{{"age":{},"rank":{}}}"#, a, b);
            inserted_id(&mut db, &doc);
        }

        let line = r#"{"cmd":"find","collection":"users","sort":[["age",-1],["rank",1]]}"#;
        let reply = run(&mut db, line);
        let Some(Value::Array(docs)) = reply.fields.get("docs") else { panic!("no docs") };
        let ranks: Vec<i64> = docs
            .iter()
            .map(|d| {
                match d {
                    Value::Document(d) =>
                        match d.fields.get("rank") {
                            Some(Value::Int(n)) => *n,
                            _ => -1,
                        }
                    _ => -2,
                }
            })
            .collect();
        assert_eq!(ranks, vec![4, 5, 1, 2]);
    }

    #[test]
    fn bad_find_options_are_errors() {
        let mut db = Database::new();
        people(&mut db);

        let bad = [
            r#""sort":{"age":2}"#,
            r#""sort":{"age":0}"#,
            r#""sort":{"age":"asc"}"#,
            r#""sort":{"age":1,"name":1}"#,
            r#""sort":"age""#,
            r#""sort":5"#,
            r#""sort":[["age"]]"#,
            r#""sort":[["age",1,2]]"#,
            r#""sort":[[5,1]]"#,
            r#""sort":["age"]"#,
            r#""limit":0"#,
            r#""limit":-3"#,
            r#""limit":"2""#,
            r#""limit":1.5"#,
            r#""skip":-1"#,
            r#""skip":"1""#,
            r#""skip":null"#,
        ];
        for extra in bad {
            let line = format!(r#"{{"cmd":"find","collection":"users",{}}}"#, extra);
            assert!(!succeeded(&run(&mut db, &line)), "{}", line);
        }
    }

    #[test]
    fn paths_work_end_to_end() {
        let mut db = Database::new();
        inserted_id(&mut db, r#"{"name":"a","address":{"city":{"name":"Leeds"},"zip":10}}"#);
        inserted_id(&mut db, r#"{"name":"b","address":{"city":{"name":"York"},"zip":20}}"#);
        inserted_id(&mut db, r#"{"name":"c"}"#);

        let count = |db: &mut Database, filter: &str| {
            let line = format!(r#"{{"cmd":"count","collection":"users","filter":{}}}"#, filter);
            number(&run(db, &line), "count")
        };
        assert_eq!(count(&mut db, r#"{"address.city.name":"Leeds"}"#), 1);
        assert_eq!(count(&mut db, r#"{"address.zip":{"$gte":10}}"#), 2);

        assert!(
            succeeded(
                &run(&mut db, r#"{"cmd":"createIndex","collection":"users","field":"address.zip"}"#)
            )
        );
        assert_eq!(count(&mut db, r#"{"address.zip":{"$gte":10}}"#), 2);
        assert_eq!(count(&mut db, r#"{"address.zip":20}"#), 1);

        let update =
            r#"{"cmd":"update","collection":"users","filter":{"name":"c"},"update":{"$set":{"address.zip":20,"address.city.name":"Hull"}}}"#;
        assert_eq!(number(&run(&mut db, update), "count"), 1);
        assert_eq!(count(&mut db, r#"{"address.zip":20}"#), 2);

        let sorted = run(
            &mut db,
            r#"{"cmd":"find","collection":"users","filter":{"address.zip":{"$gt":0}},"sort":{"address.city.name":-1}}"#
        );
        let Some(Value::Array(docs)) = sorted.fields.get("docs") else { panic!("no docs") };
        let names: Vec<_> = docs
            .iter()
            .map(|d| {
                match d {
                    Value::Document(d) => d.text_field("name").unwrap(),
                    _ => String::new(),
                }
            })
            .collect();
        assert_eq!(names, ["b", "a", "c"]);
    }

    #[test]
    fn insert_refuses_dots_and_dollars_in_field_names() {
        let mut db = Database::new();
        for doc in [
            r#"{"a.b":1}"#,
            r#"{"$a":1}"#,
            r#"{"x":{"y.z":1}}"#,
            r#"{"x":[{"$y":1}]}"#,
            r#"{"":1}"#,
        ] {
            let line = format!(r#"{{"cmd":"insert","collection":"users","doc":{}}}"#, doc);
            assert!(!succeeded(&run(&mut db, &line)), "{}", doc);
        }
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"users"}"#), "count"), 0);
    }

    #[test]
    fn arrays_work_end_to_end() {
        let mut db = Database::new();
        inserted_id(
            &mut db,
            r#"{"name":"a","tags":["red","blue"],"scores":[1,9],"items":[{"p":5,"q":1},{"p":20,"q":3}]}"#
        );
        inserted_id(
            &mut db,
            r#"{"name":"b","tags":["green"],"scores":[5],"items":[{"p":7,"q":9}]}"#
        );
        inserted_id(&mut db, r#"{"name":"c","tags":"red"}"#);

        let count = |db: &mut Database, filter: &str| {
            let line = format!(r#"{{"cmd":"count","collection":"users","filter":{}}}"#, filter);
            number(&run(db, &line), "count")
        };
        let checks = |db: &mut Database| {
            assert_eq!(count(db, r#"{"tags":"red"}"#), 2);
            assert_eq!(count(db, r#"{"tags":{"$in":["green","blue"]}}"#), 2);
            assert_eq!(count(db, r#"{"tags":{"$all":["red","blue"]}}"#), 1);
            assert_eq!(count(db, r#"{"tags":{"$size":1}}"#), 1);
            assert_eq!(count(db, r#"{"tags":{"$ne":"red"}}"#), 1);
            assert_eq!(count(db, r#"{"scores":{"$gt":4,"$lt":2}}"#), 1);
            assert_eq!(count(db, r#"{"scores":{"$elemMatch":{"$gt":4,"$lt":2}}}"#), 0);
            assert_eq!(count(db, r#"{"scores.0":1}"#), 1);
            assert_eq!(count(db, r#"{"items.p":{"$gte":20}}"#), 1);
            assert_eq!(count(db, r#"{"items":{"$elemMatch":{"p":{"$gt":6},"q":{"$gt":5}}}}"#), 1);
            assert_eq!(count(db, r#"{"items":{"$elemMatch":{"p":{"$gt":6},"q":{"$lt":2}}}}"#), 0);
        };
        checks(&mut db);

        for field in ["tags", "scores", "items.p"] {
            let line =
                format!(r#"{{"cmd":"createIndex","collection":"users","field":"{}"}}"#, field);
            assert!(succeeded(&run(&mut db, &line)));
        }
        checks(&mut db);

        let update =
            r#"{"cmd":"update","collection":"users","filter":{"name":"a"},"update":{"$set":{"tags.1":"purple","items.0.p":6},"$inc":{"scores.2":2}}}"#;
        assert_eq!(number(&run(&mut db, update), "count"), 1);
        assert_eq!(count(&mut db, r#"{"tags":"blue"}"#), 0);
        assert_eq!(count(&mut db, r#"{"tags":"purple"}"#), 1);
        assert_eq!(count(&mut db, r#"{"items.p":{"$lt":7,"$gt":5}}"#), 1);
        assert_eq!(count(&mut db, r#"{"scores":{"$size":3}}"#), 1);

        let too_far =
            r#"{"cmd":"update","collection":"users","filter":{"name":"a"},"update":{"$set":{"tags.9":"x"}}}"#;
        assert!(!succeeded(&run(&mut db, too_far)));
        assert_eq!(count(&mut db, r#"{"tags":"x"}"#), 0);
    }

    #[test]
    fn bad_array_operators_are_errors() {
        let mut db = Database::new();
        inserted_id(&mut db, r#"{"a":[1]}"#);
        for filter in [
            r#"{"a":{"$all":1}}"#,
            r#"{"a":{"$size":-1}}"#,
            r#"{"a":{"$size":"1"}}"#,
            r#"{"a":{"$elemMatch":5}}"#,
            r#"{"a":{"$elemMatch":{"$nope":1}}}"#,
        ] {
            let line = format!(r#"{{"cmd":"find","collection":"users","filter":{}}}"#, filter);
            assert!(!succeeded(&run(&mut db, &line)), "{}", filter);
        }
    }

    fn code_of(db: &mut Database, line: &str) -> String {
        let reply = run(db, line);
        assert!(!succeeded(&reply), "{} should have failed", line);
        let Some(Value::String(code)) = reply.fields.get("code") else {
            panic!("no code in the reply to {}", line)
        };
        assert!(
            matches!(reply.fields.get("error"), Some(Value::String(m)) if !m.is_empty()),
            "{}",
            line
        );
        code.clone()
    }

    #[test]
    fn every_error_reply_has_a_code_that_says_whose_mistake_it_is() {
        let mut db = Database::new();
        let id = inserted_id(&mut db, r#"{"name":"a","n":5}"#);
        let taken = format!(r#"{{"cmd":"insert","collection":"users","doc":{{"_id":{}}}}}"#, id);
        let deep = format!(
            r#"{{"cmd":"insert","collection":"users","doc":{{"a":{}}}}}"#,
            "[".repeat(300)
        );

        let cases: Vec<(&str, String)> = vec![
            ("bad_request", String::from("not json")),
            ("bad_request", String::from("[]")),
            ("bad_request", String::from(r#"{"collection":"users"}"#)),
            ("bad_request", String::from(r#"{"cmd":"explode","collection":"users"}"#)),
            ("bad_request", String::from(r#"{"cmd":"insert","collection":"users"}"#)),
            ("bad_request", String::from(r#"{"cmd":"find","collection":"users","limit":0}"#)),
            ("bad_request", String::from(r#"{"cmd":"find","collection":"users","sort":{"a":2}}"#)),
            ("bad_request", String::from(r#"{"cmd":"delete","collection":"users"}"#)),
            ("bad_request", String::from(r#"{"cmd":"get","collection":"users","id":"nope"}"#)),
            (
                "invalid",
                String::from(r#"{"cmd":"find","collection":"users","filter":{"$nope":1}}"#),
            ),
            (
                "invalid",
                String::from(r#"{"cmd":"find","collection":"users","filter":{"n":{"$in":1}}}"#),
            ),
            ("invalid", String::from(r#"{"cmd":"insert","collection":"users","doc":{"a.b":1}}"#)),
            ("invalid", String::from(r#"{"cmd":"insert","collection":"users","doc":{"_id":5}}"#)),
            (
                "invalid",
                String::from(
                    r#"{"cmd":"update","collection":"users","filter":{},"update":{"$inc":{"name":1}}}"#
                ),
            ),
            (
                "invalid",
                String::from(
                    r#"{"cmd":"update","collection":"users","filter":{},"update":{"$set":{"_id":1}}}"#
                ),
            ),
            (
                "invalid",
                String::from(
                    r#"{"cmd":"update","collection":"users","filter":{},"update":{"$nope":{"a":1}}}"#
                ),
            ),
            ("invalid", String::from(r#"{"cmd":"createIndex","collection":"users","field":"$x"}"#)),
            ("invalid", String::from(r#"{"cmd":"compact"}"#)),
            ("duplicate", taken),
            ("limit", deep)
        ];
        for (code, line) in cases {
            assert_eq!(code_of(&mut db, &line), code, "{}", line);
        }
    }

    fn run_users(users: &mut UserStore, line: &str) -> Document {
        match Request::parse(line) {
            Ok(Request::Users) => read_users(users),
            Ok(request) => {
                let keys = request.keys();
                write_users(users, request, keys)
            }
            Err(e) => error(&e),
        }
    }

    fn code(reply: &Document) -> &str {
        match reply.fields.get("code") {
            Some(Value::String(code)) => code,
            _ => "",
        }
    }

    #[test]
    fn users_are_made_listed_changed_and_dropped_with_commands() {
        let mut users = UserStore::new();
        let first = run_users(
            &mut users,
            r#"{"cmd":"createUser","user":"alice","password":"correct horse","role":"readWrite"}"#
        );
        assert_eq!(code(&first), "invalid");
        let boss = run_users(
            &mut users,
            r#"{"cmd":"createUser","user":"boss","password":"boss password","role":"admin"}"#
        );
        assert!(succeeded(&boss));
        let made = run_users(
            &mut users,
            r#"{"cmd":"createUser","user":"alice","password":"correct horse","role":"readWrite"}"#
        );
        assert!(succeeded(&made), "{}", to_json(&Value::Document(made)));
        assert!(matches!(made.fields.get("created"), Some(Value::Bool(true))));

        let again = run_users(
            &mut users,
            r#"{"cmd":"createUser","user":"alice","password":"correct horse","role":"read"}"#
        );
        assert!(!succeeded(&again));
        assert_eq!(code(&again), "duplicate");

        let short = run_users(
            &mut users,
            r#"{"cmd":"createUser","user":"bob","password":"short","role":"read"}"#
        );
        assert_eq!(code(&short), "invalid");

        let listing = run_users(&mut users, r#"{"cmd":"users"}"#);
        let text = to_json(&Value::Document(listing));
        assert_eq!(
            text,
            r#"{"ok":true,"users":[{"grants":[{"db":"*","role":"readWrite"}],"name":"alice","role":"readWrite"},{"grants":[{"db":"*","role":"admin"}],"name":"boss","role":"admin"}]}"#
        );

        let changed = run_users(
            &mut users,
            r#"{"cmd":"updateUser","user":"alice","role":"admin"}"#
        );
        assert!(succeeded(&changed));
        let changed = run_users(
            &mut users,
            r#"{"cmd":"updateUser","user":"alice","password":"another password"}"#
        );
        assert!(succeeded(&changed));
        let all_admin = [Grant::all(Role::Admin)];
        assert_eq!(users.users(), vec![("alice", &all_admin[..]), ("boss", &all_admin[..])]);
        let nobody = run_users(&mut users, r#"{"cmd":"updateUser","user":"zed","role":"read"}"#);
        assert_eq!(code(&nobody), "invalid");

        assert!(succeeded(&run_users(&mut users, r#"{"cmd":"dropUser","user":"alice"}"#)));
        assert_eq!(code(&run_users(&mut users, r#"{"cmd":"dropUser","user":"alice"}"#)), "invalid");
    }

    #[test]
    fn user_commands_with_something_missing_or_wrong_are_bad_requests() {
        let mut db = Database::new();
        for line in [
            r#"{"cmd":"createUser","user":"a","password":"correct horse"}"#,
            r#"{"cmd":"createUser","user":"a","role":"read"}"#,
            r#"{"cmd":"createUser","password":"correct horse","role":"read"}"#,
            r#"{"cmd":"createUser","user":"a","password":"correct horse","role":"root"}"#,
            r#"{"cmd":"createUser","user":"a","password":5,"role":"read"}"#,
            r#"{"cmd":"updateUser","user":"a"}"#,
            r#"{"cmd":"updateUser","user":"a","role":"root"}"#,
            r#"{"cmd":"updateUser","role":"read"}"#,
            r#"{"cmd":"dropUser"}"#,
            r#"{"cmd":"scramStart"}"#,
            r#"{"cmd":"scramFinish","payload":1}"#,
        ] {
            let reply = run(&mut db, line);
            assert_eq!(code(&reply), "bad_request", "{}", line);
        }
    }

    #[test]
    fn aggregate_answers_with_docs_like_find() {
        let mut db = Database::new();
        for doc in [
            r#"{"city":"oslo","n":1}"#,
            r#"{"city":"oslo","n":2}"#,
            r#"{"city":"rome","n":5}"#,
        ] {
            inserted_id(&mut db, doc);
        }
        let reply = run(
            &mut db,
            r#"{"cmd":"aggregate","collection":"users","pipeline":[{"$group":{"_id":"$city","total":{"$sum":"$n"}}},{"$sort":{"_id":1}}]}"#
        );
        assert!(succeeded(&reply));
        assert_eq!(
            to_json(&reply.fields["docs"]),
            r#"[{"_id":"oslo","total":3},{"_id":"rome","total":5}]"#
        );

        let reply = run(
            &mut db,
            r#"{"cmd":"aggregate","collection":"nothing","pipeline":[{"$count":"n"}]}"#
        );
        assert!(succeeded(&reply));
        assert_eq!(to_json(&reply.fields["docs"]), "[]");
    }

    #[test]
    fn aggregate_with_an_out_or_merge_writes_and_says_how_many() {
        let mut db = Database::new();
        for doc in [r#"{"n":1}"#, r#"{"n":2}"#, r#"{"n":3}"#] {
            inserted_id(&mut db, doc);
        }
        let out = r#"{"cmd":"aggregate","collection":"users","pipeline":[{"$match":{"n":{"$gt":1}}},{"$out":"big"}]}"#;
        let request = Request::parse(out).unwrap();
        assert!(request.is_write());
        assert_eq!(request.needs(), Role::ReadWrite);
        assert_eq!(request.creates(), Some("big"));
        assert_eq!(request.output_database(), None);
        let reply = run(&mut db, out);
        assert!(succeeded(&reply));
        assert_eq!(to_json(&reply.fields["docs"]), "[]");
        assert_eq!(to_json(&reply.fields["count"]), "2");
        let reply = run(&mut db, r#"{"cmd":"aggregate","collection":"big","pipeline":[{"$count":"n"}]}"#);
        assert_eq!(to_json(&reply.fields["docs"]), r#"[{"n":2}]"#);

        let merge = r#"{"cmd":"aggregate","collection":"users","pipeline":[{"$merge":{"into":"big","whenNotMatched":"discard"}}]}"#;
        let reply = run(&mut db, merge);
        assert_eq!(to_json(&reply.fields["count"]), "2");
        let reply = run(&mut db, r#"{"cmd":"aggregate","collection":"big","pipeline":[{"$count":"n"}]}"#);
        assert_eq!(to_json(&reply.fields["docs"]), r#"[{"n":2}]"#);

        let elsewhere = r#"{"cmd":"aggregate","collection":"users","pipeline":[{"$out":{"db":"other","coll":"x"}}]}"#;
        assert_eq!(Request::parse(elsewhere).unwrap().output_database(), Some("other"));
        let bad = r#"{"cmd":"aggregate","collection":"users","pipeline":[{"$out":"a"},{"$limit":1}]}"#;
        assert_eq!(code_of(&mut db, bad), "invalid");
        let clash = r#"{"cmd":"aggregate","collection":"users","pipeline":[{"$group":{"_id":"$n"}},{"$out":"a"}]}"#;
        assert_eq!(code_of(&mut db, clash), "invalid");
    }

    #[test]
    fn aggregate_with_a_bad_pipeline_is_an_error_and_not_a_panic() {
        let mut db = Database::new();
        inserted_id(&mut db, r#"{"a":1}"#);
        for (line, kind) in [
            (r#"{"cmd":"aggregate","collection":"users"}"#, "bad_request"),
            (r#"{"cmd":"aggregate","collection":"users","pipeline":{}}"#, "bad_request"),
            (r#"{"cmd":"aggregate","collection":"users","pipeline":[1]}"#, "bad_request"),
            (r#"{"cmd":"aggregate","collection":"users","pipeline":[{"$collStats":{}}]}"#, "invalid"),
            (r#"{"cmd":"aggregate","pipeline":[]}"#, "bad_request"),
            (
                r#"{"cmd":"aggregate","collection":"users","pipeline":[{"$project":{"x":{"$divide":[1,0]}}}]}"#,
                "invalid",
            ),
        ] {
            assert_eq!(code(&run(&mut db, line)), kind, "{}", line);
        }
    }

    #[test]
    fn aggregate_replies_are_cut_off_at_the_reply_limit() {
        let mut db = Database::new();
        let text = "x".repeat(1 << 20);
        for _ in 0..8 {
            inserted_id(&mut db, &format!(r#"{{"t":"{}"}}"#, text));
        }
        let copies = r#"{"a":"$t","b":"$t","c":"$t","d":"$t","e":"$t","f":"$t","g":"$t","h":"$t"}"#;
        let line = |limit: usize| {
            format!(
                r#"{{"cmd":"aggregate","collection":"users","pipeline":[{{"$addFields":{}}},{{"$limit":{}}}]}}"#,
                copies,
                limit
            )
        };
        assert!(succeeded(&run(&mut db, &line(2))));
        let reply = run(&mut db, &line(8));
        assert_eq!(code(&reply), "limit");
        assert!(
            matches!(reply.fields.get("error"), Some(Value::String(m)) if m.contains("reply would be too large"))
        );
    }

    #[test]
    fn what_a_command_needs_is_a_role_that_includes_what_it_does() {
        let needs = |line: &str| Request::parse(line).ok().unwrap().needs();
        for line in [
            r#"{"cmd":"find","collection":"c"}"#,
            r#"{"cmd":"count","collection":"c"}"#,
            r#"{"cmd":"aggregate","collection":"c","pipeline":[]}"#,
            r#"{"cmd":"get","collection":"c","id":{"$oid":"000000000000000000000000"}}"#,
            r#"{"cmd":"listIndexes","collection":"c"}"#,
        ] {
            assert_eq!(needs(line), Role::Read, "{}", line);
        }
        for line in [
            r#"{"cmd":"insert","collection":"c","doc":{}}"#,
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"a":1}}}"#,
            r#"{"cmd":"delete","collection":"c","filter":{}}"#,
            r#"{"cmd":"delete","collection":"c","id":{"$oid":"000000000000000000000000"}}"#,
            r#"{"cmd":"createIndex","collection":"c","field":"a"}"#,
            r#"{"cmd":"createIndex","collection":"c","fields":["a","b"],"unique":true}"#,
            r#"{"cmd":"dropIndex","collection":"c","field":"a"}"#,
        ] {
            assert_eq!(needs(line), Role::ReadWrite, "{}", line);
        }
        for line in [
            r#"{"cmd":"compact"}"#,
            r#"{"cmd":"users"}"#,
            r#"{"cmd":"dropUser","user":"a"}"#,
            r#"{"cmd":"updateUser","user":"a","role":"read"}"#,
            r#"{"cmd":"createUser","user":"a","password":"correct horse","role":"read"}"#,
        ] {
            assert_eq!(needs(line), Role::Admin, "{}", line);
        }
        assert!(Role::Read < Role::ReadWrite && Role::ReadWrite < Role::Admin);
    }

    #[test]
    fn array_filters_come_with_the_update_and_are_checked() {
        let mut db = Database::new();
        run(&mut db, r#"{"cmd":"insert","collection":"c","doc":{"n":1,"g":[1,5,9]}}"#);
        let changed = run(
            &mut db,
            r#"{"cmd":"update","collection":"c","filter":{"n":1},"update":{"$set":{"g.$[big]":0}},"arrayFilters":[{"big":{"$gte":5}}]}"#
        );
        assert!(succeeded(&changed), "{}", to_json(&Value::Document(changed)));
        let found = run(&mut db, r#"{"cmd":"find","collection":"c","filter":{"g":[1,0,0]}}"#);
        assert!(matches!(found.fields.get("docs"), Some(Value::Array(docs)) if docs.len() == 1));

        let by_position = run(
            &mut db,
            r#"{"cmd":"update","collection":"c","filter":{"g":0},"update":{"$inc":{"g.$":7}}}"#
        );
        assert!(succeeded(&by_position));
        let found = run(&mut db, r#"{"cmd":"count","collection":"c","filter":{"g":[1,7,0]}}"#);
        assert!(matches!(found.fields.get("count"), Some(Value::Int(1))));

        for line in [
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0}}}"#,
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0}},"arrayFilters":[]}"#,
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0}},"arrayFilters":{"x":1}}"#,
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0}},"arrayFilters":[5]}"#,
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"g":0}},"arrayFilters":[{"x":1}]}"#,
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0},"$arrayFilters":[{"x":1}]},"arrayFilters":[{"x":1}]}"#,
        ] {
            let reply = run(&mut db, line);
            assert!(!succeeded(&reply), "{}", line);
        }
        let found = run(&mut db, r#"{"cmd":"count","collection":"c","filter":{"g":[1,7,0]}}"#);
        assert!(matches!(found.fields.get("count"), Some(Value::Int(1))));
    }

    fn reply_code(reply: &Document) -> String {
        match reply.fields.get("code") {
            Some(Value::String(code)) => code.clone(),
            _ => String::new(),
        }
    }

    #[test]
    fn an_update_with_upsert_makes_a_document_when_nothing_matches() {
        let mut db = Database::new();
        let made = run(
            &mut db,
            r#"{"cmd":"update","collection":"c","filter":{"name":"a","n":{"$gt":0}},"update":{"$inc":{"visits":1},"$setOnInsert":{"born":true}},"upsert":true}"#
        );
        assert!(succeeded(&made));
        assert!(matches!(made.fields.get("count"), Some(Value::Int(1))));
        let Some(Value::ObjectId(id)) = made.fields.get("upserted") else { panic!("no id") };

        let found = run(&mut db, r#"{"cmd":"find","collection":"c"}"#);
        let Some(Value::Array(docs)) = found.fields.get("docs") else { panic!("no docs") };
        assert_eq!(docs.len(), 1);
        let Value::Document(doc) = &docs[0] else { panic!("not a document") };
        assert_eq!(
            to_json(&Value::Document(doc.clone())),
            format!(r#"{{"_id":{{"$oid":"{}"}},"born":true,"name":"a","visits":1}}"#, id)
        );

        let again = run(
            &mut db,
            r#"{"cmd":"update","collection":"c","filter":{"name":"a"},"update":{"$inc":{"visits":1},"$setOnInsert":{"born":false}},"upsert":true}"#
        );
        assert!(succeeded(&again));
        assert!(matches!(again.fields.get("count"), Some(Value::Int(1))));
        assert!(!again.fields.contains_key("upserted"));
        let count = run(
            &mut db,
            r#"{"cmd":"count","collection":"c","filter":{"visits":2,"born":true}}"#
        );
        assert!(matches!(count.fields.get("count"), Some(Value::Int(1))));
        let count = run(&mut db, r#"{"cmd":"count","collection":"c"}"#);
        assert!(matches!(count.fields.get("count"), Some(Value::Int(1))));
    }

    #[test]
    fn without_upsert_nothing_is_made_and_a_filter_that_cannot_be_a_document_is_an_error() {
        let mut db = Database::new();
        for line in [
            r#"{"cmd":"update","collection":"c","filter":{"a":1},"update":{"$set":{"b":1}}}"#,
            r#"{"cmd":"update","collection":"c","filter":{"a":1},"update":{"$set":{"b":1}},"upsert":false}"#,
        ] {
            let reply = run(&mut db, line);
            assert!(matches!(reply.fields.get("count"), Some(Value::Int(0))));
        }
        let count = run(&mut db, r#"{"cmd":"count","collection":"c"}"#);
        assert!(matches!(count.fields.get("count"), Some(Value::Int(0))));

        for line in [
            r#"{"cmd":"update","collection":"c","filter":{"a":1,"a.b":2},"update":{"$set":{"b":1}},"upsert":true}"#,
            r#"{"cmd":"update","collection":"c","filter":{"a":{"$bad":1}},"update":{"$set":{"b":1}},"upsert":true}"#,
            r#"{"cmd":"update","collection":"c","filter":{"a":1},"update":{"$push":{"a.$":1}},"upsert":true}"#,
            r#"{"cmd":"update","collection":"c","filter":{"_id":5},"update":{"$set":{"b":1}},"upsert":true}"#,
            r#"{"cmd":"update","collection":"c","filter":{"a":1},"update":{"$set":{"b.$[x]":1}},"upsert":true}"#,
        ] {
            let reply = run(&mut db, line);
            assert!(!succeeded(&reply), "{}", line);
        }
        let count = run(&mut db, r#"{"cmd":"count","collection":"c"}"#);
        assert!(matches!(count.fields.get("count"), Some(Value::Int(0))));

        let reply = run(
            &mut db,
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"a":1}},"upsert":"yes"}"#
        );
        assert_eq!(reply_code(&reply), "bad_request");
        let reply = run(
            &mut db,
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"a":1}},"upsert":1}"#
        );
        assert_eq!(reply_code(&reply), "bad_request");
    }

    #[test]
    fn an_upsert_can_name_the_id() {
        let mut db = Database::new();
        let id = "0123456789abcdef01234567";
        let line =
            format!(r#"{{"cmd":"update","collection":"c","filter":{{"_id":{{"$oid":"{}"}}}},"update":{{"$set":{{"x":1}}}},"upsert":true}}"#, id);
        let made = run(&mut db, &line);
        assert!(
            matches!(made.fields.get("upserted"), Some(Value::ObjectId(found)) if found.to_string() == id)
        );
        let again = run(&mut db, &line);
        assert!(!again.fields.contains_key("upserted"));
        assert!(matches!(again.fields.get("count"), Some(Value::Int(1))));
    }

    fn found_docs(reply: &Document) -> Vec<String> {
        let Some(Value::Array(docs)) = reply.fields.get("docs") else { panic!("no docs") };
        docs.iter().map(to_json).collect()
    }

    #[test]
    fn find_gives_only_the_fields_that_a_projection_asks_for() {
        let mut db = Database::new();
        for n in 1..=3 {
            let line = format!(
                r#"{{"cmd":"insert","collection":"c","doc":{{"n":{},"name":"p{}","secret":"s","tags":[{{"t":"x","u":1}}]}}}}"#,
                n,
                n
            );
            assert!(succeeded(&run(&mut db, &line)));
        }

        let reply = run(
            &mut db,
            r#"{"cmd":"find","collection":"c","filter":{"n":{"$gte":2}},"sort":{"n":-1},"projection":{"name":1,"tags.t":1,"_id":0}}"#
        );
        assert_eq!(found_docs(&reply), [
            r#"{"name":"p3","tags":[{"t":"x"}]}"#,
            r#"{"name":"p2","tags":[{"t":"x"}]}"#,
        ]);

        // what is filtered and sorted on does not have to be in it
        let reply = run(
            &mut db,
            r#"{"cmd":"find","collection":"c","sort":[["secret",1],["n",1]],"limit":1,"projection":{"secret":0,"tags":0,"name":0}}"#
        );
        let docs = found_docs(&reply);
        assert_eq!(docs.len(), 1);
        assert!(
            docs[0].contains(r#""n":1"#) && docs[0].contains("$oid") && !docs[0].contains("secret")
        );

        for extra in ["", r#","projection":{}"#] {
            let line = format!(r#"{{"cmd":"find","collection":"c","filter":{{"n":1}}{}}}"#, extra);
            let docs = found_docs(&run(&mut db, &line));
            assert!(docs[0].contains("secret") && docs[0].contains("name"));
        }
    }

    #[test]
    fn find_projects_the_first_matching_element() {
        let mut db = Database::new();
        let doc = r#"{"cmd":"insert","collection":"c","doc":{"n":1,"s":[{"k":1,"v":"a"},{"k":2,"v":"b"},{"k":2,"v":"c"}]}}"#;
        assert!(succeeded(&run(&mut db, doc)));

        let reply = run(
            &mut db,
            r#"{"cmd":"find","collection":"c","projection":{"s":{"$elemMatch":{"k":2}},"_id":0}}"#
        );
        assert_eq!(found_docs(&reply), [r#"{"s":[{"k":2,"v":"b"}]}"#]);

        let reply = run(
            &mut db,
            r#"{"cmd":"find","collection":"c","filter":{"s.v":"c"},"projection":{"s.$":1,"_id":0}}"#
        );
        assert_eq!(found_docs(&reply), [r#"{"s":[{"k":2,"v":"c"}]}"#]);

        // a filter with nothing to say about the array can't tell which element is meant
        let reply = run(
            &mut db,
            r#"{"cmd":"find","collection":"c","filter":{"n":1},"projection":{"s.$":1}}"#
        );
        assert_eq!(reply_code(&reply), "invalid");
        let get = r#"{"cmd":"get","collection":"c","id":{"$oid":"000000000000000000000000"},"projection":{"s.$":1}}"#;
        assert_eq!(reply_code(&run(&mut db, get)), "invalid");
    }

    #[test]
    fn a_bad_projection_is_an_error_and_not_an_empty_answer() {
        let mut db = Database::new();
        run(&mut db, r#"{"cmd":"insert","collection":"c","doc":{"a":1,"b":2}}"#);
        for (projection, code) in [
            (r#"{"a":1,"b":0}"#, "invalid"),
            (r#"{"a":{"$slice":"x"}}"#, "invalid"),
            (r#"{"a":{"$elemMatch":1}}"#, "invalid"),
            (r#"{"a.$":1}"#, "invalid"),
            (r#"{"a":"x"}"#, "invalid"),
            (r#"{"a":1,"a.b":1}"#, "invalid"),
            (r#"[1]"#, "bad_request"),
            (r#""a""#, "bad_request"),
            (r#"1"#, "bad_request"),
            (r#"null"#, "bad_request"),
        ] {
            let line = format!(r#"{{"cmd":"find","collection":"c","projection":{}}}"#, projection);
            let reply = run(&mut db, &line);
            assert!(!succeeded(&reply), "{}", projection);
            assert_eq!(reply_code(&reply), code, "{}", projection);
        }
    }

    #[test]
    fn get_and_find_take_a_slice_and_get_takes_a_projection() {
        let mut db = Database::new();
        let made = run(
            &mut db,
            r#"{"cmd":"insert","collection":"c","doc":{"n":1,"secret":"s","log":[1,2,3,4,5],"o":{"a":1,"b":2}}}"#
        );
        let Some(Value::ObjectId(id)) = made.fields.get("id") else { panic!("no id") };

        let got = run(
            &mut db,
            &format!(r#"{{"cmd":"get","collection":"c","id":{{"$oid":"{}"}},"projection":{{"n":1,"o.a":1,"_id":0}}}}"#, id)
        );
        let Some(doc) = got.fields.get("doc") else { panic!("no doc") };
        assert_eq!(to_json(doc), r#"{"n":1,"o":{"a":1}}"#);

        let got = run(
            &mut db,
            &format!(r#"{{"cmd":"get","collection":"c","id":{{"$oid":"{}"}},"projection":{{"secret":0,"log":{{"$slice":-2}}}}}}"#, id)
        );
        let Some(doc) = got.fields.get("doc") else { panic!("no doc") };
        assert!(to_json(doc).contains(r#""log":[4,5]"#) && !to_json(doc).contains("secret"));

        let missing = run(
            &mut db,
            r#"{"cmd":"get","collection":"c","id":{"$oid":"000000000000000000000000"},"projection":{"n":1}}"#
        );
        assert!(matches!(missing.fields.get("doc"), Some(Value::Null)));

        let found = run(
            &mut db,
            r#"{"cmd":"find","collection":"c","projection":{"_id":0,"n":1,"log":{"$slice":[1,2]}}}"#
        );
        assert_eq!(found_docs(&found), [r#"{"log":[2,3],"n":1}"#]);

        for bad in [r#"{"n":1,"x":0}"#, r#"[1]"#, r#"{"log":{"$slice":[0,0]}}"#] {
            let line = format!(
                r#"{{"cmd":"get","collection":"c","id":{{"$oid":"{}"}},"projection":{}}}"#,
                id,
                bad
            );
            assert!(!succeeded(&run(&mut db, &line)), "{}", bad);
        }
    }

    fn message(reply: &Document) -> String {
        match reply.fields.get("error") {
            Some(Value::String(message)) => message.clone(),
            _ => String::new(),
        }
    }

    #[test]
    fn an_unknown_command_is_not_echoed_in_full() {
        let mut db = Database::new();
        let long = "x".repeat(100_000);
        let reply = run(&mut db, &format!(r#"{{"cmd":"{}","collection":"c"}}"#, long));
        assert_eq!(code(&reply), "bad_request");
        assert!(message(&reply).len() < 100, "{}", message(&reply).len());
        assert!(message(&reply).starts_with("unknown command xxx"));

        let reply = run(&mut db, r#"{"cmd":"explode","collection":"c"}"#);
        assert_eq!(message(&reply), "unknown command explode");

        let reply = run(&mut db, &format!(r#"{{"cmd":"{}","collection":"c"}}"#, "é".repeat(100)));
        assert_eq!(message(&reply).chars().count(), "unknown command ".len() + 64 + 3);
    }

    #[test]
    fn a_storage_error_does_not_tell_the_client_where_the_log_is() {
        let reply = error(&Error::storage("cannot replace /srv/secret/ferrite.log: denied"));
        assert_eq!(code(&reply), "storage");
        assert!(!message(&reply).contains("secret"), "{}", message(&reply));

        let reply = unconfirmed(&Error::storage("cannot sync /srv/secret/ferrite.log"));
        assert_eq!(code(&reply), "storage");
        assert_eq!(message(&reply), "applied, but not confirmed on disk");

        let reply = error(&Error::invalid("a message that stays"));
        assert_eq!(message(&reply), "a message that stays");
    }

    #[test]
    fn a_find_stops_building_a_reply_that_is_over_the_limit() {
        let mut db = Database::new();
        let megabyte = "x".repeat(1 << 20);
        for i in 0..70 {
            let doc = Document::from_pairs(
                vec![("n", Value::Int(i)), ("pad", Value::String(megabyte.clone()))]
            );
            db.insert("big", doc).unwrap();
        }

        let reply = run(&mut db, r#"{"cmd":"find","collection":"big"}"#);
        assert_eq!(code(&reply), "limit");
        assert!(message(&reply).contains("limit"), "{}", message(&reply));

        let few = run(&mut db, r#"{"cmd":"find","collection":"big","limit":10}"#);
        assert!(succeeded(&few));
        let kept = run(&mut db, r#"{"cmd":"find","collection":"big","projection":{"n":1}}"#);
        assert!(succeeded(&kept));
    }

    #[test]
    fn the_estimate_of_a_reply_is_never_over_its_json() {
        let doc = from_json(
            r#"{"a":null,"b":true,"c":-12345,"d":0,"e":1.5,"f":"héllo","g":{"$oid":"000000000000000000000000"},
            "h":{"$date":1700000000000},"i":[1,[2,3],{"j":"k"}],"l":{"m":{"n":[]}},"o":-9223372036854775807}"#
        ).unwrap();
        let Value::Document(doc) = doc else { panic!("not a document") };
        let json = to_json(&Value::Document(doc.clone()));
        let size = weigh_document(&doc);
        assert!(
            size <= json.len() && size * 10 >= json.len() * 7,
            "{} against {}",
            size,
            json.len()
        );
    }

    #[test]
    fn every_command_is_for_the_server_or_for_one_database_and_takes_a_role_on_it() {
        let id = "000000000000000000000000";
        let make = r#""user":"a","password":"correct horse","role":"read""#;
        let c = r#""collection":"c""#;
        let server = [
            format!(r#"{{"cmd":"createUser",{}}}"#, make),
            r#"{"cmd":"updateUser","user":"a","grants":[{"db":"x","role":"read"}]}"#.to_string(),
            r#"{"cmd":"dropUser","user":"a"}"#.to_string(),
            r#"{"cmd":"users"}"#.to_string(),
        ];
        for line in server {
            let request = Request::parse(&line).ok().unwrap();
            assert!(request.at_server_level(), "{}", line);
            assert_eq!(request.needs(), Role::Admin, "{}", line);
        }

        let database = [
            (format!(r#"{{"cmd":"find",{}}}"#, c), Role::Read),
            (format!(r#"{{"cmd":"get",{},"id":{{"$oid":"{}"}}}}"#, c, id), Role::Read),
            (format!(r#"{{"cmd":"count",{}}}"#, c), Role::Read),
            (format!(r#"{{"cmd":"distinct",{},"field":"a"}}"#, c), Role::Read),
            (format!(r#"{{"cmd":"aggregate",{},"pipeline":[]}}"#, c), Role::Read),
            (format!(r#"{{"cmd":"aggregate",{},"pipeline":[{{"$out":"x"}}]}}"#, c), Role::ReadWrite),
            (format!(r#"{{"cmd":"aggregate",{},"pipeline":[{{"$merge":"x"}}]}}"#, c), Role::ReadWrite),
            (format!(r#"{{"cmd":"listIndexes",{}}}"#, c), Role::Read),
            (r#"{"cmd":"listCollections"}"#.to_string(), Role::Read),
            (r#"{"cmd":"use","db":"x"}"#.to_string(), Role::Read),
            (r#"{"cmd":"listDatabases"}"#.to_string(), Role::Read),
            (r#"{"cmd":"begin"}"#.to_string(), Role::Read),
            (r#"{"cmd":"commit"}"#.to_string(), Role::Read),
            (r#"{"cmd":"abort"}"#.to_string(), Role::Read),
            (format!(r#"{{"cmd":"insert",{},"doc":{{}}}}"#, c), Role::ReadWrite),
            (format!(r#"{{"cmd":"insert",{},"docs":[{{}}]}}"#, c), Role::ReadWrite),
            (
                format!(r#"{{"cmd":"update",{},"filter":{{}},"update":{{"$set":{{"a":1}}}}}}"#, c),
                Role::ReadWrite,
            ),
            (format!(r#"{{"cmd":"delete",{},"filter":{{}}}}"#, c), Role::ReadWrite),
            (format!(r#"{{"cmd":"replace",{},"filter":{{}},"doc":{{}}}}"#, c), Role::ReadWrite),
            (format!(r#"{{"cmd":"findOneAndDelete",{},"filter":{{}}}}"#, c), Role::ReadWrite),
            (format!(r#"{{"cmd":"createIndex",{},"field":"a"}}"#, c), Role::ReadWrite),
            (format!(r#"{{"cmd":"dropIndex",{},"field":"a"}}"#, c), Role::ReadWrite),
            (format!(r#"{{"cmd":"drop",{}}}"#, c), Role::ReadWrite),
            (r#"{"cmd":"compact"}"#.to_string(), Role::Admin),
            (r#"{"cmd":"dropDatabase"}"#.to_string(), Role::Admin),
        ];
        for (line, needs) in database {
            let request = Request::parse(&line)
                .ok()
                .unwrap_or_else(|| panic!("{}", line));
            assert!(!request.at_server_level(), "{}", line);
            assert_eq!(request.needs(), needs, "{}", line);
        }
    }

    #[test]
    fn a_request_lists_the_collections_it_names_and_the_role_each_one_takes() {
        let named = |line: &str| {
            let request = Request::parse(line).ok().unwrap_or_else(|| panic!("{}", line));
            format!("{:?}", request.collections())
        };
        assert_eq!(named(r#"{"cmd":"find","collection":"a"}"#), r#"[("a", Read)]"#);
        assert_eq!(named(r#"{"cmd":"count","collection":"a"}"#), r#"[("a", Read)]"#);
        assert_eq!(named(r#"{"cmd":"insert","collection":"a","doc":{}}"#), r#"[("a", ReadWrite)]"#);
        assert_eq!(named(r#"{"cmd":"drop","collection":"a"}"#), r#"[("a", ReadWrite)]"#);
        let index = r#"{"cmd":"createIndex","collection":"a","field":"x"}"#;
        assert_eq!(named(index), r#"[("a", ReadWrite)]"#);
        assert_eq!(named(r#"{"cmd":"listIndexes","collection":"a"}"#), r#"[("a", Read)]"#);
        let lookup = r#"{"$lookup":{"from":"b","localField":"x","foreignField":"y","as":"z"}}"#;
        let two = format!(
            r#"{{"cmd":"aggregate","collection":"a","pipeline":[{},{}]}}"#,
            lookup,
            lookup
        );
        assert_eq!(named(&two), r#"[("a", Read), ("b", Read), ("b", Read)]"#);
        let plain = r#"{"cmd":"aggregate","collection":"a","pipeline":[{"$limit":1}]}"#;
        assert_eq!(named(plain), r#"[("a", Read)]"#);

        for line in [
            r#"{"cmd":"compact"}"#,
            r#"{"cmd":"dropDatabase"}"#,
            r#"{"cmd":"listCollections"}"#,
            r#"{"cmd":"listDatabases"}"#,
            r#"{"cmd":"use","db":"x"}"#,
            r#"{"cmd":"users"}"#,
        ] {
            assert_eq!(named(line), "[]", "{}", line);
        }
    }

    #[test]
    fn grants_can_name_a_collection_and_it_is_checked() {
        let parse = |line: &str| Request::parse(line).ok().unwrap();
        let make = |grants: &str| {
            format!(
                r#"{{"cmd":"createUser","user":"a","password":"correct horse","grants":{}}}"#,
                grants
            )
        };
        let mixed = r#"[{"db":"shop","role":"read"},{"db":"shop","collection":"orders","role":"readWrite"}]"#;
        let ok = parse(&make(mixed));
        let Ok(Some(user)) = ok.keys() else { panic!("no keys") };
        assert_eq!(user.grants[0].collection, None);
        assert_eq!(user.grants[1].collection.as_deref(), Some("orders"));
        assert_eq!(user.grants[1].role, Role::ReadWrite);

        for (grants, code) in [
            (r#"[{"db":"shop","collection":1,"role":"read"}]"#, "bad_request"),
            (r#"[{"db":"shop","collection":"","role":"read"}]"#, "invalid"),
            (r#"[{"db":"shop","collection":"orders","role":"admin"}]"#, "invalid"),
            (r#"[{"db":"*","collection":"orders","role":"read"}]"#, "invalid"),
            (
                r#"[{"db":"shop","collection":"a","role":"read"},{"db":"shop","collection":"a","role":"readWrite"}]"#,
                "invalid",
            ),
        ] {
            let error = Request::parse(&make(grants)).err().unwrap();
            assert_eq!(error.code(), code, "{}", grants);
        }
        // the same collection in two databases is two grants
        let two = r#"[{"db":"a","collection":"x","role":"read"},{"db":"b","collection":"x","role":"read"}]"#;
        assert!(Request::parse(&make(two)).is_ok());
    }

    #[test]
    fn the_users_listing_shows_the_collection_of_a_grant() {
        let mut users = UserStore::new();
        for line in [
            r#"{"cmd":"createUser","user":"boss","password":"boss password","role":"admin"}"#,
            r#"{"cmd":"createUser","user":"amy","password":"amy password","grants":[{"db":"shop","role":"read"},{"db":"shop","collection":"orders","role":"readWrite"}]}"#,
            r#"{"cmd":"createUser","user":"bea","password":"bea password","grants":[{"db":"shop","collection":"orders","role":"read"}]}"#,
        ] {
            assert!(succeeded(&run_users(&mut users, line)), "{}", line);
        }
        let text = to_json(&Value::Document(run_users(&mut users, r#"{"cmd":"users"}"#)));
        assert_eq!(
            text,
            concat!(
                r#"{"ok":true,"users":["#,
                r#"{"grants":[{"db":"shop","role":"read"},{"collection":"orders","db":"shop","role":"readWrite"}],"name":"amy"},"#,
                r#"{"grants":[{"collection":"orders","db":"shop","role":"read"}],"name":"bea"},"#,
                r#"{"grants":[{"db":"*","role":"admin"}],"name":"boss","role":"admin"}]}"#
            )
        );
    }

    #[test]
    fn user_keys_are_made_for_the_requests_that_need_them() {
        let parse = |line: &str| Request::parse(line).ok().unwrap();
        let create = parse(
            r#"{"cmd":"createUser","user":"a","password":"correct horse","role":"read"}"#
        );
        assert!(matches!(create.keys(), Ok(Some(user)) if user.grants == [Grant::all(Role::Read)]));
        let weak = parse(r#"{"cmd":"createUser","user":"a","password":"short","role":"read"}"#);
        assert_eq!(weak.keys().err().unwrap().code(), "invalid");
        let role_only = parse(r#"{"cmd":"updateUser","user":"a","role":"admin"}"#);
        assert!(matches!(role_only.keys(), Ok(None)));
        let password = parse(r#"{"cmd":"updateUser","user":"a","password":"another horse"}"#);
        assert!(matches!(password.keys(), Ok(Some(_))));
        assert!(matches!(parse(r#"{"cmd":"compact"}"#).keys(), Ok(None)));
    }

    fn field_json(reply: &Document, name: &str) -> String {
        to_json(&reply.fields[name])
    }

    #[test]
    fn insert_takes_many_documents_and_answers_with_their_ids() {
        let mut db = Database::new();
        let reply = run(
            &mut db,
            r#"{"cmd":"insert","collection":"c","docs":[{"n":1},{"n":2},{"n":3}]}"#
        );
        assert!(succeeded(&reply));
        let Some(Value::Array(ids)) = reply.fields.get("ids") else { panic!("no ids") };
        assert_eq!(ids.len(), 3);
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"c"}"#), "count"), 3);
        let one = format!(r#"{{"cmd":"get","collection":"c","id":{}}}"#, to_json(&ids[1]));
        assert!(to_json(&run(&mut db, &one).fields["doc"]).contains(r#""n":2"#));

        for line in [
            r#"{"cmd":"insert","collection":"c","docs":[]}"#,
            r#"{"cmd":"insert","collection":"c","docs":{}}"#,
            r#"{"cmd":"insert","collection":"c","docs":[{"a":1},5]}"#,
            r#"{"cmd":"insert","collection":"c","doc":{},"docs":[{}]}"#,
        ] {
            assert_eq!(reply_code(&run(&mut db, line)), "bad_request", "{}", line);
        }
        let reply = run(&mut db, r#"{"cmd":"insert","collection":"c","docs":[{"a":1},{"$a":1}]}"#);
        assert_eq!(reply_code(&reply), "invalid");
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"c"}"#), "count"), 3);
    }

    #[test]
    fn distinct_lists_the_values_of_a_field() {
        let mut db = Database::new();
        run(
            &mut db,
            r#"{"cmd":"insert","collection":"c","docs":[{"t":["a","b"],"n":1},{"t":["b","c"],"n":2},{"t":"a","n":3}]}"#
        );
        let all = run(&mut db, r#"{"cmd":"distinct","collection":"c","field":"t"}"#);
        assert_eq!(field_json(&all, "values"), r#"["a","b","c"]"#);
        let some = run(
            &mut db,
            r#"{"cmd":"distinct","collection":"c","field":"t","filter":{"n":{"$gt":1}}}"#
        );
        assert_eq!(field_json(&some, "values"), r#"["a","b","c"]"#);
        let some = run(
            &mut db,
            r#"{"cmd":"distinct","collection":"c","field":"n","filter":{"n":{"$lt":3}}}"#
        );
        assert_eq!(field_json(&some, "values"), "[1,2]");
        let none = run(&mut db, r#"{"cmd":"distinct","collection":"nothing","field":"t"}"#);
        assert_eq!(field_json(&none, "values"), "[]");
        let bad = run(&mut db, r#"{"cmd":"distinct","collection":"c"}"#);
        assert_eq!(reply_code(&bad), "bad_request");
        let bad = run(
            &mut db,
            r#"{"cmd":"distinct","collection":"c","field":"t","filter":{"$x":1}}"#
        );
        assert_eq!(reply_code(&bad), "invalid");
    }

    #[test]
    fn find_one_and_update_answers_with_the_document_before_or_after() {
        let mut db = Database::new();
        run(
            &mut db,
            r#"{"cmd":"insert","collection":"c","docs":[{"n":1,"s":"x"},{"n":2,"s":"y"},{"n":3,"s":"z"}]}"#
        );
        let line = |extra: &str| {
            format!(r#"{{"cmd":"findOneAndUpdate","collection":"c","filter":{{"n":{{"$gte":2}}}},"update":{{"$set":{{"s":"new"}}}}{}}}"#, extra)
        };
        let reply = run(&mut db, &line(r#","sort":{"n":-1}"#));
        let Some(Value::Document(doc)) = reply.fields.get("doc") else { panic!("no doc") };
        assert!(matches!(doc.fields.get("s"), Some(Value::String(s)) if s == "z"));
        assert!(matches!(doc.fields.get("n"), Some(Value::Int(3))));

        let reply = run(
            &mut db,
            &line(r#","sort":{"n":1},"return":"after","projection":{"s":1,"_id":0}"#)
        );
        assert_eq!(field_json(&reply, "doc"), r#"{"s":"new"}"#);
        assert_eq!(
            number(
                &run(&mut db, r#"{"cmd":"count","collection":"c","filter":{"s":"new"}}"#),
                "count"
            ),
            2
        );

        let missing = run(
            &mut db,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{"n":9},"update":{"$set":{"s":1}}}"#
        );
        assert!(succeeded(&missing) && matches!(missing.fields.get("doc"), Some(Value::Null)));
        let nowhere = run(
            &mut db,
            r#"{"cmd":"findOneAndUpdate","collection":"nowhere","filter":{"n":9},"update":{"$set":{"s":1}},"upsert":false}"#
        );
        assert!(succeeded(&nowhere) && matches!(nowhere.fields.get("doc"), Some(Value::Null)));
        assert!(!db.has_collection("nowhere"));

        let upserted = run(
            &mut db,
            r#"{"cmd":"findOneAndUpdate","collection":"made","filter":{"k":1},"update":{"$set":{"s":2}},"upsert":true,"return":"after"}"#
        );
        assert!(field_json(&upserted, "doc").contains(r#""k":1"#));
        let before = run(
            &mut db,
            r#"{"cmd":"findOneAndUpdate","collection":"made","filter":{"k":2},"update":{"$set":{"s":2}},"upsert":true}"#
        );
        assert!(matches!(before.fields.get("doc"), Some(Value::Null)));
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"made"}"#), "count"), 2);

        for line in [
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"a":1}},"return":"later"}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"a":1}},"return":1}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"a":1}},"upsert":"yes"}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"a":1}},"sort":5}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{}}"#,
        ] {
            assert_eq!(reply_code(&run(&mut db, line)), "bad_request", "{}", line);
        }
        let bad = run(
            &mut db,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$nope":{"a":1}}}"#
        );
        assert_eq!(reply_code(&bad), "invalid");
    }

    #[test]
    fn find_one_and_update_takes_array_filters_like_update() {
        let mut db = Database::new();
        run(
            &mut db,
            r#"{"cmd":"insert","collection":"c","docs":[{"n":1,"g":[1,5,9]},{"n":2,"g":[2,6,10]}]}"#
        );
        let before = run(
            &mut db,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"g.$[big]":0}},"arrayFilters":[{"big":{"$gte":5}}],"sort":{"n":-1},"projection":{"g":1,"_id":0}}"#
        );
        assert_eq!(field_json(&before, "doc"), r#"{"g":[2,6,10]}"#);
        let after = run(
            &mut db,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{"n":1},"update":{"$inc":{"g.$[big]":1}},"arrayFilters":[{"big":{"$gte":5}}],"return":"after","projection":{"g":1,"_id":0}}"#
        );
        assert_eq!(field_json(&after, "doc"), r#"{"g":[1,6,10]}"#);
        let count = run(&mut db, r#"{"cmd":"count","collection":"c","filter":{"g":[2,0,0]}}"#);
        assert_eq!(number(&count, "count"), 1);

        let upserted = run(
            &mut db,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{"n":3},"update":{"$set":{"g.$[x]":0}},"arrayFilters":[{"x":1}],"upsert":true}"#
        );
        assert_eq!(reply_code(&upserted), "invalid");

        let bad_request = [
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0},"$arrayFilters":[{"x":1}]},"arrayFilters":[{"x":1}]}"#,
        ];
        let invalid = [
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0}}}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0}},"arrayFilters":[]}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0}},"arrayFilters":{"x":1}}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"g.$[x]":0}},"arrayFilters":[5]}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"g":0}},"arrayFilters":[{"x":1}]}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"nowhere","filter":{},"update":{"$set":{"g.$[x]":0}}}"#,
        ];
        for line in bad_request {
            assert_eq!(reply_code(&run(&mut db, line)), "bad_request", "{}", line);
        }
        for line in invalid {
            assert_eq!(reply_code(&run(&mut db, line)), "invalid", "{}", line);
        }
        let count = run(&mut db, r#"{"cmd":"count","collection":"c","filter":{"g":[1,6,10]}}"#);
        assert_eq!(number(&count, "count"), 1);
    }

    #[test]
    fn find_one_and_delete_answers_with_the_removed_document() {
        let mut db = Database::new();
        run(
            &mut db,
            r#"{"cmd":"insert","collection":"c","docs":[{"n":1,"s":"x"},{"n":2,"s":"y"}]}"#
        );
        let reply = run(
            &mut db,
            r#"{"cmd":"findOneAndDelete","collection":"c","filter":{},"sort":{"n":-1},"projection":{"n":1,"_id":0}}"#
        );
        assert_eq!(field_json(&reply, "doc"), r#"{"n":2}"#);
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"c"}"#), "count"), 1);
        let none = run(&mut db, r#"{"cmd":"findOneAndDelete","collection":"c","filter":{"n":2}}"#);
        assert!(succeeded(&none) && matches!(none.fields.get("doc"), Some(Value::Null)));
        let bad = run(&mut db, r#"{"cmd":"findOneAndDelete","collection":"c"}"#);
        assert_eq!(reply_code(&bad), "bad_request");
    }

    #[test]
    fn replace_answers_like_update_and_keeps_the_id() {
        let mut db = Database::new();
        let id = inserted_id(&mut db, r#"{"name":"a","old":1}"#);
        let line =
            format!(r#"{{"cmd":"replace","collection":"users","filter":{{"_id":{}}},"doc":{{"name":"b"}}}}"#, id);
        let reply = run(&mut db, &line);
        assert!(matches!(reply.fields.get("count"), Some(Value::Int(1))));
        assert!(!reply.fields.contains_key("upserted"));
        let got = run(&mut db, &format!(r#"{{"cmd":"get","collection":"users","id":{}}}"#, id));
        assert_eq!(field_json(&got, "doc"), format!(r#"{{"_id":{},"name":"b"}}"#, id));

        let nothing = run(
            &mut db,
            r#"{"cmd":"replace","collection":"users","filter":{"name":"zz"},"doc":{"name":"c"}}"#
        );
        assert!(matches!(nothing.fields.get("count"), Some(Value::Int(0))));
        let made = run(
            &mut db,
            r#"{"cmd":"replace","collection":"users","filter":{"name":"zz"},"doc":{"name":"c"},"upsert":true}"#
        );
        assert!(matches!(made.fields.get("count"), Some(Value::Int(1))));
        assert!(matches!(made.fields.get("upserted"), Some(Value::ObjectId(_))));
        assert_eq!(number(&run(&mut db, r#"{"cmd":"count","collection":"users"}"#), "count"), 2);

        let other = run(
            &mut db,
            r#"{"cmd":"replace","collection":"users","filter":{"name":"c"},"doc":{"_id":{"$oid":"000000000000000000000001"}}}"#
        );
        assert_eq!(reply_code(&other), "invalid");
        for doc in [r#"{"$set":{"a":1}}"#, r#"{"a.b":1}"#] {
            let line =
                format!(r#"{{"cmd":"replace","collection":"users","filter":{{}},"doc":{}}}"#, doc);
            assert_eq!(reply_code(&run(&mut db, &line)), "invalid", "{}", doc);
        }
        let missing = run(&mut db, r#"{"cmd":"replace","collection":"users","filter":{}}"#);
        assert_eq!(reply_code(&missing), "bad_request");
        assert_eq!(
            number(
                &run(&mut db, r#"{"cmd":"count","collection":"users","filter":{"name":"c"}}"#),
                "count"
            ),
            1
        );
    }

    #[test]
    fn collections_are_listed_and_dropped() {
        let mut db = Database::new();
        for name in ["b", "a", "c"] {
            let line = format!(r#"{{"cmd":"insert","collection":"{}","doc":{{}}}}"#, name);
            run(&mut db, &line);
        }
        let list = run(&mut db, r#"{"cmd":"listCollections"}"#);
        assert_eq!(field_json(&list, "collections"), r#"["a","b","c"]"#);

        let dropped = run(&mut db, r#"{"cmd":"drop","collection":"b"}"#);
        assert!(matches!(dropped.fields.get("dropped"), Some(Value::Bool(true))));
        let again = run(&mut db, r#"{"cmd":"drop","collection":"b"}"#);
        assert!(
            succeeded(&again) && matches!(again.fields.get("dropped"), Some(Value::Bool(false)))
        );
        assert_eq!(
            field_json(&run(&mut db, r#"{"cmd":"listCollections"}"#), "collections"),
            r#"["a","c"]"#
        );
        assert_eq!(reply_code(&run(&mut db, r#"{"cmd":"drop"}"#)), "bad_request");
    }

    #[test]
    fn the_new_commands_need_the_roles_they_should() {
        let needs = |line: &str| Request::parse(line).ok().unwrap().needs();
        for line in [
            r#"{"cmd":"distinct","collection":"c","field":"a"}"#,
            r#"{"cmd":"listCollections"}"#,
        ] {
            assert_eq!(needs(line), Role::Read, "{}", line);
            assert!(!Request::parse(line).ok().unwrap().is_write());
        }
        for line in [
            r#"{"cmd":"insert","collection":"c","docs":[{}]}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{"$set":{"a":1}}}"#,
            r#"{"cmd":"findOneAndDelete","collection":"c","filter":{}}"#,
            r#"{"cmd":"replace","collection":"c","filter":{},"doc":{}}"#,
            r#"{"cmd":"drop","collection":"c"}"#,
        ] {
            assert_eq!(needs(line), Role::ReadWrite, "{}", line);
            assert!(Request::parse(line).ok().unwrap().is_write());
        }
        assert_eq!(needs(r#"{"cmd":"dropDatabase"}"#), Role::Admin);
        assert!(Request::parse(r#"{"cmd":"drop","collection":"c"}"#).ok().unwrap().exclusive());
        for line in [r#"{"cmd":"listDatabases"}"#, r#"{"cmd":"use","db":"a"}"#] {
            assert_eq!(needs(line), Role::Read, "{}", line);
            assert!(!Request::parse(line).ok().unwrap().is_write(), "{}", line);
        }
        for line in [
            r#"{"cmd":"insert","collection":"c","docs":[{}]}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{},"upsert":true}"#,
            r#"{"cmd":"replace","collection":"c","filter":{},"doc":{},"upsert":true}"#,
        ] {
            assert_eq!(Request::parse(line).ok().unwrap().creates(), Some("c"), "{}", line);
        }
        for line in [
            r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{},"update":{}}"#,
            r#"{"cmd":"findOneAndDelete","collection":"c","filter":{}}"#,
            r#"{"cmd":"replace","collection":"c","filter":{},"doc":{}}"#,
        ] {
            let request = Request::parse(line).ok().unwrap();
            assert!(request.creates().is_none() && !request.exclusive(), "{}", line);
        }
    }

    #[test]
    fn a_call_carries_the_db_of_the_message() {
        let call = Call::parse(r#"{"cmd":"find","collection":"c","db":"shop"}"#).ok().unwrap();
        assert_eq!(call.db.as_deref(), Some("shop"));
        assert!(matches!(call.request, Request::Find { .. }));

        let call = Call::parse(r#"{"cmd":"find","collection":"c"}"#).ok().unwrap();
        assert!(call.db.is_none());

        let call = Call::parse(r#"{"cmd":"use","db":"shop"}"#).ok().unwrap();
        assert!(matches!(call.request, Request::Use) && call.db.as_deref() == Some("shop"));
        let call = Call::parse(r#"{"cmd":"listDatabases"}"#).ok().unwrap();
        assert!(matches!(call.request, Request::ListDatabases) && call.db.is_none());
        let call = Call::parse(r#"{"cmd":"dropDatabase","db":"shop"}"#).ok().unwrap();
        assert!(matches!(call.request, Request::DropDatabase) && call.db.is_some());

        for line in [
            r#"{"cmd":"use"}"#,
            r#"{"cmd":"find","collection":"c","db":5}"#,
            r#"{"cmd":"find","collection":"c","db":null}"#,
            r#"{"cmd":"use","db":["a"]}"#,
        ] {
            let error = Call::parse(line).err().unwrap();
            assert_eq!(error.code(), "bad_request", "{}", line);
        }
        let error = Call::parse(r#"{"cmd":"nope","db":"shop"}"#).err().unwrap();
        assert_eq!(error.code(), "bad_request");
    }

    #[test]
    fn a_call_from_a_binary_message_is_the_same() {
        let Value::Document(message) = from_json(
            r#"{"cmd":"count","collection":"c","db":"shop"}"#
        ).unwrap() else {
            panic!("not a document")
        };
        let call = Call::from_document(message).ok().unwrap();
        assert_eq!(call.db.as_deref(), Some("shop"));
        assert!(matches!(call.request, Request::Count { .. }));
    }

    fn watch(line: &str) -> (Option<String>, Document, Option<String>) {
        match Request::parse(line).unwrap() {
            Request::Watch { collection, filter, resume } => (collection, filter, resume),
            _ => panic!("not a watch"),
        }
    }

    #[test]
    fn a_watch_may_name_a_collection_a_match_pipeline_and_a_token() {
        let (collection, filter, resume) = watch(r#"{"cmd":"watch"}"#);
        assert!(collection.is_none() && filter.fields.is_empty() && resume.is_none());

        let (collection, filter, resume) = watch(
            r#"{"cmd":"watch","collection":"c","resumeAfter":"1a.5","pipeline":[{"$match":{"op":"insert"}}]}"#
        );
        assert_eq!(collection.as_deref(), Some("c"));
        assert_eq!(resume.as_deref(), Some("1a.5"));
        assert_eq!(to_json(&Value::Document(filter)), r#"{"op":"insert"}"#);

        let (_, filter, _) = watch(
            r#"{"cmd":"watch","pipeline":[{"$match":{"op":"insert"}},{"$match":{"doc.n":1}}]}"#
        );
        assert_eq!(
            to_json(&Value::Document(filter)),
            r#"{"$and":[{"op":"insert"},{"doc.n":1}]}"#
        );
    }

    #[test]
    fn a_watch_pipeline_is_only_match_stages_with_a_usable_filter() {
        for line in [
            r#"{"cmd":"watch","pipeline":[{"$project":{"a":1}}]}"#,
            r#"{"cmd":"watch","pipeline":[{"$match":{"a":1},"$limit":1}]}"#,
            r#"{"cmd":"watch","pipeline":[{"$match":5}]}"#,
            r#"{"cmd":"watch","pipeline":[5]}"#,
            r#"{"cmd":"watch","pipeline":{"$match":{}}}"#,
            r#"{"cmd":"watch","pipeline":[{"$match":{"$bogus":1}}]}"#,
            r#"{"cmd":"watch","collection":5}"#,
            r#"{"cmd":"watch","resumeAfter":5}"#,
        ] {
            let error = Request::parse(line).err().unwrap();
            assert!(matches!(error.code(), "bad_request" | "invalid"), "{}", line);
        }
    }

    #[test]
    fn a_watch_needs_read_on_its_collection_or_on_the_database() {
        let one = Request::parse(r#"{"cmd":"watch","collection":"c"}"#).unwrap();
        assert!(!one.is_write() && !one.exclusive() && one.creates().is_none());
        assert!(matches!(one.needs(), Role::Read));
        assert_eq!(one.collections(), vec![("c", Role::Read)]);

        let all = Request::parse(r#"{"cmd":"watch"}"#).unwrap();
        assert!(!all.is_write() && matches!(all.needs(), Role::Read));
        assert!(all.collections().is_empty());
    }
}
