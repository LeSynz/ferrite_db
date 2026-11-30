use std::io::{ self, BufRead, BufReader, ErrorKind, Read, Write };
use std::net::{ Shutdown, TcpListener, TcpStream };
use std::sync::atomic::{ AtomicUsize, Ordering };
use std::sync::{ Arc, RwLock };
use std::thread;
use std::time::{ Duration, Instant };

use rustls::{ ServerConfig, ServerConnection, StreamOwned };

use crate::engine::database::Database;
use crate::error::Error;
use crate::protocol::request::{ Request, authenticated, error, read, write };
use crate::storage::log::Durable;

pub mod auth;
pub mod tls;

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

// how long a connection that is being closed has to read what is left in it
const HANG_UP_TIME: Duration = Duration::from_secs(2);

// A connection that has to finish what it is doing by a deadline. The timeouts of
// a socket start over with every byte that comes in, so a client that sends one byte a
// minute is never too slow for them and can hold a thread for as long as it likes.
// This takes what is left of the deadline before each read and each write.
struct Timed {
    stream: TcpStream,
    deadline: Instant,
}

impl Timed {
    fn left(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(ErrorKind::TimedOut.into())
        } else {
            Ok(left)
        }
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.left()?))?;
        self.stream.read(buf)
    }
}

impl Write for Timed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.left()?))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

// What the server needs from a connection, plain or TLS.
trait Connection: Read + Write {
    // what is read and written from now on has to be done by then
    fn set_deadline(&mut self, deadline: Instant);

    // stop sending, and tell the other end so
    fn stop_sending(&mut self) -> io::Result<()>;
}

impl Connection for Timed {
    fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = deadline;
    }

    fn stop_sending(&mut self) -> io::Result<()> {
        self.stream.shutdown(Shutdown::Write)
    }
}

impl Connection for StreamOwned<ServerConnection, Timed> {
    fn set_deadline(&mut self, deadline: Instant) {
        self.sock.deadline = deadline;
    }

    fn stop_sending(&mut self) -> io::Result<()> {
        self.conn.send_close_notify();
        self.flush()?;
        self.sock.stream.shutdown(Shutdown::Write)
    }
}

