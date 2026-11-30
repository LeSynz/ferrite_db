use std::io::{ self, BufRead, BufReader, BufWriter, Write };
use std::net::{ TcpListener, TcpStream };
use std::sync::{ Arc, RwLock };
use std::thread;

use crate::engine::database::Database;
use crate::protocol::request::{ Request, error, read, write };

pub fn serve(listener: TcpListener, db: Database) {
    let db = Arc::new(RwLock::new(db));

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                eprintln!("accept failed: {}", e);
                continue;
            }
        };

        let db = Arc::clone(&db);
        thread::spawn(move || {
            if let Err(e) = handle(stream, &db) {
                eprintln!("connection closed: {}", e);
            }
        });
    }
}

fn handle(stream: TcpStream, db: &RwLock<Database>) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = BufWriter::new(stream);
    let mut line = String::new();

    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }

        let response = respond(db, text);
        writer.write_all(response.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
}

fn respond(db: &RwLock<Database>, line: &str) -> String {
    match Request::parse(line) {
        Err(e) => error(&e),
        Ok(request) if request.is_write() => write(&mut db.write().unwrap(), request),
        Ok(request) => read(&db.read().unwrap(), &request),
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::document::json::from_json;
    use crate::document::value::Value;

    struct Client {
        reader: BufReader<TcpStream>,
        stream: TcpStream,
    }

    impl Client {
        fn connect(addr: std::net::SocketAddr) -> Client {
            let stream = TcpStream::connect(addr).unwrap();
            Client { reader: BufReader::new(stream.try_clone().unwrap()), stream }
        }

        fn ask(&mut self, line: &str) -> String {
            writeln!(self.stream, "{}", line).unwrap();
            let mut reply = String::new();
            self.reader.read_line(&mut reply).unwrap();
            reply
        }
    }

    fn start() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || serve(listener, Database::new()));
        addr
    }

    #[test]
    fn answers_json_lines() {
        let mut client = Client::connect(start());

        let reply = client.ask(r#"{"cmd":"insert","collection":"users","doc":{"name":"Dylan","age":25}}"#);
        assert!(reply.contains(r#""ok":true"#), "{}", reply);

        let reply = client.ask(r#"{"cmd":"find","collection":"users","filter":{"age":{"$gt":18}}}"#);
        assert!(reply.contains(r#""name":"Dylan""#), "{}", reply);

        let reply = client.ask("not json");
        assert!(reply.contains(r#""ok":false"#), "{}", reply);

        // the connection survives a bad request
        let reply = client.ask(r#"{"cmd":"find","collection":"users"}"#);
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
    }

    #[test]
    fn many_clients_at_once() {
        let addr = start();

        let clients: Vec<_> = (0..4)
            .map(|c| {
                thread::spawn(move || {
                    let mut client = Client::connect(addr);
                    for i in 0..50 {
                        let line = format!(r#"{{"cmd":"insert","collection":"n","doc":{{"c":{},"i":{}}}}}"#, c, i);
                        assert!(client.ask(&line).contains(r#""ok":true"#));
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }

        let mut client = Client::connect(addr);
        let reply = client.ask(r#"{"cmd":"find","collection":"n"}"#);
        let Value::Document(reply) = from_json(&reply).unwrap() else { panic!("not a document") };
        let Some(Value::Array(docs)) = reply.fields.get("docs") else { panic!("no docs") };
        assert_eq!(docs.len(), 200);
    }
}
