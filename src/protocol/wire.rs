use crate::document::document::Document;
use crate::error::Error;
use crate::storage::binary::{ Reader, put_document };

// A connection that starts with these bytes speaks binary, anything else is JSON lines.
// 0xFE is never in UTF-8 text, so it can't be the start of a JSON request, and a browser
// can't be made to send it first.
pub const MAGIC: [u8; 4] = [0xfe, b'f', b'r', b'1'];

// After the magic, each message in either direction is the length of the document as a
// u32 and then the document, in the encoding of the log (`storage::binary`).
pub fn decode(bytes: &[u8]) -> Result<Document, Error> {
    let mut reader = Reader::for_wire(bytes);
    let doc = reader.document().and_then(|doc| reader.finish().map(|_| doc));
    // the reader says "storage" for bytes that are wrong, here they are the client's
    doc.map_err(|e| {
        match e {
            Error::Storage(message) => Error::bad_request(message),
            other => other,
        }
    })
}

// the message as it goes on the wire, length first
pub fn encode(doc: &Document) -> Vec<u8> {
    let mut out = vec![0u8; 4];
    put_document(&mut out, doc);
    let len = (out.len() - 4) as u32;
    out[..4].copy_from_slice(&len.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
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

        // cut short, empty, extra bytes after the end, a type that doesn't exist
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
        // one byte each, and 32 in memory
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