// With a token, a connection has to send {"cmd":"auth","token":"..."} before
// anything else is answered. With a TLS config, every connection is TLS.
pub fn serve_with(
    listener: TcpListener,
    db: Database,
    limits: Limits,
    token: Option<String>,
    tls: Option<Arc<ServerConfig>>
) {
    let durable = db.durable();
    let db = Arc::new(RwLock::new(db));
    let token: Option<Arc<str>> = token.map(Arc::from);
    let active = Arc::new(AtomicUsize::new(0));
    let mut last_report: Option<Instant> = None;

    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                // Running out of file descriptors fails every accept at once, and trying
                // again straight away would spin and fill the log. Wait for some to free up.
                if last_report.is_none_or(|at| at.elapsed() > Duration::from_secs(1)) {
                    eprintln!("accept failed: {}", e);
                    last_report = Some(Instant::now());
                }
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };

        if active.fetch_add(1, Ordering::AcqRel) >= limits.max_connections {
            active.fetch_sub(1, Ordering::AcqRel);
            // a client that is waiting to start TLS can't read a plain answer
            if tls.is_none() {
                let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                let _ = send(&mut stream, &error(&Error::limit("too many connections")));
            }
            continue;
        }

        let slot = Slot(Arc::clone(&active));
        let db = Arc::clone(&db);
        let durable = durable.clone();
        let token = token.clone();
        let tls = tls.clone();
        let spawned = thread::Builder::new().spawn(move || {
            let _slot = slot;
            let result = run(stream, tls, &db, durable.as_ref(), limits, token.as_deref());
            match result {
                // a client that goes away, or sends what is not TLS to a TLS port, is its own business
                Err(e) if
                    !matches!(
                        e.kind(),
                        ErrorKind::WouldBlock |
                            ErrorKind::TimedOut |
                            ErrorKind::UnexpectedEof |
                            ErrorKind::InvalidData |
                            ErrorKind::ConnectionReset |
                            ErrorKind::BrokenPipe
                    )
                => {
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

fn run(
    stream: TcpStream,
    tls: Option<Arc<ServerConfig>>,
    db: &RwLock<Database>,
    durable: Option<&Durable>,
    limits: Limits,
    token: Option<&str>
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    // handle moves the deadline on, this is for the TLS handshake and the first request
    let first = if token.is_none() { limits.idle_timeout } else { limits.login_timeout };
    let stream = Timed { stream, deadline: Instant::now() + first };

    match tls {
        Some(config) => {
            let conn = ServerConnection::new(config).map_err(io::Error::other)?;
            handle(StreamOwned::new(conn, stream), db, durable, limits, token)
        }
        None => handle(stream, db, durable, limits, token),
    }
}

fn handle<S: Connection>(
    stream: S,
    db: &RwLock<Database>,
    durable: Option<&Durable>,
    limits: Limits,
    token: Option<&str>
) -> io::Result<()> {
    let mut logged_in = token.is_none();
    // With a token, the whole login has this long, however many lines the client sends,
    // so that blank lines every few seconds can't keep a connection that never logs in.
    let login_by = Instant::now() + limits.login_timeout;
    // when the request that is being waited for has to be all there, and not later: it is
    // not moved by blank lines, only by a request that was answered
    let mut deadline =
        Instant::now() + (if logged_in { limits.idle_timeout } else { limits.login_timeout });
    let mut spoke = false;

    let mut reader = BufReader::new(stream);
    let mut line: Vec<u8> = Vec::new();

    loop {
        let by = if logged_in { deadline } else { deadline.min(login_by) };
        reader.get_mut().set_deadline(by);
        let max_line = if logged_in { limits.max_line } else { LOGIN_LINE.min(limits.max_line) };

        line.clear();
        // reading one byte past the limit shows a line is too long without reading all of it
        let read = (&mut reader).take((max_line as u64) + 1).read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        if line.len() > max_line {
            reply(&mut reader, &error(&Error::limit("request too long")), limits.idle_timeout)?;
            return hang_up(&mut reader);
        }

        // None if it is not text. It still counts as a line, and is answered.
        let text = std::str::from_utf8(&line).ok().map(str::trim);
        if text == Some("") {
            continue;
        }

        // The first thing on a connection has to look like a request. A web page can make
        // a browser send HTTP to this port, a request line and headers it does not
        // control, and then a body that it does. Those lines are refused one by one, and
        // the body would be run. Closing at the first one that is not ours ends that.
        if !spoke {
            spoke = true;
            if !text.is_some_and(|text| text.starts_with('{')) {
                reply(
                    &mut reader,
                    &error(&Error::bad_request("that is not the ferrite protocol")),
                    limits.idle_timeout
                )?;
                return hang_up(&mut reader);
            }
        }

        let response = match (text, token) {
            (None, Some(_)) if !logged_in => error(&Error::unauthorized("authentication required")),
            (None, _) => error(&Error::bad_request("the request is not text")),
            (Some(text), Some(token)) if !logged_in => {
                match login(text, token) {
                    Login::Accepted => {
                        logged_in = true;
                        authenticated()
                    }
                    Login::Wrong => {
                        thread::sleep(WRONG_TOKEN_DELAY);
                        reply(
                            &mut reader,
                            &error(&Error::unauthorized("authentication failed")),
                            limits.idle_timeout
                        )?;
                        return hang_up(&mut reader);
                    }
                    Login::Required => error(&Error::unauthorized("authentication required")),
                }
            }
            (Some(text), _) => respond(db, durable, token.is_some(), text),
        };
        reply(&mut reader, &response, limits.idle_timeout)?;

        // answered, so the next request has the full time
        deadline = Instant::now() + limits.idle_timeout;
        if line.capacity() > KEEP_BUFFER {
            line = Vec::new();
        }
    }
}

// sends a reply, all of it by `wait` from now
fn reply<S: Connection>(reader: &mut BufReader<S>, text: &str, wait: Duration) -> io::Result<()> {
    reader.get_mut().set_deadline(Instant::now() + wait);
    send(reader.get_mut(), text)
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
// So stop sending, read what is left (not too much of it, and not for long), then close.
fn hang_up<S: Connection>(reader: &mut BufReader<S>) -> io::Result<()> {
    reader.get_mut().stop_sending()?;
    reader.get_mut().set_deadline(Instant::now() + HANG_UP_TIME);
    let _ = io::copy(&mut reader.take(1 << 20), &mut io::sink());
    Ok(())
}

// one write, so a reply is one TLS record and one packet, not two
fn send(stream: &mut impl Write, text: &str) -> io::Result<()> {
    let mut reply = Vec::with_capacity(text.len() + 1);
    reply.extend_from_slice(text.as_bytes());
    reply.push(b'\n');
    stream.write_all(&reply)?;
    stream.flush()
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
        Ok(Request::Auth { .. }) => error(&Error::bad_request("authentication is not enabled")),
        Ok(request) if request.is_write() => {
            let (response, ticket) = {
                let mut db = db.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                (write(&mut db, request), durable.map(|d| d.appended()))
            };

            if let (Some(durable), Some(ticket)) = (durable, ticket) {
                if let Err(e) = durable.wait(ticket) {
                    return error(&e);
                }
            }
            response
        }
        Ok(request) => read(&db.read().unwrap_or_else(|poisoned| poisoned.into_inner()), &request),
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
        thread::spawn(move || serve_with(listener, db, Limits::default(), None, None));
        addr
    }

    fn start_limited(limits: Limits) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || serve_with(listener, Database::new(), limits, None, None));
        addr
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn start_locked(limits: Limits) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = Some(String::from(TOKEN));
        thread::spawn(move || serve_with(listener, Database::new(), limits, token, None));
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
        assert!(reply.contains(r#""code":"limit""#), "{}", reply);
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
        let reply = third.ask(FIND);
        assert!(reply.contains("too many connections"), "{}", reply);
        assert!(reply.contains(r#""code":"limit""#), "{}", reply);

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
            assert!(reply.contains(r#""code":"unauthorized""#), "{} gave {}", line, reply);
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
            assert!(reply.contains(r#""code":"unauthorized""#), "{:?} gave {}", token, reply);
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

    // ---- over TLS

    use rustls::pki_types::{ CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName };
    use rustls::{ ClientConfig, ClientConnection, RootCertStore };

    struct Identity {
        cert: CertificateDer<'static>,
        key: Vec<u8>,
        cert_pem: String,
        key_pem: String,
    }

    fn identity(names: &[&str]) -> Identity {
        let names: Vec<String> = names
            .iter()
            .map(|n| n.to_string())
            .collect();
        let made = rcgen::generate_simple_self_signed(names).unwrap();
        Identity {
            cert: made.cert.der().clone(),
            key: made.signing_key.serialize_der(),
            cert_pem: made.cert.pem(),
            key_pem: made.signing_key.serialize_pem(),
        }
    }

    fn server_config(identity: &Identity) -> Arc<ServerConfig> {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key.clone()));
        tls::config(vec![identity.cert.clone()], key).unwrap()
    }

    // a client that trusts the given certificate, or nothing at all
    fn client_config(trusts: Option<&Identity>) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        if let Some(identity) = trusts {
            roots.add(identity.cert.clone()).unwrap();
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(config)
    }

    fn start_tls(
        config: Arc<ServerConfig>,
        limits: Limits,
        token: Option<&str>
    ) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = token.map(String::from);
        thread::spawn(move || serve_with(listener, Database::new(), limits, token, Some(config)));
        addr
    }

    struct TlsClient {
        reader: BufReader<StreamOwned<ClientConnection, TcpStream>>,
    }

    impl TlsClient {
        fn connect(addr: std::net::SocketAddr, config: &Arc<ClientConfig>) -> TlsClient {
            let tcp = TcpStream::connect(addr).unwrap();
            tcp.set_nodelay(true).unwrap();
            tcp.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let name = ServerName::try_from("localhost").unwrap();
            let conn = ClientConnection::new(Arc::clone(config), name).unwrap();
            TlsClient { reader: BufReader::new(StreamOwned::new(conn, tcp)) }
        }

        // an empty reply if the connection could not be used, whatever the reason
        fn ask(&mut self, line: &str) -> String {
            let stream = self.reader.get_mut();
            if
                stream.write_all(format!("{}\n", line).as_bytes()).is_err() ||
                stream.flush().is_err()
            {
                return String::new();
            }
            let mut reply = String::new();
            match self.reader.read_line(&mut reply) {
                Ok(_) => reply,
                Err(_) => String::new(),
            }
        }
    }

    #[test]
    fn answers_json_lines_over_tls() {
        let id = identity(&["localhost"]);
        let addr = start_tls(server_config(&id), Limits::default(), None);
        let mut client = TlsClient::connect(addr, &client_config(Some(&id)));

        let reply = client.ask(
            r#"{"cmd":"insert","collection":"users","doc":{"name":"Dylan","age":25}}"#
        );
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
        let reply = client.ask(
            r#"{"cmd":"find","collection":"users","filter":{"age":{"$gt":18}}}"#
        );
        assert!(reply.contains(r#""name":"Dylan""#), "{}", reply);
        let reply = client.ask("not json");
        assert!(reply.contains(r#""code":"bad_request""#), "{}", reply);
        assert!(client.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn the_login_works_over_tls() {
        let id = identity(&["localhost"]);
        let addr = start_tls(server_config(&id), Limits::default(), Some(TOKEN));
        let config = client_config(Some(&id));

        let mut client = TlsClient::connect(addr, &config);
        assert!(client.ask(FIND).contains("authentication required"));
        assert!(client.ask(&auth_line(TOKEN)).contains(r#""ok":true"#));
        assert!(client.ask(FIND).contains(r#""ok":true"#));

        let mut wrong = TlsClient::connect(addr, &config);
        assert!(wrong.ask(&auth_line("wrong")).contains("authentication failed"));
        assert_eq!(wrong.ask(FIND), "");
    }

    #[test]
    fn a_client_that_does_not_trust_the_certificate_gets_nothing() {
        let id = identity(&["localhost"]);
        let stranger = identity(&["localhost"]);
        let addr = start_tls(server_config(&id), Limits::default(), None);

        let mut distrustful = TlsClient::connect(addr, &client_config(None));
        assert_eq!(distrustful.ask(FIND), "");
        let mut wrong_ca = TlsClient::connect(addr, &client_config(Some(&stranger)));
        assert_eq!(wrong_ca.ask(FIND), "");

        // the server is still fine for one that does
        let mut good = TlsClient::connect(addr, &client_config(Some(&id)));
        assert!(good.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn a_certificate_for_another_name_is_refused() {
        let id = identity(&["example.com"]);
        let addr = start_tls(server_config(&id), Limits::default(), None);
        // the client asks for localhost, and the certificate says example.com
        let mut client = TlsClient::connect(addr, &client_config(Some(&id)));
        assert_eq!(client.ask(FIND), "");
    }

    #[test]
    fn plain_text_does_not_work_on_a_tls_port() {
        let id = identity(&["localhost"]);
        let addr = start_tls(server_config(&id), Limits::default(), None);

        let mut plain = Client::connect(addr);
        let mut reply = String::new();
        plain.stream.write_all(format!("{}\n", FIND).as_bytes()).unwrap();
        let _ = plain.reader.read_line(&mut reply);
        assert!(!reply.contains(r#""ok":true"#), "{}", reply);

        let mut good = TlsClient::connect(addr, &client_config(Some(&id)));
        assert!(good.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn the_limits_hold_over_tls() {
        let id = identity(&["localhost"]);
        let limits = Limits {
            max_line: 100,
            idle_timeout: std::time::Duration::from_millis(300),
            ..Limits::default()
        };
        let addr = start_tls(server_config(&id), limits, None);
        let config = client_config(Some(&id));

        let mut long = TlsClient::connect(addr, &config);
        assert!(long.ask(FIND).contains(r#""ok":true"#));
        let reply = long.ask(&"x".repeat(150));
        assert!(reply.contains("request too long"), "{}", reply);
        assert!(reply.contains(r#""code":"limit""#), "{}", reply);
        assert_eq!(long.ask(FIND), "");

        let mut silent = TlsClient::connect(addr, &config);
        assert!(silent.ask(FIND).contains(r#""ok":true"#));
        thread::sleep(std::time::Duration::from_millis(800));
        assert_eq!(silent.ask(FIND), "");

        // the line limit above would stop this one first, so it gets a server of its own
        let bomb = format!(
            r#"{{"cmd":"insert","collection":"u","doc":{{"a":{}}}}}"#,
            "[".repeat(300)
        );
        let addr = start_tls(server_config(&id), Limits::default(), None);
        let mut deep = TlsClient::connect(addr, &config);
        let reply = deep.ask(&bomb);
        assert!(reply.contains("nested too deeply"), "{}", reply);
        assert!(deep.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn many_tls_clients_at_once() {
        let id = identity(&["localhost"]);
        let addr = start_tls(server_config(&id), Limits::default(), None);
        let config = client_config(Some(&id));

        let clients: Vec<_> = (0..4)
            .map(|c| {
                let config = Arc::clone(&config);
                thread::spawn(move || {
                    let mut client = TlsClient::connect(addr, &config);
                    for i in 0..50 {
                        assert!(client.ask(&insert_line(c, i)).contains(r#""ok":true"#));
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }

        let mut client = TlsClient::connect(addr, &config);
        let reply = client.ask(r#"{"cmd":"count","collection":"n"}"#);
        assert!(reply.contains(r#""count":200"#), "{}", reply);
    }

    #[test]
    fn a_big_reply_goes_through_tls() {
        let id = identity(&["localhost"]);
        let addr = start_tls(server_config(&id), Limits::default(), None);
        let mut client = TlsClient::connect(addr, &client_config(Some(&id)));

        let big = "x".repeat(200_000);
        let line = format!(r#"{{"cmd":"insert","collection":"u","doc":{{"a":"{}"}}}}"#, big);
        assert!(client.ask(&line).contains(r#""ok":true"#));
        let reply = client.ask(FIND);
        assert!(reply.len() > 200_000 && reply.contains(&big), "{}", reply.len());
    }

    #[test]
    fn certificates_and_keys_load_from_pem_files() {
        let id = identity(&["localhost"]);
        let dir = std::path::PathBuf::from(format!("target/ferrite_tls_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert, &id.cert_pem).unwrap();
        std::fs::write(&key, &id.key_pem).unwrap();

        let config = tls::load(&cert, &key).unwrap();
        let addr = start_tls(config, Limits::default(), None);
        let mut client = TlsClient::connect(addr, &client_config(Some(&id)));
        assert!(client.ask(FIND).contains(r#""ok":true"#));

        // each way it can go wrong is an error with the file named
        let missing = dir.join("nope.pem");
        assert!(tls::load(&missing, &key).unwrap_err().contains("nope.pem"));
        assert!(tls::load(&cert, &missing).unwrap_err().contains("nope.pem"));
        assert!(tls::load(&key, &key).is_err(), "a key is not a certificate");
        assert!(tls::load(&cert, &cert).is_err(), "a certificate is not a key");

        let empty = dir.join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        assert!(tls::load(&empty, &key).unwrap_err().contains("no certificate"));

        let other = identity(&["localhost"]);
        let other_key = dir.join("other_key.pem");
        std::fs::write(&other_key, &other.key_pem).unwrap();
        assert!(tls::load(&cert, &other_key).is_err(), "the key of another certificate");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    // ---- slow clients, and what is sent that is not the protocol

    // Sends `bytes` one at a time with `gap` between, until the server has closed the
    // connection or `give_up` has passed. Returns how long the server let it go on.
    fn drip(
        addr: std::net::SocketAddr,
        bytes: &[u8],
        gap: std::time::Duration,
        give_up: std::time::Duration
    ) -> std::time::Duration {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(std::time::Duration::from_millis(1))).unwrap();
        let start = std::time::Instant::now();

        let mut i = 0;
        while start.elapsed() < give_up {
            let byte = bytes[i % bytes.len()];
            i += 1;
            if stream.write_all(&[byte]).is_err() {
                break;
            }
            // a read that says 0 is a server that has closed, and one that times out is not
            let mut buf = [0u8; 1024];
            match stream.read(&mut buf) {
                Ok(0) => {
                    break;
                }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => {
                    break;
                }
            }
            thread::sleep(gap);
        }
        start.elapsed()
    }

    const GAP: std::time::Duration = std::time::Duration::from_millis(100);

    #[test]
    fn a_request_sent_a_byte_at_a_time_runs_out_of_time_even_though_bytes_keep_coming() {
        let limits = Limits {
            idle_timeout: std::time::Duration::from_millis(600),
            ..Limits::default()
        };
        let addr = start_limited(limits);
        // never a newline, so it is never a whole request
        let lasted = drip(addr, b"{ ", GAP, std::time::Duration::from_secs(5));
        assert!(lasted >= std::time::Duration::from_millis(400), "{:?}", lasted);
        assert!(lasted < std::time::Duration::from_millis(2500), "{:?}", lasted);
    }

    #[test]
    fn blank_lines_do_not_keep_a_connection_alive() {
        let limits = Limits {
            idle_timeout: std::time::Duration::from_millis(600),
            ..Limits::default()
        };
        let addr = start_limited(limits);
        let lasted = drip(addr, b"\n", GAP, std::time::Duration::from_secs(5));
        assert!(lasted < std::time::Duration::from_millis(2500), "{:?}", lasted);
    }

    #[test]
    fn a_connection_that_never_logs_in_is_cut_off_however_many_lines_it_sends() {
        let limits = Limits {
            login_timeout: std::time::Duration::from_millis(600),
            idle_timeout: std::time::Duration::from_secs(30),
            ..Limits::default()
        };
        let addr = start_locked(limits);
        // blank lines, and then lines that are refused one by one
        for line in [&b"\n"[..], &b"{\"cmd\":\"count\",\"collection\":\"c\"}\n"[..]] {
            let lasted = drip(addr, line, GAP, std::time::Duration::from_secs(8));
            assert!(lasted < std::time::Duration::from_millis(3000), "{:?}", lasted);
        }
    }

    #[test]
    fn a_login_sent_a_byte_at_a_time_is_cut_off_too() {
        let limits = Limits {
            login_timeout: std::time::Duration::from_millis(600),
            idle_timeout: std::time::Duration::from_secs(30),
            ..Limits::default()
        };
        let addr = start_locked(limits);
        let lasted = drip(
            addr,
            b"{\"cmd\":\"auth\",\"token\":\"",
            GAP,
            std::time::Duration::from_secs(8)
        );
        assert!(lasted < std::time::Duration::from_millis(3000), "{:?}", lasted);
    }

    #[test]
    fn a_connection_being_closed_is_not_held_for_long_by_a_client_that_keeps_sending() {
        let limits = Limits { max_line: 100, ..Limits::default() };
        let addr = start_limited(limits);
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.write_all(&[b'x'; 150]).unwrap();

        // it gets its answer, and then goes on sending a byte every so often
        let start = std::time::Instant::now();
        stream.set_read_timeout(Some(std::time::Duration::from_millis(1))).unwrap();
        loop {
            if
                stream.write_all(b"x").is_err() ||
                start.elapsed() > std::time::Duration::from_secs(10)
            {
                break;
            }
            let mut buf = [0u8; 4096];
            if let Ok(0) = stream.read(&mut buf) {
                break;
            }
            thread::sleep(GAP);
        }
        // HANG_UP_TIME is 2 s
        assert!(start.elapsed() < std::time::Duration::from_secs(5), "{:?}", start.elapsed());
    }

    #[test]
    fn a_tls_handshake_that_is_sent_a_byte_at_a_time_is_cut_off() {
        let id = identity(&["localhost"]);
        let limits = Limits {
            idle_timeout: std::time::Duration::from_millis(600),
            ..Limits::default()
        };
        let addr = start_tls(server_config(&id), limits, None);
        // the start of a TLS record, which then never gets finished
        let lasted = drip(
            addr,
            &[0x16, 0x03, 0x01, 0x04, 0x00, 0x01],
            GAP,
            std::time::Duration::from_secs(8)
        );
        assert!(lasted < std::time::Duration::from_millis(3000), "{:?}", lasted);

        // and the server is fine
        let mut good = TlsClient::connect(addr, &client_config(Some(&id)));
        assert!(good.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn http_sent_to_the_port_is_closed_at_the_first_line_and_none_of_it_is_run() {
        let addr = start();
        let insert = r#"{"cmd":"insert","collection":"web","doc":{"from":"a web page"}}"#;
        let attempts = [
            format!(
                "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}\n",
                insert.len() + 1,
                insert
            ),
            format!("GET /?{} HTTP/1.1\r\n\r\n{}\n", "x", insert),
            format!("[]\n{}\n", insert),
            format!("hello\n{}\n", insert),
        ];
        for attempt in attempts {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(attempt.as_bytes()).unwrap();
            let mut reader = BufReader::new(stream);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert!(first.contains(r#""code":"bad_request""#), "{}", first);
            assert!(first.contains("not the ferrite protocol"), "{}", first);
            // and then nothing more: closed, no answers to the other lines
            let mut rest = String::new();
            let _ = reader.read_to_string(&mut rest);
            assert!(!rest.contains(r#""ok":true"#), "{}", rest);
        }

        let mut client = Client::connect(addr);
        let reply = client.ask(r#"{"cmd":"count","collection":"web"}"#);
        assert!(reply.contains(r#""count":0"#), "{}", reply);
    }

    #[test]
    fn blank_lines_before_the_first_request_are_fine() {
        let addr = start();
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(format!("\n\r\n  \n{}\n", FIND).as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
    }

    #[test]
    fn the_first_line_rule_holds_before_a_login_too() {
        let addr = start_locked(Limits::default());
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        assert!(reply.contains("not the ferrite protocol"), "{}", reply);
    }

    #[test]
    fn what_is_not_text_gets_an_answer_and_does_not_end_the_connection() {
        let addr = start();
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut answer = |bytes: &[u8]| {
            stream.write_all(bytes).unwrap();
            let mut reply = String::new();
            let _ = reader.read_line(&mut reply);
            reply
        };

        assert!(answer(format!("{}\n", FIND).as_bytes()).contains(r#""ok":true"#));
        let reply = answer(b"\xff\xfe\xfd\n");
        assert!(
            reply.contains(r#""code":"bad_request""#) && reply.contains("not text"),
            "{}",
            reply
        );
        // not "request too long" for a line that is cut in the middle of a character either
        let mut cut = format!("{{\"a\":\"{}", "a".repeat(100)).into_bytes();
        cut.extend_from_slice(&[0xc3, 0xa9]);
        cut.extend_from_slice(b"\"}\n");
        let reply = answer(&cut);
        assert!(reply.contains(r#""code":"#), "{}", reply);
        assert!(answer(format!("{}\n", FIND).as_bytes()).contains(r#""ok":true"#));
    }

    #[test]
    fn a_character_cut_by_the_line_limit_is_a_line_that_is_too_long() {
        let limits = Limits { max_line: 100, ..Limits::default() };
        let addr = start_limited(limits);
        let mut client = Client::connect(addr);
        // 99 bytes and then a two byte character, so the limit falls in the middle of it
        let line = format!("{}é{}", "a".repeat(99), "b".repeat(50));
        let reply = client.ask(&line);
        assert!(reply.contains("request too long"), "{}", reply);
    }

    #[test]
    fn what_is_not_text_before_a_login_is_the_same_as_anything_else() {
        let addr = start_locked(Limits::default());
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(format!("{}\n", FIND).as_bytes()).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut reply = String::new();
        reader.read_line(&mut reply).unwrap();
        assert!(reply.contains("authentication required"));

        stream.write_all(b"\xff\xfe\n").unwrap();
        let mut reply = String::new();
        reader.read_line(&mut reply).unwrap();
        assert!(reply.contains("authentication required"), "{}", reply);
    }

    #[test]
    fn a_panic_in_one_request_does_not_take_every_later_request_with_it() {
        let db = Arc::new(RwLock::new(Database::new()));

        // a thread that panics while it holds the write lock poisons it
        let poisoner = Arc::clone(&db);
        let result = thread
            ::spawn(move || {
                let _guard = poisoner.write().unwrap();
                panic!("a bug somewhere");
            })
            .join();
        assert!(result.is_err());
        assert!(db.is_poisoned());

        let reply = respond(&db, None, false, r#"{"cmd":"insert","collection":"c","doc":{"a":1}}"#);
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
        let reply = respond(&db, None, false, r#"{"cmd":"count","collection":"c"}"#);
        assert!(reply.contains(r#""count":1"#), "{}", reply);
    }

    #[test]
    fn the_durability_state_survives_a_thread_that_panicked_holding_it() {
        use crate::storage::log::SyncPolicy;

        let path = temp_path("poisoned_state");
        let db = Database::open(&path, SyncPolicy::Group).unwrap();
        let durable = db.durable().unwrap();
        let db = Arc::new(RwLock::new(db));

        let poisoner = durable.clone();
        let _ = thread::spawn(move || poisoner.poison_for_test()).join();

        let reply = respond(
            &db,
            Some(&durable),
            false,
            r#"{"cmd":"insert","collection":"c","doc":{"a":1}}"#
        );
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
        drop(db);
        std::fs::remove_file(&path).unwrap();
    }
}
