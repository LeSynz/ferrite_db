use crate::error::Error;
use crate::document::document::Document;
use crate::document::json::{ from_json, to_json };
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::engine::database::Database;
use crate::query::find::{ Direction, FindOptions };
use crate::query::projection::Projection;
use crate::users::{ Role, User };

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
    Update {
        collection: String,
        filter: Document,
        update: Document,
        limit: Option<usize>,
        // insert a document if nothing matches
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
        field: String,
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
        role: Role,
    },
    UpdateUser {
        name: String,
        password: Option<String>,
        role: Option<Role>,
    },
    DropUser {
        name: String,
    },
    Users,
}

impl Request {
    pub fn parse(line: &str) -> Result<Request, Error> {
        let Value::Document(msg) = from_json(line)? else {
            return Err(Error::bad_request("request must be a document"));
        };

        let cmd = msg.text_field("cmd")?;
        match cmd.as_str() {
            "compact" => {
                return Ok(Request::Compact);
            }
            "auth" => {
                return Ok(Request::Auth { token: msg.text_field("token")? });
            }
            "scramStart" => {
                return Ok(Request::ScramStart { payload: msg.text_field("payload")? });
            }
            "scramFinish" => {
                return Ok(Request::ScramFinish { payload: msg.text_field("payload")? });
            }
            "users" => {
                return Ok(Request::Users);
            }
            "createUser" => {
                return Ok(Request::CreateUser {
                    name: msg.text_field("user")?,
                    password: msg.text_field("password")?,
                    role: Role::parse(&msg.text_field("role")?)?,
                });
            }
            "updateUser" => {
                let password = optional_text(&msg, "password")?;
                let role = optional_text(&msg, "role")?
                    .map(|role| Role::parse(&role))
                    .transpose()?;
                if password.is_none() && role.is_none() {
                    return Err(Error::bad_request("updateUser needs a password or a role"));
                }
                return Ok(Request::UpdateUser { name: msg.text_field("user")?, password, role });
            }
            "dropUser" => {
                return Ok(Request::DropUser { name: msg.text_field("user")? });
            }
            _ => {}
        }

        let collection = msg.text_field("collection")?;
        match cmd.as_str() {
            "insert" => Ok(Request::Insert { collection, doc: msg.doc_field("doc")? }),
            "find" => {
                let options = FindOptions {
                    sort: sort_spec(&msg)?,
                    skip: whole_number(&msg, "skip", 0)?.unwrap_or(0),
                    limit: whole_number(&msg, "limit", 1)?,
                };
                let projection = read_projection(&msg)?;
                Ok(Request::Find {
                    collection,
                    filter: optional_filter(&msg)?,
                    options,
                    projection,
                })
            }
            "count" => Ok(Request::Count { collection, filter: optional_filter(&msg)? }),
            "get" => {
                Ok(Request::Get {
                    collection,
                    id: msg.id_field("id")?,
                    projection: read_projection(&msg)?,
                })
            }
            "update" => {
                let mut update = msg.doc_field("update")?;
                // the array filters travel inside the update, so that the log keeps them
                if let Some(filters) = msg.fields.get("arrayFilters") {
                    if update.fields.contains_key("$arrayFilters") {
                        return Err(Error::bad_request("arrayFilters is given twice"));
                    }
                    update.fields.insert("$arrayFilters", filters.clone());
                }
                let upsert = match msg.fields.get("upsert") {
                    None => false,
                    Some(Value::Bool(upsert)) => *upsert,
                    Some(_) => {
                        return Err(Error::bad_request("upsert must be true or false"));
                    }
                };
                Ok(Request::Update {
                    collection,
                    filter: msg.doc_field("filter")?,
                    update,
                    limit: whole_number(&msg, "limit", 1)?,
                    upsert,
                })
            }
            // by id, or by filter for all matches or the first `limit` of them
            "delete" => {
                match (msg.fields.contains_key("id"), msg.fields.contains_key("filter")) {
                    (true, false) => Ok(Request::Delete { collection, id: msg.id_field("id")? }),
                    (false, true) =>
                        Ok(Request::DeleteMany {
                            collection,
                            filter: msg.doc_field("filter")?,
                            limit: whole_number(&msg, "limit", 1)?,
                        }),
                    (true, true) =>
                        Err(Error::bad_request("delete takes an id or a filter, not both")),
                    (false, false) => Err(Error::bad_request("delete needs an id or a filter")),
                }
            }
            "createIndex" =>
                Ok(Request::CreateIndex { collection, field: msg.text_field("field")? }),
            cmd => Err(Error::bad_request(format!("unknown command {}", cmd))),
        }
    }

