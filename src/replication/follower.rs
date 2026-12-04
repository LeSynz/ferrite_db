use std::collections::HashMap;
use std::io::{ self, BufRead, BufReader, Read, Write };
use std::net::{ TcpStream, ToSocketAddrs };
use std::sync::{ Arc, RwLock };
use std::thread;
use std::time::{ Duration, Instant };

use rustls::pki_types::ServerName;
use rustls::{ ClientConfig, ClientConnection, StreamOwned };

use super::{ Frame, Status, read_frame };
use crate::document::document::Document;
use crate::document::json::{ document_to_json, from_json };
use crate::document::value::Value;
use crate::engine::databases::{ Databases, USERS_LOG_NAME };
use crate::server::exclusive;
use crate::storage::log;
use crate::users::scram;
use crate::users::store::UserStore;

// the leader beats every second, so this long without a byte means it is gone
const SILENCE: Duration = Duration::from_secs(10);

const CONNECT: Duration = Duration::from_secs(5);

const FIRST_RETRY: Duration = Duration::from_secs(1);

const LAST_RETRY: Duration = Duration::from_secs(30);

// how often a follower that is behind says so
const REPORT: Duration = Duration::from_secs(10);

pub struct Config {
    // host:port
    pub leader: String,
    pub token: Option<String>,
    pub login: Option<(String, String)>,
    pub tls: Option<Arc<ClientConfig>>,
}

trait Wire: Read + Write {}

impl<T: Read + Write> Wire for T {}

type Conn = BufReader<Box<dyn Wire>>;

pub fn spawn(
    config: Config,
    databases: Arc<Databases>,
    users: Arc<RwLock<UserStore>>,
    status: Arc<Status>
) {
    thread::spawn(move || run(&config, &databases, &users, &status));
}

// Keeps a session to the leader going for good, waiting longer after each failure
fn run(config: &Config, databases: &Databases, users: &RwLock<UserStore>, status: &Status) {
    let mut wait = FIRST_RETRY;
    loop {
        let mut received = false;
        let result = session(config, databases, users, status, &mut received);
        status.connected(false);
        if received {
            wait = FIRST_RETRY;
        }
        if let Err(e) = result {
            eprintln!("lost the leader {}: {}, trying again in {} s", config.leader, e, wait.as_secs());
        }
        thread::sleep(wait);
        wait = (wait * 2).min(LAST_RETRY);
    }
}

fn other(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn connect(config: &Config) -> io::Result<Box<dyn Wire>> {
    let addr = config.leader
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| other("the address has no host"))?;
    let tcp = TcpStream::connect_timeout(&addr, CONNECT)?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(SILENCE))?;
    tcp.set_write_timeout(Some(CONNECT))?;
    let Some(tls) = &config.tls else {
        return Ok(Box::new(tcp));
    };
    let host = config.leader.rsplit_once(':').map_or(config.leader.as_str(), |(host, _)| host);
    let name = ServerName::try_from(host.trim_matches(['[', ']']).to_string()).map_err(other_error)?;
    let conn = ClientConnection::new(Arc::clone(tls), name).map_err(other_error)?;
    Ok(Box::new(StreamOwned::new(conn, tcp)))
}

fn other_error(e: impl std::fmt::Display) -> io::Error {
    other(e.to_string())
}

// one request and its reply, which is an error if the leader says so
fn ask(conn: &mut Conn, pairs: Vec<(&str, Value)>) -> io::Result<Document> {
    let line = document_to_json(&Document::from_pairs(pairs));
    conn.get_mut().write_all(format!("{}\n", line).as_bytes())?;
    conn.get_mut().flush()?;
    let mut reply = String::new();
    if conn.read_line(&mut reply)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let Ok(Value::Document(reply)) = from_json(&reply) else {
        return Err(other("the leader's answer is not a document"));
    };
    if let Some(Value::Bool(true)) = reply.fields.get("ok") {
        return Ok(reply);
    }
    match reply.fields.get("error") {
        Some(Value::String(message)) => Err(other(format!("the leader refused: {}", message))),
        _ => Err(other("the leader refused")),
    }
}

fn text(text: &str) -> Value {
    Value::String(text.to_string())
}

fn payload(reply: &Document) -> io::Result<String> {
    match reply.fields.get("payload") {
        Some(Value::String(payload)) => Ok(payload.clone()),
        _ => Err(other("the leader's login answer has no payload")),
    }
}

fn login(conn: &mut Conn, config: &Config) -> io::Result<()> {
    if let Some(token) = &config.token {
        ask(conn, vec![("cmd", text("auth")), ("token", text(token))])?;
    }
    if let Some((user, password)) = &config.login {
        let first = scram::client_first(user).map_err(other_error)?;
        let reply = ask(conn, vec![("cmd", text("scramStart")), ("payload", text(&first))])?;
        let (last, signature) = scram::client_final(password, &first, &payload(&reply)?);
        let reply = ask(conn, vec![("cmd", text("scramFinish")), ("payload", text(&last))])?;
        if payload(&reply)? != signature {
            return Err(other("the leader did not prove it has the keys of the user"));
        }
    }
    Ok(())
}

