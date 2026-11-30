use std::io::{ self, BufRead, BufReader, BufWriter, ErrorKind, Read, Write };
use std::net::{ Shutdown, TcpListener, TcpStream };
use std::sync::atomic::{ AtomicUsize, Ordering };
use std::sync::{ Arc, RwLock };
use std::thread;
use std::time::Duration;

use crate::engine::database::Database;
use crate::protocol::request::{ Request, authenticated, error, read, write };
use crate::storage::log::Durable;

pub mod auth;

#[derive(Clone, Copy)]
pub struct Limits {
    // longest request in bytes, newline included
    pub max_line: usize,
    pub max_connections: usize,
    // a client that sends or reads nothing for this long is dropped
    pub idle_timeout: Duration,
    // a client that has not logged in by then is dropped, when there is a token
    pub login_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_line: 16 << 20,
            max_connections: 1000,
            idle_timeout: Duration::from_secs(60),
            login_timeout: Duration::from_secs(10),
        }
    }
}

// a connection's read buffer is not kept above this between requests
const KEEP_BUFFER: usize = 64 << 10;

// a login is a short line, so a client that has not logged in gets less room
const LOGIN_LINE: usize = 4096;

// slows down guessing, each wrong guess also costs the client its connection
const WRONG_TOKEN_DELAY: Duration = Duration::from_millis(300);

// With a token, a connection has to send {"cmd":"auth","token":"..."} before
// anything else is answered.
pub fn serve_with(listener: TcpListener, db: Database, limits: Limits, token: Option<String>) {
    let durable = db.durable();
    let db = Arc::new(RwLock::new(db));
    let token: Option<Arc<str>> = token.map(Arc::from);
    let active = Arc::new(AtomicUsize::new(0));

    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                eprintln!("accept failed: {}", e);
                continue;
            }
        };

        if active.fetch_add(1, Ordering::AcqRel) >= limits.max_connections {
            active.fetch_sub(1, Ordering::AcqRel);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = send(&mut stream, &error("too many connections"));
            continue;
        }

        let slot = Slot(Arc::clone(&active));
        let db = Arc::clone(&db);
        let durable = durable.clone();
        let token = token.clone();
        let spawned = thread::Builder::new().spawn(move || {
            let _slot = slot;
            match handle(stream, &db, durable.as_ref(), limits, token.as_deref()) {
                Err(e) if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    eprintln!("connection closed: {}", e);
                }
                _ => {}
            }
        });
        if let Err(e) = spawned {
            eprintln!("cannot start a thread for the connection: {}", e);
        }
    }
}

// counts a connection until its thread ends, however it ends
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn handle(
    stream: TcpStream,
    db: &RwLock<Database>,
    durable: Option<&Durable>,
    limits: Limits,
    token: Option<&str>
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(limits.idle_timeout))?;
    let mut logged_in = token.is_none();
    let wait = if logged_in { limits.idle_timeout } else { limits.login_timeout };
    stream.set_read_timeout(Some(wait))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = BufWriter::new(stream);
    let mut line = String::new();

    loop {
        let max_line = if logged_in { limits.max_line } else { LOGIN_LINE.min(limits.max_line) };

        line.clear();
        // reading one byte past the limit shows a line is too long without reading all of it
        let read = (&mut reader).take((max_line as u64) + 1).read_line(&mut line)?;
        if read == 0 {
            return Ok(());
        }
        if line.len() > max_line {
            send(&mut writer, &error("request too long"))?;
            return hang_up(&mut reader, &writer);
        }

        let text = line.trim();
        if !text.is_empty() {
            let response = match token {
                Some(token) if !logged_in => {
                    match login(text, token) {
                        Login::Accepted => {
                            logged_in = true;
                            writer.get_ref().set_read_timeout(Some(limits.idle_timeout))?;
                            authenticated()
                        }
                        Login::Wrong => {
                            thread::sleep(WRONG_TOKEN_DELAY);
                            send(&mut writer, &error("authentication failed"))?;
                            return hang_up(&mut reader, &writer);
                        }
                        Login::Required => error("authentication required"),
                    }
                }
                _ => respond(db, durable, token.is_some(), text),
            };
            send(&mut writer, &response)?;
        }

        if line.capacity() > KEEP_BUFFER {
            line = String::new();
        }
    }
}

enum Login {
    Accepted,
    Wrong,
    Required,
}