    pub fn is_write(&self) -> bool {
        !matches!(
            self,
            Request::Find { .. } | Request::Get { .. } | Request::Count { .. } | Request::Users
        )
    }

    // the least a user has to be to run it
    pub fn needs(&self) -> Role {
        match self {
            Request::Find { .. } | Request::Get { .. } | Request::Count { .. } => Role::Read,
            | Request::Insert { .. }
            | Request::Update { .. }
            | Request::Delete { .. }
            | Request::DeleteMany { .. }
            | Request::CreateIndex { .. } => Role::ReadWrite,
            _ => Role::Admin,
        }
    }
}

fn read_projection(msg: &Document) -> Result<Option<Projection>, Error> {
    match msg.fields.get("projection") {
        None => Ok(None),
        Some(Value::Document(spec)) => Projection::parse(spec).map(Some),
        Some(_) => Err(Error::bad_request("projection must be a document")),
    }
}

fn optional_text(msg: &Document, name: &str) -> Result<Option<String>, Error> {
    match msg.fields.get(name) {
        None => Ok(None),
        Some(_) => msg.text_field(name).map(Some),
    }
}

fn optional_filter(msg: &Document) -> Result<Document, Error> {
    match msg.fields.get("filter") {
        Some(_) => msg.doc_field("filter"),
        None => Ok(Document::new()),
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

pub fn read(db: &Database, request: &Request) -> String {
    match request {
        Request::Find { collection, filter, options, projection } => {
            // the reply is built while the collection is locked, and a projection copies
            // only what it keeps
            let found = db.find_with(collection, filter, options, |docs| {
                let docs = docs
                    .into_iter()
                    .map(|doc| {
                        Value::Document(match projection {
                            Some(projection) => projection.apply(doc),
                            None => doc.clone(),
                        })
                    })
                    .collect();
                limited(ok("docs", Value::Array(docs)))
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
                        limited(ok("doc", Value::Document(doc)))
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
        Request::Users => {
            let users = db
                .users()
                .into_iter()
                .map(|(name, role)| {
                    let user = Document::from_pairs(
                        vec![
                            ("name", Value::String(name.to_string())),
                            ("role", Value::String(role.name().to_string()))
                        ]
                    );
                    Value::Document(user)
                })
                .collect();
            ok("users", Value::Array(users))
        }
        _ => error(&Error::bad_request("not a read request")),
    }
}

// no one reply is bigger than this, which a few big documents can come to
const MAX_REPLY: usize = 64 << 20;

fn limited(reply: String) -> String {
    if reply.len() > MAX_REPLY {
        return error(
            &Error::limit("the reply would be too large, ask for fewer documents with limit")
        );
    }
    reply
}

// A request that has to have the whole database to itself: it changes the users or the
// whole log, and not one collection.
impl Request {
    pub fn exclusive(&self) -> bool {
        matches!(
            self,
            Request::Compact |
                Request::CreateUser { .. } |
                Request::UpdateUser { .. } |
                Request::DropUser { .. }
        )
    }

    // The collection that has to be there before it can be run, since only a caller with the
    // whole database makes one.
    pub fn creates(&self) -> Option<&str> {
        match self {
            Request::Insert { collection, .. } | Request::CreateIndex { collection, .. } => {
                Some(collection)
            }
            Request::Update { collection, upsert: true, .. } => Some(collection),
            _ => None,
        }
    }
}

// Runs a write with the whole database to itself, and compacts the log if it wants it.
#[cfg(test)]
pub fn write(db: &mut Database, request: Request) -> String {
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

// The writes that need the whole database, which the server gives them with its lock.
pub fn write_exclusive(db: &mut Database, request: Request) -> String {
    let result = match request {
        Request::Compact => db.compact().map(|_| ("compacted", Value::Bool(true))),
        // slow on purpose, and under the lock, but only an admin gets here
        Request::CreateUser { name, password, role } => {
            User::new(&password, role)
                .and_then(|user| db.create_user(&name, user))
                .map(|_| ("created", Value::Bool(true)))
        }
        Request::UpdateUser { name, password, role } => {
            let keys = password.map(|password| User::new(&password, Role::Read)).transpose();
            keys.and_then(|keys| db.update_user(&name, keys, role)).map(|_| (
                "updated",
                Value::Bool(true),
            ))
        }
        Request::DropUser { name } => db.drop_user(&name).map(|_| ("dropped", Value::Bool(true))),
        _ => Err(Error::bad_request("not a write that needs the whole database")),
    };

    match result {
        Ok((name, value)) => ok(name, value),
        Err(e) => error(&e),
    }
}

// The writes to one collection, which can run while others do. The collection has to be
// there already if the request is one that `creates` it.
pub fn write_shared(db: &Database, request: Request) -> String {
    let result = match request {
        Request::Insert { collection, doc } => {
            db.insert_in(&collection, doc).map(|id| ("id", Value::ObjectId(id)))
        }
        Request::Update { collection, filter, update, limit, upsert } => {
            return match db.update_in(&collection, &filter, &update, limit) {
                Ok(0) if upsert => {
                    match db.upsert_in(&collection, &filter, &update) {
                        Ok(id) => {
                            ok_all(
                                vec![("count", Value::Int(1)), ("upserted", Value::ObjectId(id))]
                            )
                        }
                        Err(e) => error(&e),
                    }
                }
                Ok(count) => ok("count", Value::Int(count as i64)),
                Err(e) => error(&e),
            };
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
        Request::CreateIndex { collection, field } => {
            db.create_index_in(&collection, &field).map(|created| ("created", Value::Bool(created)))
        }
        _ => Err(Error::bad_request("not a write to a collection")),
    };

    match result {
        Ok((name, value)) => ok(name, value),
        Err(e) => error(&e),
    }
}

fn ok(name: &str, value: Value) -> String {
    ok_all(vec![(name, value)])
}

fn ok_all(mut pairs: Vec<(&str, Value)>) -> String {
    pairs.insert(0, ("ok", Value::Bool(true)));
    to_json(&Value::Document(Document::from_pairs(pairs)))
}

pub fn authenticated() -> String {
    ok("authenticated", Value::Bool(true))
}

// a message of the login with a name and a password
pub fn scram_reply(payload: &str) -> String {
    ok("payload", Value::String(payload.to_string()))
}

pub fn error(error: &Error) -> String {
    let reply = Document::from_pairs(
        vec![
            ("ok", Value::Bool(false)),
            ("code", Value::String(error.code().to_string())),
            ("error", Value::String(error.message().to_string()))
        ]
    );
    to_json(&Value::Document(reply))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(db: &mut Database, line: &str) -> Document {
        let text = match Request::parse(line) {
            Ok(request) if request.is_write() => write(db, request),
            Ok(request) => read(db, &request),
            Err(e) => error(&e),
        };
        let Value::Document(reply) = from_json(&text).unwrap() else {
            panic!("reply is not a document")
        };
        reply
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
        // $inc past the end adds the element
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
            // the request itself is wrong
            ("bad_request", String::from("not json")),
            ("bad_request", String::from("[]")),
            ("bad_request", String::from(r#"{"collection":"users"}"#)),
            ("bad_request", String::from(r#"{"cmd":"explode","collection":"users"}"#)),
            ("bad_request", String::from(r#"{"cmd":"insert","collection":"users"}"#)),
            ("bad_request", String::from(r#"{"cmd":"find","collection":"users","limit":0}"#)),
            ("bad_request", String::from(r#"{"cmd":"find","collection":"users","sort":{"a":2}}"#)),
            ("bad_request", String::from(r#"{"cmd":"delete","collection":"users"}"#)),
            ("bad_request", String::from(r#"{"cmd":"get","collection":"users","id":"nope"}"#)),
            // it is well formed but can't be done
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
            // taken
            ("duplicate", taken),
            // too much
            ("limit", deep)
        ];
        for (code, line) in cases {
            assert_eq!(code_of(&mut db, &line), code, "{}", line);
        }
    }

    #[test]
    fn a_reply_that_would_be_too_big_is_an_error_instead() {
        let big = "x".repeat(MAX_REPLY + 1);
        let reply = limited(big);
        assert!(reply.len() < 200, "{}", reply.len());
        assert!(reply.contains(r#""code":"limit""#), "{}", reply);

        let fits = "x".repeat(MAX_REPLY);
        assert_eq!(limited(fits.clone()).len(), fits.len());
    }

    fn code(reply: &Document) -> &str {
        match reply.fields.get("code") {
            Some(Value::String(code)) => code,
            _ => "",
        }
    }

    #[test]
    fn users_are_made_listed_changed_and_dropped_with_commands() {
        let mut db = Database::new();
        let made = run(
            &mut db,
            r#"{"cmd":"createUser","user":"alice","password":"correct horse","role":"readWrite"}"#
        );
        assert!(succeeded(&made), "{}", to_json(&Value::Document(made)));
        assert!(matches!(made.fields.get("created"), Some(Value::Bool(true))));

        let again = run(
            &mut db,
            r#"{"cmd":"createUser","user":"alice","password":"correct horse","role":"read"}"#
        );
        assert!(!succeeded(&again));
        assert_eq!(code(&again), "duplicate");

        let short = run(
            &mut db,
            r#"{"cmd":"createUser","user":"bob","password":"short","role":"read"}"#
        );
        assert_eq!(code(&short), "invalid");

        let listing = run(&mut db, r#"{"cmd":"users"}"#);
        let text = to_json(&Value::Document(listing));
        assert_eq!(text, r#"{"ok":true,"users":[{"name":"alice","role":"readWrite"}]}"#);

        let changed = run(&mut db, r#"{"cmd":"updateUser","user":"alice","role":"admin"}"#);
        assert!(succeeded(&changed));
        let changed = run(
            &mut db,
            r#"{"cmd":"updateUser","user":"alice","password":"another password"}"#
        );
        assert!(succeeded(&changed));
        assert_eq!(db.users(), vec![("alice", Role::Admin)]);
        let nobody = run(&mut db, r#"{"cmd":"updateUser","user":"zed","role":"read"}"#);
        assert_eq!(code(&nobody), "invalid");

        assert!(succeeded(&run(&mut db, r#"{"cmd":"dropUser","user":"alice"}"#)));
        assert_eq!(code(&run(&mut db, r#"{"cmd":"dropUser","user":"alice"}"#)), "invalid");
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
    fn what_a_command_needs_is_a_role_that_includes_what_it_does() {
        let needs = |line: &str| Request::parse(line).ok().unwrap().needs();
        for line in [
            r#"{"cmd":"find","collection":"c"}"#,
            r#"{"cmd":"count","collection":"c"}"#,
            r#"{"cmd":"get","collection":"c","id":{"$oid":"000000000000000000000000"}}"#,
        ] {
            assert_eq!(needs(line), Role::Read, "{}", line);
        }
        for line in [
            r#"{"cmd":"insert","collection":"c","doc":{}}"#,
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"a":1}}}"#,
            r#"{"cmd":"delete","collection":"c","filter":{}}"#,
            r#"{"cmd":"delete","collection":"c","id":{"$oid":"000000000000000000000000"}}"#,
            r#"{"cmd":"createIndex","collection":"c","field":"a"}"#,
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
        // and nothing was changed by the refused ones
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

        // the same again finds the document, changes it, and keeps $setOnInsert out of it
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

        // none is the whole document, and so is an empty one
        for extra in ["", r#","projection":{}"#] {
            let line = format!(r#"{{"cmd":"find","collection":"c","filter":{{"n":1}}{}}}"#, extra);
            let docs = found_docs(&run(&mut db, &line));
            assert!(docs[0].contains("secret") && docs[0].contains("name"));
        }
    }

    #[test]
    fn a_bad_projection_is_an_error_and_not_an_empty_answer() {
        let mut db = Database::new();
        run(&mut db, r#"{"cmd":"insert","collection":"c","doc":{"a":1,"b":2}}"#);
        for (projection, code) in [
            (r#"{"a":1,"b":0}"#, "invalid"),
            (r#"{"a":{"$slice":"x"}}"#, "invalid"),
            (r#"{"a":{"$elemMatch":{"x":1}}}"#, "invalid"),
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
}