// what this server has of each log, so the leader can go on from there
fn offers(databases: &Databases) -> Document {
    let mut logs = Document::new();
    let mut names = databases.names();
    names.push(USERS_LOG_NAME.to_string());
    for name in names {
        let Some(path) = databases.log_path(&name) else {
            continue;
        };
        if let Ok((len, crc)) = log::position(&path) {
            let at = Document::from_pairs(
                vec![("pos", Value::Int(len as i64)), ("crc", Value::Int(crc as i64))]
            );
            logs.fields.insert(name.as_str(), Value::Document(at));
        }
    }
    logs
}

fn session(
    config: &Config,
    databases: &Databases,
    users: &RwLock<UserStore>,
    status: &Status,
    received: &mut bool
) -> io::Result<()> {
    let mut conn: Conn = BufReader::new(connect(config)?);
    login(&mut conn, config)?;
    let logs = Value::Document(offers(databases));
    ask(&mut conn, vec![("cmd", text("replicate")), ("logs", logs)])?;
    println!("following {}", config.leader);
    status.connected(true);

    let started = Instant::now();
    let mut behind: HashMap<String, u64> = HashMap::new();
    let mut said = Instant::now();
    let mut caught_up = false;
    loop {
        let frame = read_frame(&mut conn)?;
        *received = true;
        let beat = matches!(frame, Frame::Beat);
        match frame {
            Frame::Records { name, start, end, bytes } => {
                let at = start + (bytes.len() as u64);
                if let Err(e) = append(databases, users, &name, start, &bytes) {
                    start_over(databases, users, &name);
                    return Err(other(format!("cannot apply the log of {}: {}, it starts again", name, e)));
                }
                behind.insert(name, end.saturating_sub(at));
            }
            Frame::Beat => {
                behind.values_mut().for_each(|left| *left = 0);
            }
            Frame::Names(names) => {
                for name in databases.names() {
                    if !names.contains(&name) {
                        println!("dropped {}: the leader does not have it", name);
                        databases.drop_database(&name).map_err(other_error)?;
                    }
                }
                caught_up = false;
            }
            Frame::Reset(name) => {
                println!("{}: starting again from the leader's log", name);
                reset(databases, users, &name).map_err(other_error)?;
                behind.remove(&name);
            }
            Frame::Drop(name) => {
                databases.drop_database(&name).map_err(other_error)?;
                behind.remove(&name);
            }
        }

        let left: u64 = behind.values().sum();
        status.lagging(left);
        if left == 0 && !caught_up && (beat || !behind.is_empty()) {
            caught_up = true;
            println!(
                "caught up with {}: {} logs, {} ms",
                config.leader,
                databases.names().len() + 1,
                started.elapsed().as_millis()
            );
        } else if left > 0 && said.elapsed() >= REPORT {
            said = Instant::now();
            caught_up = false;
            println!("behind {}: {} bytes to go", config.leader, left);
        }
    }
}

// the records go to memory and then to the log, and only if the log is where the leader says they start
fn append(
    databases: &Databases,
    users: &RwLock<UserStore>,
    name: &str,
    start: u64,
    bytes: &[u8]
) -> Result<(), String> {
    let wrong = || String::from("they do not start where this log ends");
    if name == USERS_LOG_NAME {
        let mut users = exclusive(users);
        let end = users.mark().map(|mark| mark.read().1);
        if end != Some(start) {
            return Err(wrong());
        }
        return users.apply_raw(bytes).map_err(|e| e.to_string());
    }
    let handle = databases.get(name).ok_or_else(|| String::from("there is no such database"))?;
    let mut db = exclusive(&handle.db);
    let end = db.mark().map(|mark| mark.read().1);
    if end != Some(start) {
        return Err(wrong());
    }
    db.apply_raw(bytes).map_err(|e| e.to_string())
}

fn reset(
    databases: &Databases,
    users: &RwLock<UserStore>,
    name: &str
) -> Result<(), crate::error::Error> {
    if name == USERS_LOG_NAME {
        return exclusive(users).reset();
    }
    databases.drop_database(name)?;
    databases.get_or_create(name).map(|_| ())
}

// a log that can't take what the leader sent is dropped, so the next session fetches it whole
fn start_over(databases: &Databases, users: &RwLock<UserStore>, name: &str) {
    if let Err(e) = reset(databases, users, name) {
        eprintln!("cannot start the log of {} again: {}", name, e);
    }
}
