use crate::document::document::Document;
use crate::document::json::{ from_json, to_json };
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::engine::database::Database;

pub enum Request {
    Insert { collection: String, doc: Document },
    Find { collection: String, filter: Document },
    Get { collection: String, id: ObjectId },
    Update { collection: String, filter: Document, update: Document },
    Delete { collection: String, id: ObjectId },
    CreateIndex { collection: String, field: String },
    Compact,
    Auth { token: String },
}

impl Request {
    pub fn parse(line: &str) -> Result<Request, String> {
        let Value::Document(msg) = from_json(line)? else {
            return Err(String::from("request must be a document"));
        };

        let cmd = msg.text_field("cmd")?;
        if cmd == "compact" {
            return Ok(Request::Compact);
        }
        if cmd == "auth" {
            return Ok(Request::Auth { token: msg.text_field("token")? });
        }

        let collection = msg.text_field("collection")?;
        match cmd.as_str() {
            "insert" => Ok(Request::Insert { collection, doc: msg.doc_field("doc")? }),
            "find" => {
                let filter = match msg.fields.get("filter") {
                    Some(_) => msg.doc_field("filter")?,
                    None => Document::new(),
                };
                Ok(Request::Find { collection, filter })
            }
            "get" => Ok(Request::Get { collection, id: msg.id_field("id")? }),
            "update" => Ok(Request::Update {
                collection,
                filter: msg.doc_field("filter")?,
                update: msg.doc_field("update")?,
            }),
            "delete" => Ok(Request::Delete { collection, id: msg.id_field("id")? }),
            "createIndex" => Ok(Request::CreateIndex { collection, field: msg.text_field("field")? }),
            cmd => Err(format!("unknown command {}", cmd)),
        }
    }

    pub fn is_write(&self) -> bool {
        !matches!(self, Request::Find { .. } | Request::Get { .. })
    }
}

pub fn read(db: &Database, request: &Request) -> String {
    match request {
        Request::Find { collection, filter } => match db.find(collection, filter) {
            Ok(docs) => {
                let docs = docs.into_iter().map(|doc| Value::Document(doc.clone())).collect();
                ok("docs", Value::Array(docs))
            }
            Err(e) => error(&e),
        },
        Request::Get { collection, id } => match db.get(collection, id) {
            Some(doc) => ok("doc", Value::Document(doc.clone())),
            None => ok("doc", Value::Null),
        },
        _ => error("not a read request"),
    }
}

pub fn write(db: &mut Database, request: Request) -> String {
    let result = match request {
        Request::Insert { collection, doc } => {
            db.insert(&collection, doc).map(|id| ("id", Value::ObjectId(id)))
        }
        Request::Update { collection, filter, update } => {
            db.update(&collection, &filter, &update).map(|count| ("count", Value::Int(count as i64)))
        }
        Request::Delete { collection, id } => {
            db.delete(&collection, &id).map(|deleted| ("deleted", Value::Bool(deleted)))
        }
        Request::CreateIndex { collection, field } => {
            db.create_index(&collection, &field).map(|created| ("created", Value::Bool(created)))
        }
        Request::Compact => db.compact().map(|_| ("compacted", Value::Bool(true))),
        _ => Err(String::from("not a write request")),
    };

    match result {
        Ok((name, value)) => ok(name, value),
        Err(e) => error(&e),
    }
}

fn ok(name: &str, value: Value) -> String {
    let reply = Document::from_pairs(vec![("ok", Value::Bool(true)), (name, value)]);
    to_json(&Value::Document(reply))
}

pub fn authenticated() -> String {
    ok("authenticated", Value::Bool(true))
}

pub fn error(message: &str) -> String {
    let reply = Document::from_pairs(vec![
        ("ok", Value::Bool(false)),
        ("error", Value::String(message.to_string())),
    ]);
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
        let Value::Document(reply) = from_json(&text).unwrap() else { panic!("reply is not a document") };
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
        let reply = run(&mut db, &format!(r#"{{"cmd":"get","collection":"users","id":{{"$oid":"{}"}}}}"#, id));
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

        let adults = run(&mut db, r#"{"cmd":"find","collection":"users","filter":{"age":{"$gt":18}}}"#);
        assert!(matches!(adults.fields.get("docs"), Some(Value::Array(docs)) if docs.len() == 1));
    }

    #[test]
    fn update_reports_the_count() {
        let mut db = Database::new();
        inserted_id(&mut db, r#"{"age":10}"#);
        inserted_id(&mut db, r#"{"age":30}"#);

        let line = r#"{"cmd":"update","collection":"users","filter":{"age":{"$gt":18}},"update":{"$inc":{"age":1}}}"#;
        let reply = run(&mut db, line);
        assert!(matches!(reply.fields.get("count"), Some(Value::Int(1))));
    }

    #[test]
    fn delete_reports_whether_it_removed_anything() {
        let mut db = Database::new();
        let id = inserted_id(&mut db, r#"{"name":"Dylan"}"#);
        let line = format!(r#"{{"cmd":"delete","collection":"users","id":{}}}"#, id);

        assert!(matches!(run(&mut db, &line).fields.get("deleted"), Some(Value::Bool(true))));
        assert!(matches!(run(&mut db, &line).fields.get("deleted"), Some(Value::Bool(false))));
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
        let path = std::path::PathBuf::from(format!("target/ferrite_proto_{}.log", std::process::id()));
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
        assert!(matches!(Request::parse(r#"{"cmd":"auth","token":"abc"}"#), Ok(Request::Auth { token }) if token == "abc"));
        assert!(Request::parse(r#"{"cmd":"auth"}"#).is_err());
        assert!(Request::parse(r#"{"cmd":"auth","token":5}"#).is_err());
    }
}
