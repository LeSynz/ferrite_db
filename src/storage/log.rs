use std::fs::{ File, OpenOptions };
use std::io::{ Read, Write };
use std::path::Path;

use crate::document::document::Document;
use crate::document::json::{ from_json, to_json };
use crate::document::object_id::ObjectId;
use crate::document::value::Value;

pub enum Entry {
    Insert {
        collection: String,
        doc: Document,
    },
    Update {
        collection: String,
        filter: Document,
        update: Document,
    },
    Delete {
        collection: String,
        id: ObjectId,
    },
}

impl Entry {
    fn to_line(&self) -> String {
        let text = |s: &str| Value::String(s.to_string());

        let entry = match self {
            Entry::Insert { collection, doc } =>
                Document::from_pairs(
                    vec![
                        ("op", text("insert")),
                        ("collection", text(collection)),
                        ("doc", Value::Document(doc.clone()))
                    ]
                ),
            Entry::Update { collection, filter, update } =>
                Document::from_pairs(
                    vec![
                        ("op", text("update")),
                        ("collection", text(collection)),
                        ("filter", Value::Document(filter.clone())),
                        ("update", Value::Document(update.clone()))
                    ]
                ),
            Entry::Delete { collection, id } =>
                Document::from_pairs(
                    vec![
                        ("op", text("delete")),
                        ("collection", text(collection)),
                        ("id", Value::ObjectId(*id))
                    ]
                ),
        };
        to_json(&Value::Document(entry))
    }

    fn from_line(line: &str) -> Result<Entry, String> {
        let Value::Document(entry) = from_json(line)? else {
            return Err(String::from("entry is not a document"));
        };

        let collection = text_field(&entry, "collection")?;
        match text_field(&entry, "op")?.as_str() {
            "insert" => Ok(Entry::Insert { collection, doc: doc_field(&entry, "doc")? }),
            "update" =>
                Ok(Entry::Update {
                    collection,
                    filter: doc_field(&entry, "filter")?,
                    update: doc_field(&entry, "update")?,
                }),
            "delete" =>
                match entry.fields.get("id") {
                    Some(Value::ObjectId(id)) => Ok(Entry::Delete { collection, id: *id }),
                    _ => Err(String::from("delete needs an id")),
                }
            op => Err(format!("unknown op {}", op)),
        }
    }
}

fn text_field(doc: &Document, name: &str) -> Result<String, String> {
    match doc.fields.get(name) {
        Some(Value::String(text)) => Ok(text.clone()),
        _ => Err(format!("missing text field {}", name)),
    }
}

fn doc_field(doc: &Document, name: &str) -> Result<Document, String> {
    match doc.fields.get(name) {
        Some(Value::Document(inner)) => Ok(inner.clone()),
        _ => Err(format!("missing document field {}", name)),
    }
}

pub struct Log {
    file: File,
}

impl Log {
    pub fn open(path: &Path) -> Result<(Log, Vec<Entry>), String> {
        let name = path.display();
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)
            .map_err(|e| format!("cannot open {}: {}", name, e))?;

        let mut text = String::new();
        file.read_to_string(&mut text).map_err(|e| format!("cannot read {}: {}", name, e))?;

        // a crash can leave a partial last line, drop it
        let complete = text.rfind('\n').map_or(0, |i| i + 1);
        if complete < text.len() {
            file.set_len(complete as u64).map_err(|e| format!("cannot repair {}: {}", name, e))?;
        }

        let mut entries = Vec::new();
        for (i, line) in text[..complete].lines().enumerate() {
            let entry = Entry::from_line(line).map_err(|e|
                format!("corrupt log {} on line {}: {}", name, i + 1, e)
            )?;
            entries.push(entry);
        }
        Ok((Log { file }, entries))
    }

    pub fn append(&mut self, entry: &Entry) -> Result<(), String> {
        let mut line = entry.to_line();
        line.push('\n');

        self.file.write_all(line.as_bytes()).map_err(|e| format!("cannot write log: {}", e))?;
        self.file.sync_data().map_err(|e| format!("cannot sync log: {}", e))
    }
}
