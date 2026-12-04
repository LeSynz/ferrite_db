use crate::document::document::Document;
use crate::error::Error;
use crate::storage::binary::{ Reader, put_document };

// 0xFE is never in UTF-8, so it can't start a JSON request
pub const MAGIC: [u8; 4] = [0xfe, b'f', b'r', b'1'];

// each message is a u32 length and then a document, in the encoding of the log
pub fn decode(bytes: &[u8]) -> Result<Document, Error> {
    let mut reader = Reader::for_wire(bytes);
    let doc = reader.document().and_then(|doc| reader.finish().map(|_| doc));
    // the reader says storage for bad bytes, here they are the client's
    doc.map_err(|e| {
        match e {
            Error::Storage(message) => Error::bad_request(message),
            other => other,
        }
    })
}

pub fn encode(doc: &Document) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&[0u8; 4]);
    put_document(&mut out, doc, true);
    let len = (out.len() - 4) as u32;
    out[..4].copy_from_slice(&len.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::object_id::ObjectId;
    use crate::document::value::Value;

    fn doc(name: &str, value: Value) -> Document {
        Document::from_pairs(vec![(name, value)])
    }

    // Document has no Debug, so a result can't be unwrapped for its error
    fn code(result: Result<Document, Error>) -> &'static str {
        match result {
            Ok(_) => "ok",
            Err(e) => e.code(),
        }
    }

    #[test]
    fn a_message_has_its_length_first_and_reads_back() {
        let original = Document::from_pairs(
            vec![
                ("cmd", Value::String(String::from("count"))),
                ("limit", Value::Int(5)),
                ("ratio", Value::Float(0.5))
            ]
        );
        let bytes = encode(&original);
        let len = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert_eq!(len, bytes.len() - 4);
        assert!(decode(&bytes[4..]).unwrap() == original);
    }

    #[test]
    fn bad_bytes_are_the_clients_mistake() {
        let good = encode(&doc("a", Value::Int(1)));
        let body = &good[4..];

        let mut extra = body.to_vec();
        extra.push(0);
        let mut unknown = body.to_vec();
        let last = unknown.len() - 9;
        unknown[last] = 99;
        for bad in [&body[..body.len() - 1], &[][..], &extra[..], &unknown[..]] {
            assert_eq!(code(decode(bad)), "bad_request");
        }
    }

    #[test]
    fn nan_and_infinity_do_not_come_in() {
        for n in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let bytes = encode(&doc("a", Value::Float(n)));
            assert_eq!(code(decode(&bytes[4..])), "bad_request");
        }
        assert!(decode(&encode(&doc("a", Value::Float(-0.0)))[4..]).is_ok());
    }

    #[test]
    fn a_request_can_only_hold_so_many_values() {
        let many = Value::Array(vec![Value::Null; crate::document::json::MAX_VALUES + 1]);
        let bytes = encode(&doc("a", many));
        assert_eq!(code(decode(&bytes[4..])), "limit");

        let fits = Value::Array(vec![Value::Null; 1000]);
        assert!(decode(&encode(&doc("a", fits))[4..]).is_ok());
    }

    #[test]
    fn too_deep_is_a_limit() {
        let mut value = Value::Int(1);
        for _ in 0..200 {
            value = Value::Array(vec![value]);
        }
        assert_eq!(code(decode(&encode(&doc("a", value))[4..])), "limit");
    }

    #[test]
    fn fields_go_out_in_the_order_of_their_names_like_in_json() {
        for size in [5usize, 24, 25, 60] {
            let pairs = |names: Vec<usize>| {
                let fields = names
                    .into_iter()
                    .map(|i| (format!("k{:02}", i), Value::Int(i as i64)))
                    .collect::<Vec<_>>();
                let inner = Document::from_pairs(
                    fields
                        .iter()
                        .map(|(n, v)| (n.as_str(), v.clone()))
                        .collect()
                );
                doc("list", Value::Array(vec![Value::Document(inner)]))
            };
            let forward = encode(&pairs((0..size).collect()));
            let backward = encode(&pairs((0..size).rev().collect()));
            assert!(forward == backward, "{} fields", size);
        }
    }

    #[test]
    fn a_plain_date_or_id_document_is_a_date_or_id_like_in_json() {
        let hex = "0123456789abcdef01234567";
        let id = Value::Document(doc("$oid", Value::String(hex.to_string())));
        let date = Value::Document(doc("$date", Value::Int(5)));
        let nested = Value::Array(vec![Value::Document(doc("$date", Value::Int(6)))]);
        let body = Document::from_pairs(vec![("id", id), ("when", date), ("list", nested)]);
        let got = decode(&encode(&body)[4..]).unwrap();
        assert!(got.fields["id"] == Value::ObjectId(ObjectId::from_hex(hex).unwrap()));
        assert!(got.fields["when"] == Value::Date(5));
        assert!(got.fields["list"] == Value::Array(vec![Value::Date(6)]));
    }

    #[test]
    fn a_regex_document_is_a_regex_on_the_wire_too() {
        let inner = Document::from_pairs(
            vec![
                ("pattern", Value::String(String::from("^a"))),
                ("options", Value::String(String::from("i")))
            ]
        );
        let re = Value::Document(doc("$regularExpression", Value::Document(inner)));
        let body = Document::from_pairs(vec![("re", re)]);
        let got = decode(&encode(&body)[4..]).unwrap();
        assert!(got.fields["re"] == Value::regex("^a", "i").unwrap());
        let again = decode(&encode(&got)[4..]).unwrap();
        assert!(again.fields["re"] == got.fields["re"]);
    }

    #[test]
    fn other_documents_with_such_a_key_stay_documents() {
        let two = Document::from_pairs(vec![("$date", Value::Int(5)), ("x", Value::Int(1))]);
        for odd in [
            doc("$date", Value::String(String::from("x"))),
            doc("$oid", Value::String(String::from("nope"))),
            doc("$date", Value::Float(1.5)),
            two,
        ] {
            let body = doc("a", Value::Document(odd));
            let got = decode(&encode(&body)[4..]).unwrap();
            assert!(got == body);
        }
    }

    // cargo test --release codec_bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn codec_bench() {
        use crate::document::json::{ document_to_json, from_json, to_json };
        use std::hint::black_box;
        use std::time::Instant;

        let person = |n: i64| {
            Document::from_pairs(
                vec![
                    ("n", Value::Int(n)),
                    ("name", Value::String(format!("user{}", n))),
                    ("age", Value::Int(20 + (n % 60))),
                    ("city", Value::String(String::from("Leeds"))),
                    ("active", Value::Bool(n % 2 == 0))
                ]
            )
        };
        let insert = Document::from_pairs(
            vec![
                ("cmd", Value::String(String::from("insert"))),
                ("collection", Value::String(String::from("users"))),
                ("doc", Value::Document(person(7)))
            ]
        );
        let docs: Vec<Value> = (0..100).map(|n| Value::Document(person(n))).collect();
        let reply = Document::from_pairs(
            vec![("ok", Value::Bool(true)), ("docs", Value::Array(docs))]
        );

        let time = |name: &str, runs: u32, mut work: Box<dyn FnMut()>| {
            let start = Instant::now();
            for _ in 0..runs {
                work();
            }
            let per = (start.elapsed().as_nanos() as f64) / (runs as f64);
            println!("{:<34} {:>9.0} ns", name, per);
        };

        let line = to_json(&Value::Document(insert.clone()));
        let bytes = encode(&insert);
        println!("insert request: {} bytes as JSON, {} as binary", line.len(), bytes.len() - 4);
        time(
            "parse an insert, JSON",
            200_000,
            Box::new(move || {
                black_box(from_json(black_box(&line)).unwrap());
            })
        );
        let body = bytes[4..].to_vec();
        time(
            "parse an insert, binary",
            200_000,
            Box::new(move || {
                black_box(decode(black_box(&body)).unwrap());
            })
        );

        let json = document_to_json(&reply);
        let binary = encode(&reply);
        println!(
            "reply of 100 documents: {} bytes as JSON, {} as binary",
            json.len(),
            binary.len() - 4
        );
        let r = reply.clone();
        time(
            "write 100 documents, JSON",
            5_000,
            Box::new(move || {
                black_box(document_to_json(black_box(&r)));
            })
        );
        let r = reply.clone();
        time(
            "write 100 documents, binary",
            5_000,
            Box::new(move || {
                black_box(encode(black_box(&r)));
            })
        );
        time(
            "read 100 documents, JSON",
            5_000,
            Box::new(move || {
                black_box(from_json(black_box(&json)).unwrap());
            })
        );
        let body = binary[4..].to_vec();
        time(
            "read 100 documents, binary",
            5_000,
            Box::new(move || {
                black_box(decode(black_box(&body)).unwrap());
            })
        );
    }
}