// anything that is not a login, including a line that is not even JSON, gets the
// same answer, so a client that has not logged in learns nothing about the protocol
fn login(line: &str, token: &str) -> Login {
    match Request::parse(line) {
        Ok(Request::Auth { token: given }) if auth::same(given.as_bytes(), token.as_bytes()) => {
            Login::Accepted
        }
        Ok(Request::Auth { .. }) => Login::Wrong,
        _ => Login::Required,
    }
}

// Closing a socket that still has unread data in it makes the OS reset the
// connection, and the reset can wipe out the reply the client has not read yet.
// So stop sending, read what is left (not too much of it), then close.
fn hang_up(reader: &mut BufReader<TcpStream>, writer: &BufWriter<TcpStream>) -> io::Result<()> {
    let stream = writer.get_ref();
    stream.shutdown(Shutdown::Write)?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    let _ = io::copy(&mut reader.take(1 << 20), &mut io::sink());
    Ok(())
}

fn send(writer: &mut impl Write, text: &str) -> io::Result<()> {
    writer.write_all(text.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn respond(
    db: &RwLock<Database>,
    durable: Option<&Durable>,
    auth_enabled: bool,
    line: &str
) -> String {
    match Request::parse(line) {
        Err(e) => error(&e),
        Ok(Request::Auth { .. }) if auth_enabled => authenticated(),
        Ok(Request::Auth { .. }) => error("authentication is not enabled"),
        Ok(request) if request.is_write() => {
            let (response, ticket) = {
                let mut db = db.write().unwrap();
                (write(&mut db, request), durable.map(|d| d.appended()))
            };

            if let (Some(durable), Some(ticket)) = (durable, ticket) {
                if let Err(e) = durable.wait(ticket) {
                    return error(&e);
                }
            }
            response
        }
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
            stream.set_nodelay(true).unwrap();
            Client { reader: BufReader::new(stream.try_clone().unwrap()), stream }
        }

        fn ask(&mut self, line: &str) -> String {
            self.stream.write_all(format!("{}\n", line).as_bytes()).unwrap();
            let mut reply = String::new();
            self.reader.read_line(&mut reply).unwrap();
            reply
        }
    }

    fn start() -> std::net::SocketAddr {
        start_with(Database::new())
    }

    fn start_with(db: Database) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || serve_with(listener, db, Limits::default(), None));
        addr
    }

    fn start_limited(limits: Limits) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || serve_with(listener, Database::new(), limits, None));
        addr
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn start_locked(limits: Limits) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = Some(String::from(TOKEN));
        thread::spawn(move || serve_with(listener, Database::new(), limits, token));
        addr
    }

    fn auth_line(token: &str) -> String {
        format!(r#"{{"cmd":"auth","token":"{}"}}"#, token)
    }

    fn insert_line(client: usize, i: usize) -> String {
        format!(r#"{{"cmd":"insert","collection":"n","doc":{{"c":{},"i":{}}}}}"#, client, i)
    }

    fn temp_path(name: &str) -> std::path::PathBuf {
        let path = std::path::PathBuf::from(
            format!("target/ferrite_{}_{}.log", name, std::process::id())
        );
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn answers_json_lines() {
        let mut client = Client::connect(start());

        let reply = client.ask(
            r#"{"cmd":"insert","collection":"users","doc":{"name":"Dylan","age":25}}"#
        );
        assert!(reply.contains(r#""ok":true"#), "{}", reply);

        let reply = client.ask(
            r#"{"cmd":"find","collection":"users","filter":{"age":{"$gt":18}}}"#
        );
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
                        let line = format!(
                            r#"{{"cmd":"insert","collection":"n","doc":{{"c":{},"i":{}}}}}"#,
                            c,
                            i
                        );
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

    #[test]
    fn group_commit_replies_after_the_write_is_in_the_log() {
        use crate::storage::log::SyncPolicy;

        let path = temp_path("group_server");
        let addr = start_with(Database::open(&path, SyncPolicy::Group).unwrap());

        let clients: Vec<_> = (0..4)
            .map(|c| {
                let path = path.clone();
                thread::spawn(move || {
                    let mut client = Client::connect(addr);
                    for i in 0..50 {
                        assert!(client.ask(&insert_line(c, i)).contains(r#""ok":true"#));
                        // the reply came back, so this entry is already in the file
                        let lines = std::fs::read_to_string(&path).unwrap().lines().count();
                        assert!(lines > i);
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }

        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 200);
        std::fs::remove_file(&path).unwrap();
    }

    // cargo test --release clients_bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn clients_bench() {
        use std::time::{ Duration, Instant };

        use crate::storage::log::SyncPolicy;

        let total = 3000;
        let policies = [
            ("fsync every write", SyncPolicy::Always),
            ("group commit", SyncPolicy::Group),
            ("fsync every 100 ms", SyncPolicy::Every(Duration::from_millis(100))),
        ];

        for (name, policy) in policies {
            for clients in [1, 4, 16, 64] {
                let path = temp_path("clients_bench");
                let addr = start_with(Database::open(&path, policy).unwrap());

                let start = Instant::now();
                let threads: Vec<_> = (0..clients)
                    .map(|c| {
                        thread::spawn(move || {
                            let mut client = Client::connect(addr);
                            for i in 0..total / clients {
                                assert!(client.ask(&insert_line(c, i)).contains(r#""ok":true"#));
                            }
                        })
                    })
                    .collect();
                for thread in threads {
                    thread.join().unwrap();
                }

                let secs = start.elapsed().as_secs_f64();
                let writes = (total / clients) * clients;
                println!(
                    "{:<20} {:>3} clients {:>10.0} writes/s",
                    name,
                    clients,
                    (writes as f64) / secs
                );
                std::fs::remove_file(&path).unwrap();
            }
        }
    }

    const FIND: &str = r#"{"cmd":"find","collection":"u"}"#;

    #[test]
    fn a_line_over_the_limit_is_refused_and_the_connection_closed() {
        let limits = Limits { max_line: 100, ..Limits::default() };
        let mut client = Client::connect(start_limited(limits));

        assert!(client.ask(FIND).contains(r#""ok":true"#));

        let reply = client.ask(&"x".repeat(150));
        assert!(reply.contains("request too long"), "{}", reply);
        assert_eq!(client.ask(FIND), "");
    }

    #[test]
    fn a_line_without_a_newline_cannot_grow_forever() {
        let limits = Limits { max_line: 1000, ..Limits::default() };
        let addr = start_limited(limits);
        let mut stream = TcpStream::connect(addr).unwrap();

        // 1 MB and no newline: the server has to answer without waiting for one
        let chunk = [b'x'; 1000];
        let mut sent = 0;
        while sent < 1_000_000 {
            if stream.write_all(&chunk).is_err() {
                break;
            }
            sent += chunk.len();
        }

        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        assert!(reply.contains("request too long"), "{}", reply);
    }

    #[test]
    fn deeply_nested_requests_get_an_error_not_a_crash() {
        let addr = start();
        let mut client = Client::connect(addr);

        let bomb = format!(
            r#"{{"cmd":"insert","collection":"u","doc":{{"a":{}}}}}"#,
            "[".repeat(200_000)
        );
        let reply = client.ask(&bomb);
        assert!(reply.contains(r#""ok":false"#), "{}", reply);
        assert!(reply.contains("nested too deeply"), "{}", reply);

        // the server is still there
        assert!(client.ask(FIND).contains(r#""ok":true"#));
        assert!(Client::connect(addr).ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn too_many_connections_are_turned_away_and_slots_come_back() {
        let limits = Limits { max_connections: 2, ..Limits::default() };
        let addr = start_limited(limits);

        let mut first = Client::connect(addr);
        let mut second = Client::connect(addr);
        assert!(first.ask(FIND).contains(r#""ok":true"#));
        assert!(second.ask(FIND).contains(r#""ok":true"#));

        let mut third = Client::connect(addr);
        assert!(third.ask(FIND).contains("too many connections"));

        // closing one frees a slot, once the server's thread notices
        drop(first);
        let mut served = false;
        for _ in 0..100 {
            if Client::connect(addr).ask(FIND).contains(r#""ok":true"#) {
                served = true;
                break;
            }
            thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(served);
        assert!(second.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn a_silent_client_is_dropped() {
        let limits = Limits {
            idle_timeout: std::time::Duration::from_millis(200),
            ..Limits::default()
        };
        let mut client = Client::connect(start_limited(limits));

        thread::sleep(std::time::Duration::from_millis(600));
        assert_eq!(client.ask(FIND), "");
    }

    #[test]
    fn a_busy_client_is_not_dropped() {
        let limits = Limits {
            idle_timeout: std::time::Duration::from_millis(300),
            ..Limits::default()
        };
        let mut client = Client::connect(start_limited(limits));

        for _ in 0..6 {
            thread::sleep(std::time::Duration::from_millis(100));
            assert!(client.ask(FIND).contains(r#""ok":true"#));
        }
    }

    #[test]
    fn nothing_is_answered_before_the_login() {
        let mut client = Client::connect(start_locked(Limits::default()));

        let inserts = [
            r#"{"cmd":"insert","collection":"u","doc":{"a":1}}"#,
            FIND,
            r#"{"cmd":"compact"}"#,
            "not even json",
            "[]",
            "",
        ];
        for line in inserts {
            if line.is_empty() {
                continue;
            }
            let reply = client.ask(line);
            assert!(reply.contains("authentication required"), "{} gave {}", line, reply);
        }

        // and nothing got through
        assert!(client.ask(&auth_line(TOKEN)).contains(r#""ok":true"#));
        assert!(client.ask(FIND).contains(r#""docs":[]"#));
    }

    #[test]
    fn the_right_token_unlocks_the_connection() {
        let mut client = Client::connect(start_locked(Limits::default()));

        assert!(client.ask(&auth_line(TOKEN)).contains(r#""authenticated":true"#));
        assert!(
            client
                .ask(r#"{"cmd":"insert","collection":"u","doc":{"a":1}}"#)
                .contains(r#""ok":true"#)
        );
        assert!(client.ask(FIND).contains(r#""a":1"#));
        // logging in twice is harmless
        assert!(client.ask(&auth_line(TOKEN)).contains(r#""ok":true"#));
        assert!(client.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn a_wrong_token_is_refused_and_the_connection_closed() {
        let addr = start_locked(Limits::default());

        let wrong = [
            "wrong",
            "",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdeg",
            "0123456789abcdef0123456789abcdef0",
        ];
        for token in wrong {
            let mut client = Client::connect(addr);
            let reply = client.ask(&auth_line(token));
            assert!(reply.contains("authentication failed"), "{:?} gave {}", token, reply);
            assert_eq!(client.ask(FIND), "");
        }

        // a wrong guess on one connection does not lock out the right one
        assert!(Client::connect(addr).ask(&auth_line(TOKEN)).contains(r#""ok":true"#));
    }

    #[test]
    fn each_connection_has_to_log_in() {
        let addr = start_locked(Limits::default());

        let mut first = Client::connect(addr);
        assert!(first.ask(&auth_line(TOKEN)).contains(r#""ok":true"#));

        let mut second = Client::connect(addr);
        assert!(second.ask(FIND).contains("authentication required"));
        assert!(first.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn the_token_is_not_in_any_reply() {
        let mut client = Client::connect(start_locked(Limits::default()));
        for line in ["x", FIND, &auth_line("nope")] {
            assert!(!client.ask(line).contains(TOKEN));
        }
    }

    #[test]
    fn auth_without_a_token_set_says_so() {
        let mut client = Client::connect(start());
        assert!(client.ask(&auth_line("anything")).contains("authentication is not enabled"));
        assert!(client.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn a_login_line_has_to_be_short() {
        let mut client = Client::connect(start_locked(Limits::default()));
        let reply = client.ask(&format!("{}{}", auth_line(TOKEN), " ".repeat(5000)));
        assert!(reply.contains("request too long"), "{}", reply);
        assert_eq!(client.ask(FIND), "");
    }

    #[test]
    fn a_big_request_is_fine_after_the_login() {
        let mut client = Client::connect(start_locked(Limits::default()));
        assert!(client.ask(&auth_line(TOKEN)).contains(r#""ok":true"#));

        let big = "x".repeat(100_000);
        let line = format!(r#"{{"cmd":"insert","collection":"u","doc":{{"a":"{}"}}}}"#, big);
        assert!(client.ask(&line).contains(r#""ok":true"#));
    }

    #[test]
    fn a_client_that_never_logs_in_is_dropped_sooner() {
        let limits = Limits {
            login_timeout: std::time::Duration::from_millis(200),
            ..Limits::default()
        };
        let mut client = Client::connect(start_locked(limits));

        thread::sleep(std::time::Duration::from_millis(600));
        assert_eq!(client.ask(FIND), "");
    }

    #[test]
    fn after_the_login_the_normal_idle_timeout_applies() {
        let limits = Limits {
            login_timeout: std::time::Duration::from_millis(200),
            idle_timeout: std::time::Duration::from_secs(30),
            ..Limits::default()
        };
        let mut client = Client::connect(start_locked(limits));

        assert!(client.ask(&auth_line(TOKEN)).contains(r#""ok":true"#));
        thread::sleep(std::time::Duration::from_millis(600));
        assert!(client.ask(FIND).contains(r#""ok":true"#));
    }
}
