use std::io::{ self, BufRead, BufReader, ErrorKind, Read, Write };
use std::collections::HashMap;
use std::net::{ IpAddr, Ipv6Addr, Shutdown, TcpListener, TcpStream };
use std::sync::atomic::{ AtomicU64, AtomicUsize, Ordering };
use std::sync::{ Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard };
use std::thread;
use std::time::{ Duration, Instant };

use rustls::{ ServerConnection, StreamOwned };

use crate::engine::database::Database;
use crate::engine::databases::{ self, Databases, Handle };
use crate::error::{ Error, Throttle };
use crate::query::aggregate;
use crate::document::document::Document;
use crate::document::json::document_to_json;
use crate::protocol::request::{
    Call,
    MAX_REPLY,
    Request,
    authenticated,
    database_list,
    dropped_database,
    error,
    read,
    read_users,
    scram_reply,
    selected_database,
    too_big,
    unconfirmed,
    written_reply,
    write_exclusive,
    write_shared,
    write_users,
};
use crate::protocol::wire::{ self, MAGIC };
use crate::replication::Status;
use crate::users::{ Access, Role };
use crate::users::scram::{ self, Exchange };
use crate::users::store::UserStore;

use tls::Tls;

mod changes;
mod replicate;
mod transaction;
pub mod auth;
pub mod tls;

#[derive(Clone, Copy)]
pub struct Limits {
    // longest request in bytes, newline included
    pub max_line: usize,
    pub max_connections: usize,
    pub max_per_address: usize,
    // a client that sends or reads nothing for this long is dropped
    pub idle_timeout: Duration,
    pub login_timeout: Duration,
    pub max_failed_logins: usize,
    pub lockout: Duration,
    pub txn_idle: Duration,
    pub max_txn_ops: usize,
    pub max_txn_bytes: usize,
    // a transaction copies each collection it uses
    pub max_txn_docs: usize,
    // and all the copies of one transaction together, and how many collections it can use
    pub max_txn_total_docs: usize,
    pub max_txn_collections: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_line: 16 << 20,
            max_connections: 1000,
            max_per_address: 100,
            idle_timeout: Duration::from_secs(60),
            login_timeout: Duration::from_secs(10),
            max_failed_logins: 5,
            lockout: Duration::from_secs(60),
            txn_idle: Duration::from_secs(30),
            max_txn_ops: 10_000,
            max_txn_bytes: 64 << 20,
            max_txn_docs: 1_000_000,
            max_txn_total_docs: 2_000_000,
            max_txn_collections: 100,
        }
    }
}

const KEEP_BUFFER: usize = 64 << 10;

// a login is a short line, so a client that has not logged in gets less room
const LOGIN_LINE: usize = 4096;

// slows down guessing, each wrong guess also costs the client its connection
const WRONG_TOKEN_DELAY: Duration = Duration::from_millis(300);

const HANG_UP_TIME: Duration = Duration::from_secs(2);

static ACCEPT_LOG: Throttle = Throttle::new();
static SPAWN_LOG: Throttle = Throttle::new();
static CONNECTION_LOG: Throttle = Throttle::new();

// socket timeouts restart with every byte, so this keeps one deadline and passes what is left
struct Timed {
    stream: TcpStream,
    deadline: Instant,
    read_armed: Duration,
    write_armed: Duration,
}

// setting a socket timeout is a system call, so only set it again after it has moved an eighth
fn drifted(armed: Duration, left: Duration) -> bool {
    armed.abs_diff(left) > armed / 8
}

impl Timed {
    fn new(stream: TcpStream, deadline: Instant) -> Timed {
        Timed { stream, deadline, read_armed: Duration::ZERO, write_armed: Duration::ZERO }
    }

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
        let left = self.left()?;
        if drifted(self.read_armed, left) {
            self.stream.set_read_timeout(Some(left))?;
            self.read_armed = left;
        }
        self.stream.read(buf)
    }
}

impl Write for Timed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.left()?;
        if drifted(self.write_armed, left) {
            self.stream.set_write_timeout(Some(left))?;
            self.write_armed = left;
        }
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

trait Connection: Read + Write {
    fn set_deadline(&mut self, deadline: Instant);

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

// a host has a whole /64, so the limit is on the prefix
fn address_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from(u128::from(ip) & (u128::MAX << 64))),
        ip => ip,
    }
}

#[cfg(test)]
pub fn serve_with(
    listener: TcpListener,
    databases: Arc<Databases>,
    users: UserStore,
    limits: Limits,
    token: Option<String>,
    tls: Option<Arc<Tls>>
) {
    let users = Arc::new(RwLock::new(users));
    serve(listener, databases, users, limits, token, tls, Arc::new(Status::leader()));
}

pub fn serve(
    listener: TcpListener,
    databases: Arc<Databases>,
    users: Arc<RwLock<UserStore>>,
    limits: Limits,
    token: Option<String>,
    tls: Option<Arc<Tls>>,
    status: Arc<Status>
) {
    let token: Option<Arc<str>> = token.map(Arc::from);
    let active = Arc::new(AtomicUsize::new(0));
    let per_address: Arc<Mutex<HashMap<IpAddr, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let failures = Arc::new(Failures::new(limits.max_failed_logins, limits.lockout));

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                // running out of file descriptors fails every accept at once, so wait instead of spinning
                if ACCEPT_LOG.ready() {
                    eprintln!("accept failed: {}", e);
                }
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };

        let Ok(peer) = stream.peer_addr() else {
            continue;
        };
        // an IPv4 client on a dual-stack socket shows up as ::ffff:a.b.c.d
        let ip = address_key(peer.ip().to_canonical());

        if active.fetch_add(1, Ordering::AcqRel) >= limits.max_connections {
            active.fetch_sub(1, Ordering::AcqRel);
            turn_away(stream, tls.is_some(), "too many connections");
            continue;
        }
        let taken = {
            let mut counts = per_address.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let count = counts.entry(ip).or_insert(0);
            if *count >= limits.max_per_address {
                false
            } else {
                *count += 1;
                true
            }
        };
        if !taken {
            active.fetch_sub(1, Ordering::AcqRel);
            turn_away(stream, tls.is_some(), "too many connections from this address");
            continue;
        }

        let slot = Slot { active: Arc::clone(&active), per_address: Arc::clone(&per_address), ip };
        let databases = Arc::clone(&databases);
        let users = Arc::clone(&users);
        let token = token.clone();
        let tls = tls.clone();
        let failures = Arc::clone(&failures);
        let status = Arc::clone(&status);
        let spawned = thread::Builder::new().spawn(move || {
            let _slot = slot;
            let context = Context {
                databases: &databases,
                users: &users,
                limits,
                token: token.as_deref(),
                failures: &failures,
                ip,
                status: &status,
            };
            if let Err(e) = run(stream, tls, &context) {
                if !ordinary(&e) && CONNECTION_LOG.ready() {
                    eprintln!("connection from {} closed: {}", ip, e);
                }
            }
        });
        if let Err(e) = spawned {
            if SPAWN_LOG.ready() {
                eprintln!("cannot start a thread for the connection: {}", e);
            }
        }
    }
}

fn timed_out(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

fn ordinary(e: &io::Error) -> bool {
    let inner = e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>());
    if matches!(inner, Some(rustls::Error::InvalidMessage(_))) {
        return true;
    }
    matches!(
        e.kind(),
        ErrorKind::WouldBlock |
            ErrorKind::TimedOut |
            ErrorKind::UnexpectedEof |
            ErrorKind::ConnectionReset |
            ErrorKind::BrokenPipe
    )
}

// a client that is waiting to start TLS can't read a plain answer
fn turn_away(mut stream: TcpStream, tls: bool, message: &str) {
    if !tls {
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let _ = send(&mut stream, &render(Format::Json, &error(&Error::limit(message))));
    }
}

// counts a connection until its thread ends, however it ends
struct Slot {
    active: Arc<AtomicUsize>,
    per_address: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
        let mut counts = self.per_address.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = counts.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

struct Failures {
    max: usize,
    period: Duration,
    seen: Mutex<HashMap<IpAddr, (usize, Instant)>>,
}

impl Failures {
    fn new(max: usize, period: Duration) -> Failures {
        Failures { max, period, seen: Mutex::new(HashMap::new()) }
    }

    fn locked(&self, ip: IpAddr) -> bool {
        let seen = self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match seen.get(&ip) {
            Some((count, last)) => *count >= self.max && last.elapsed() < self.period,
            None => false,
        }
    }

    fn failed(&self, ip: IpAddr) {
        let mut seen = self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        let entry = seen.entry(ip).or_insert((0, now));
        if entry.1.elapsed() >= self.period {
            entry.0 = 0;
        }
        entry.0 += 1;
        entry.1 = now;
        if seen.len() > 10_000 {
            let period = self.period;
            seen.retain(|_, (_, last)| { last.elapsed() < period });
        }
    }
}

struct Context<'a> {
    databases: &'a Databases,
    users: &'a RwLock<UserStore>,
    limits: Limits,
    token: Option<&'a str>,
    failures: &'a Failures,
    ip: IpAddr,
    status: &'a Arc<Status>,
}

struct Watch {
    generation: Arc<AtomicU64>,
    seen: u64,
}

impl Watch {
    fn new(generation: Arc<AtomicU64>) -> Watch {
        let seen = generation.load(Ordering::Relaxed);
        Watch { generation, seen }
    }

    fn changed(&mut self) -> bool {
        let now = self.generation.load(Ordering::Relaxed);
        let changed = now != self.seen;
        self.seen = now;
        changed
    }
}

fn run(stream: TcpStream, tls: Option<Arc<Tls>>, context: &Context) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let (required, watch) = {
        let users = shared(context.users);
        (context.token.is_some() || users.auth_required(), Watch::new(users.user_generation()))
    };
    // handle moves the deadline on, this is for the TLS handshake and the first request
    let first = if required { context.limits.login_timeout } else { context.limits.idle_timeout };
    let stream = Timed::new(stream, Instant::now() + first);

    match tls {
        Some(tls) => {
            let conn = ServerConnection::new(tls.current()).map_err(io::Error::other)?;
            handle(StreamOwned::new(conn, stream), context, required, watch)
        }
        None => handle(stream, context, required, watch),
    }
}

#[derive(Clone, Copy)]
enum Format {
    Json,
    Binary,
}

fn handle<S: Connection>(
    stream: S,
    context: &Context,
    mut required: bool,
    mut watch: Watch
) -> io::Result<()> {
    let limits = context.limits;
    let mut access = if required { None } else { Some(Access::root()) };
    let mut user: Option<(String, [u8; 32])> = None;
    let mut selected: Option<String> = None;
    let mut pending: Option<(Exchange, u64)> = None;
    let mut login_by = Instant::now() + limits.login_timeout;
    // when the request being waited for has to be all there, moved only by one that was answered
    let mut deadline =
        Instant::now() +
        (if access.is_some() { limits.idle_timeout } else { limits.login_timeout });
    let mut spoke = false;
    let mut format = Format::Json;
    let mut following = None;
    let mut open: Option<transaction::Open> = None;
    let mut replicate = None;

    let mut reader = BufReader::new(stream);
    let mut line: Vec<u8> = Vec::new();

    loop {
        let logged_in = access.is_some();
        let by = if logged_in { deadline } else { deadline.min(login_by) };
        reader.get_mut().set_deadline(by);
        let max_line = if logged_in { limits.max_line } else { LOGIN_LINE.min(limits.max_line) };

        // the first byte says what the connection speaks. 0xFE is not UTF-8, so it can't start a JSON request
        if !spoke && reader.fill_buf()?.first() == Some(&MAGIC[0]) {
            let mut magic = [0u8; 4];
            reader.read_exact(&mut magic)?;
            if magic != MAGIC {
                let refusal = error(&Error::bad_request("that is not the ferrite protocol"));
                reply(&mut reader, Format::Json, &refusal, limits.idle_timeout)?;
                return hang_up(&mut reader);
            }
            format = Format::Binary;
            spoke = true;
        }

        if let Some(waiting) = &open {
            let idle_by = waiting.last() + limits.txn_idle;
            reader.get_mut().set_deadline(by.min(idle_by));
            match reader.fill_buf() {
                Ok(_) => reader.get_mut().set_deadline(by),
                Err(e) if idle_by <= by && timed_out(&e) => {
                    reply(&mut reader, format, &transaction::idle(), limits.idle_timeout)?;
                    return hang_up(&mut reader);
                }
                Err(e) => {
                    return Err(e);
                }
            }
        }

        line.clear();
        let request = match format {
            Format::Json => {
                // reading one byte past the limit shows a line is too long without reading all of it
                let read = (&mut reader).take((max_line as u64) + 1).read_until(b'\n', &mut line)?;
                if read == 0 {
                    return Ok(());
                }
                if line.len() > max_line {
                    let refusal = error(&Error::limit("request too long"));
                    reply(&mut reader, format, &refusal, limits.idle_timeout)?;
                    return hang_up(&mut reader);
                }

                // None if it is not text, which is still answered
                let text = std::str::from_utf8(&line).ok().map(str::trim);
                if text == Some("") {
                    continue;
                }

                // a web page can make a browser send HTTP here, so hang up at the first line that is not ours
                if !spoke {
                    spoke = true;
                    if !text.is_some_and(|text| text.starts_with('{')) {
                        let refusal = error(
                            &Error::bad_request("that is not the ferrite protocol")
                        );
                        reply(&mut reader, format, &refusal, limits.idle_timeout)?;
                        return hang_up(&mut reader);
                    }
                }

                match text {
                    Some(text) => Call::parse(text),
                    None => Err(Error::bad_request("the request is not text")),
                }
            }
            Format::Binary => {
                let mut len = [0u8; 4];
                reader.read_exact(&mut len)?;
                let len = u32::from_le_bytes(len) as usize;
                if len > max_line {
                    let refusal = error(&Error::limit("request too long"));
                    reply(&mut reader, format, &refusal, limits.idle_timeout)?;
                    return hang_up(&mut reader);
                }
                // read as it comes, so a length that lies doesn't get a buffer of that size
                let read = (&mut reader).take(len as u64).read_to_end(&mut line)?;
                if read != len {
                    return Err(io::Error::from(ErrorKind::UnexpectedEof));
                }
                wire::decode(&line).and_then(Call::from_document)
            }
        };

        if let Some(current) = &access {
            if watch.changed() {
                match &user {
                    Some((name, key)) => {
                        let same = shared(context.users)
                            .user(name)
                            .is_some_and(|now| {
                                now.stored_key == *key && Access::new(&now.grants) == *current
                            });
                        if !same {
                            let refusal = error(
                                &Error::unauthorized(
                                    "your user was changed or dropped, log in again"
                                )
                            );
                            reply(&mut reader, format, &refusal, limits.idle_timeout)?;
                            return hang_up(&mut reader);
                        }
                    }
                    None if !required => {
                        required = true;
                        access = None;
                        login_by = Instant::now() + limits.login_timeout;
                    }
                    None => {}
                }
            }
        }

        let response = match &access {
            None => {
                let trying = matches!(
                    &request,
                    Ok(Call { request: Request::Auth { .. } | Request::ScramStart { .. }, .. })
                );
                if trying && context.failures.locked(context.ip) {
                    let refusal = error(
                        &Error::limit("too many failed logins from this address, try again later")
                    );
                    reply(&mut reader, format, &refusal, limits.idle_timeout)?;
                    return hang_up(&mut reader);
                }
                match login(request, context, &watch, &mut pending) {
                    Login::Accepted { access: allowed, response, user: who } => {
                        access = Some(allowed);
                        if let Some((name, key, seen)) = who {
                            user = Some((name, key));
                            watch.seen = seen;
                        }
                        response
                    }
                    Login::Next(response) => response,
                    Login::Wrong => {
                        context.failures.failed(context.ip);
                        thread::sleep(WRONG_TOKEN_DELAY);
                        let refusal = error(&Error::unauthorized("authentication failed"));
                        reply(&mut reader, format, &refusal, limits.idle_timeout)?;
                        return hang_up(&mut reader);
                    }
                    Login::Required => error(&Error::unauthorized("authentication required")),
                }
            }
            Some(access) => {
                let size = line.len();
                respond(
                    context,
                    &mut selected,
                    &mut following,
                    &mut replicate,
                    &mut open,
                    required,
                    access,
                    request,
                    size
                )
            }
        };
        reply(&mut reader, format, &response, limits.idle_timeout)?;
        if let Some(open) = &mut open {
            open.touch();
        }

        if let Some(current) = &access {
            let lapsed = || {
                if !watch.changed() {
                    return false;
                }
                match &user {
                    Some((name, key)) =>
                        !shared(context.users)
                            .user(name)
                            .is_some_and(|now| {
                                now.stored_key == *key && Access::new(&now.grants) == *current
                            }),
                    None => !required && shared(context.users).auth_required(),
                }
            };
            // a watch is not held to the idle timeout, only its writes are
            if let Some(following) = following.take() {
                return changes::follow(&mut reader, format, following, limits.idle_timeout, lapsed);
            }
            if let Some(offers) = replicate.take() {
                return replicate::stream(&mut reader, context, offers, lapsed);
            }
        }

        deadline = Instant::now() + limits.idle_timeout;
        if line.capacity() > KEEP_BUFFER {
            line = Vec::new();
        }
    }
}

fn reply<S: Connection>(
    reader: &mut BufReader<S>,
    format: Format,
    response: &Document,
    wait: Duration
) -> io::Result<()> {
    reader.get_mut().set_deadline(Instant::now() + wait);
    send(reader.get_mut(), &render(format, response))
}

// a reply over MAX_REPLY is an error instead, found out here since this is the first time its size is known
fn render(format: Format, response: &Document) -> Vec<u8> {
    let (bytes, overhead) = match format {
        Format::Json => {
            let mut bytes = document_to_json(response).into_bytes();
            bytes.push(b'\n');
            (bytes, 1)
        }
        Format::Binary => (wire::encode(response), 4),
    };
    if bytes.len() - overhead <= MAX_REPLY {
        return bytes;
    }
    drop(bytes);
    render(format, &too_big())
}

enum Login {
    Accepted {
        access: Access,
        response: Document,
        user: Option<(String, [u8; 32], u64)>,
    },
    Next(Document),
    Wrong,
    Required,
}

// anything that is not a login, even a line that is not JSON, gets the same answer, so nothing is learned before logging in
fn login(
    request: Result<Call, Error>,
    context: &Context,
    watch: &Watch,
    pending: &mut Option<(Exchange, u64)>
) -> Login {
    match request {
        Ok(Call { request: Request::Auth { token: given }, .. }) => {
            match context.token {
                Some(token) if auth::same(given.as_bytes(), token.as_bytes()) => {
                    Login::Accepted {
                        access: Access::root(),
                        response: authenticated(),
                        user: None,
                    }
                }
                _ => Login::Wrong,
            }
        }
        Ok(Call { request: Request::ScramStart { payload }, .. }) => {
            // before the lookup, so a change in between is still seen later
            let seen = watch.generation.load(Ordering::Relaxed);
            let find = |name: &str| { shared(context.users).user(name).cloned() };
            match scram::start(&payload, find) {
                Ok((exchange, first)) => {
                    *pending = Some((exchange, seen));
                    Login::Next(scram_reply(&first))
                }
                Err(_) => Login::Wrong,
            }
        }
        Ok(Call { request: Request::ScramFinish { payload }, .. }) => {
            match pending.take() {
                Some((exchange, seen)) => {
                    let name = exchange.name().to_string();
                    let key = exchange.stored_key();
                    match exchange.finish(&payload) {
                        Ok((grants, last)) => {
                            Login::Accepted {
                                access: Access::new(&grants),
                                response: scram_reply(&last),
                                user: Some((name, key, seen)),
                            }
                        }
                        Err(_) => Login::Wrong,
                    }
                }
                None => Login::Required,
            }
        }
        _ => Login::Required,
    }
}

// closing with unread data can make the OS reset the connection and lose the reply, so drain first
fn hang_up<S: Connection>(reader: &mut BufReader<S>) -> io::Result<()> {
    reader.get_mut().set_deadline(Instant::now() + HANG_UP_TIME);
    reader.get_mut().stop_sending()?;
    let _ = io::copy(&mut reader.take(1 << 20), &mut io::sink());
    Ok(())
}

// one write, so a reply is one TLS record and one packet, not two
fn send(stream: &mut impl Write, reply: &[u8]) -> io::Result<()> {
    stream.write_all(reply)?;
    stream.flush()
}

fn respond(
    context: &Context,
    selected: &mut Option<String>,
    following: &mut Option<changes::Following>,
    replicate: &mut Option<replicate::Offers>,
    transaction: &mut Option<transaction::Open>,
    auth_enabled: bool,
    access: &Access,
    call: Result<Call, Error>,
    size: usize
) -> Document {
    let call = match call {
        Ok(call) => call,
        Err(e) => {
            return error(&e);
        }
    };
    let Call { db, request } = call;
    let control = matches!(request, Request::Begin | Request::Commit | Request::Abort);
    if transaction.is_some() && !control && !request.in_transaction() {
        return error(
            &Error::bad_request("that can't be done in a transaction, commit or abort it first")
        );
    }
    match request {
        Request::Auth { .. } | Request::ScramStart { .. } | Request::ScramFinish { .. } => {
            if auth_enabled {
                error(&Error::bad_request("already logged in"))
            } else {
                error(&Error::bad_request("authentication is not enabled"))
            }
        }
        Request::Use => {
            let name = db.unwrap_or_default();
            if !access.has_access(&name) {
                return error(&refusal(access, &name, None, Role::Read));
            }
            match databases::check_name(&name) {
                Ok(()) => {
                    let reply = selected_database(&name);
                    *selected = Some(name);
                    reply
                }
                Err(e) => error(&e),
            }
        }
        Request::ListDatabases => {
            let mut names = context.databases.names();
            if !access.sees_all() {
                names.retain(|name| access.has_access(name));
            }
            database_list(names)
        }
        request if
            context.status.is_follower() &&
            (request.is_write() || matches!(request, Request::Begin))
        => {
            error(&Error::read_only("this server follows another one, send writes to the leader"))
        }
        request if request.at_server_level() => {
            if !access.is_server_admin() {
                return error(&Error::unauthorized("that needs admin on all databases"));
            }
            match request {
                Request::Users => {
                    return read_users(&shared(context.users));
                }
                Request::ReplicationStatus => {
                    return context.status.report(context.databases, context.users);
                }
                Request::Replicate { logs } => {
                    return replicate::begin(context, logs, replicate);
                }
                _ => {}
            }
            let keys = request.keys();
            write_users(&mut exclusive(context.users), request, keys)
        }
        request => {
            let Some(name) = db.as_deref().or(selected.as_deref()) else {
                return error(
                    &Error::bad_request("no database, send a db with the request or use one first")
                );
            };
            let named = request.collections();
            if control && !access.has_access(name) {
                return error(&refusal(access, name, None, Role::Read));
            }
            if !control && named.is_empty() && !access.allows(name, request.needs()) {
                return error(&refusal(access, name, None, request.needs()));
            }
            for (collection, needs) in named {
                if !access.allows_collection(name, collection, needs) {
                    return error(&refusal(access, name, Some(collection), needs));
                }
            }
            if let Some(output) = request.output() {
                let target = output.database().unwrap_or(name);
                if !access.allows_collection(target, output.collection(), Role::ReadWrite) {
                    return error(
                        &refusal(access, target, Some(output.collection()), Role::ReadWrite)
                    );
                }
            }
            if control || transaction.is_some() {
                let limits = &context.limits;
                return transaction::handle(
                    context.databases,
                    limits,
                    transaction,
                    name,
                    request,
                    size
                );
            }
            if matches!(request, Request::Watch { .. }) {
                return changes::begin(context.databases, name, request, following);
            }
            in_database(context.databases, name, request)
        }
    }
}

// without the name in it, which is the client's own text
fn refusal(access: &Access, db: &str, collection: Option<&str>, needs: Role) -> Error {
    let role = match collection {
        Some(collection) => access.role_on_collection(db, collection),
        None => access.role_on(db),
    };
    match role {
        Some(role) => {
            Error::unauthorized(
                format!(
                    "a user with the role {} there can't do that, it needs {}",
                    role.name(),
                    needs.name()
                )
            )
        }
        None if collection.is_some() => {
            Error::unauthorized("that user has no access to that collection")
        }
        None => Error::unauthorized("that user has no access to that database"),
    }
}

fn in_database(databases: &Databases, name: &str, request: Request) -> Document {
    if let Err(e) = databases::check_name(name) {
        return error(&e);
    }
    if matches!(request, Request::DropDatabase) {
        return match databases.drop_database(name) {
            Ok(count) => dropped_database(count),
            Err(e) => error(&e),
        };
    }

    if request.output_database().is_some_and(|other| other != name) {
        let source = databases.get(name).unwrap_or_else(|| Arc::new(Handle::empty()));
        return aggregate_across(databases, &source, request);
    }

    // a database is made by what writes to it, anything else on one that is not there finds it empty
    let found = if request.creates().is_some() {
        match databases.get_or_create(name) {
            Ok(handle) => Some(handle),
            Err(e) => {
                return error(&e);
            }
        }
    } else {
        databases.get(name)
    };
    let empty;
    let handle = match &found {
        Some(handle) => handle,
        None => {
            empty = Handle::empty();
            &empty
        }
    };

    if !request.is_write() {
        let db = shared(&handle.db);
        if db.is_closed() {
            return error(&Error::invalid("the database was dropped"));
        }
        return read(&db, &request);
    }
    let response = run_write(&handle.db, request);
    // taken on this thread right after the write, so it is this write's place
    if let Some(position) = Database::take_position() {
        if let Some(durable) = &handle.durable {
            if let Err(e) = durable.wait(position) {
                return unconfirmed(&e);
            }
        }
    }
    response
}

// read lock for anything on one collection, write lock only for changes to the whole database
pub(crate) fn shared<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn exclusive<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// the shared lock on the database, with the collection made first if it is not there
fn writable<'a>(db: &'a RwLock<Database>, collection: &str) -> RwLockReadGuard<'a, Database> {
    let guard = shared(db);
    if guard.has_collection(collection) {
        return guard;
    }
    drop(guard);
    exclusive(db).ensure_collection(collection);
    shared(db)
}

// an $out or $merge into another database: read here, then write there, so no request holds both
fn aggregate_across(databases: &Databases, source: &Handle, request: Request) -> Document {
    let Request::Aggregate { collection, pipeline } = request else {
        return error(&Error::bad_request("not an aggregate"));
    };
    let (Some(output), Some(target)) = (
        pipeline.output(),
        pipeline.output().and_then(|output| output.database()),
    ) else {
        return error(&Error::bad_request("the pipeline writes nowhere"));
    };

    let docs = {
        let db = shared(&source.db);
        if db.is_closed() {
            return error(&Error::invalid("the database was dropped"));
        }
        aggregate::collect(&db, &collection, &pipeline)
    };
    let docs = match docs {
        Ok(docs) => docs,
        Err(e) => {
            return error(&e);
        }
    };

    let handle = match databases.get_or_create(target) {
        Ok(handle) => handle,
        Err(e) => {
            return error(&e);
        }
    };
    let guard = writable(&handle.db, output.collection());
    let written = output.write(&guard, docs);
    let wanted = guard.wants_compaction();
    drop(guard);
    if wanted {
        exclusive(&handle.db).compact_if_wanted();
    }
    if let Some(position) = Database::take_position() {
        if let Some(durable) = &handle.durable {
            if let Err(e) = durable.wait(position) {
                return unconfirmed(&e);
            }
        }
    }
    written_reply(written)
}

fn run_write(db: &RwLock<Database>, request: Request) -> Document {
    if request.exclusive() {
        let mut db = exclusive(db);
        let response = write_exclusive(&mut db, request);
        db.compact_if_wanted();
        return response;
    }

    let guard = match request.creates() {
        Some(collection) => writable(db, collection),
        None => shared(db),
    };
    let response = write_shared(&guard, request);
    let wanted = guard.wants_compaction();
    drop(guard);
    if wanted {
        exclusive(db).compact_if_wanted();
    }
    response
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::document::json::from_json;
    use crate::document::object_id::ObjectId;
    use crate::document::value::Value;
    use crate::storage::log::SyncPolicy;
    use crate::users::{ Grant, User };

    const DB: &str = "test";

    fn with_db(line: &str) -> String {
        match line.strip_prefix('{') {
            Some(rest) if !rest.contains(r#""db""#) => format!(r#"{{"db":"{}",{}"#, DB, rest),
            _ => line.to_string(),
        }
    }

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
            self.stream.write_all(format!("{}\n", with_db(line)).as_bytes()).unwrap();
            let mut reply = String::new();
            self.reader.read_line(&mut reply).unwrap();
            reply
        }
    }

    fn start() -> std::net::SocketAddr {
        start_with(Databases::memory())
    }

    fn start_with(databases: Databases) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let databases = Arc::new(databases);
        let users = UserStore::new();
        thread::spawn(move || {
            serve_with(listener, databases, users, Limits::default(), None, None)
        });
        addr
    }

    fn start_limited(limits: Limits) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let databases = Arc::new(Databases::memory());
        thread::spawn(move ||
            serve_with(listener, databases, UserStore::new(), limits, None, None)
        );
        addr
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn start_locked(limits: Limits) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = Some(String::from(TOKEN));
        let databases = Arc::new(Databases::memory());
        thread::spawn(move ||
            serve_with(listener, databases, UserStore::new(), limits, token, None)
        );
        addr
    }

    fn auth_line(token: &str) -> String {
        format!(r#"{{"cmd":"auth","token":"{}"}}"#, token)
    }

    fn insert_line(client: usize, i: usize) -> String {
        format!(r#"{{"cmd":"insert","collection":"n","doc":{{"c":{},"i":{}}}}}"#, client, i)
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::path::PathBuf::from(
            format!("target/ferrite_{}_{}", name, std::process::id())
        );
        let _ = std::fs::remove_dir_all(&dir);
        dir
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

        let dir = temp_dir("group_server");
        let path = dir.join("test.log");
        let addr = start_with(Databases::open(&dir, SyncPolicy::Group).unwrap());

        let clients: Vec<_> = (0..4)
            .map(|c| {
                let path = path.clone();
                thread::spawn(move || {
                    let mut client = Client::connect(addr);
                    for i in 0..50 {
                        assert!(client.ask(&insert_line(c, i)).contains(r#""ok":true"#));
                        assert!(crate::storage::log::count_records(&path) > i);
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }

        assert_eq!(crate::storage::log::count_records(&path), 200);
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
                let dir = temp_dir("clients_bench");
                let databases = Databases::open(&dir, policy).unwrap();
                databases.get_or_create(DB).unwrap();
                let addr = start_with(databases);

                let start = Instant::now();
                let threads: Vec<_> = (0..clients)
                    .map(|c| {
                        thread::spawn(move || {
                            let mut client = Client::connect(addr);
                            raw(&mut client, r#"{"cmd":"use","db":"test"}"#);
                            for i in 0..total / clients {
                                let reply = raw(&mut client, &insert_line(c, i));
                                assert!(reply.contains(r#""ok":true"#));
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
                std::fs::remove_dir_all(&dir).unwrap();
            }
        }
    }

    const FIND: &str = r#"{"cmd":"find","collection":"u","db":"test"}"#;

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
    fn one_address_cannot_take_every_slot() {
        let limits = Limits { max_per_address: 2, ..Limits::default() };
        let addr = start_limited(limits);

        let mut first = Client::connect(addr);
        let mut second = Client::connect(addr);
        assert!(first.ask(FIND).contains(r#""ok":true"#));
        assert!(second.ask(FIND).contains(r#""ok":true"#));

        let reply = Client::connect(addr).ask(FIND);
        assert!(reply.contains("too many connections from this address"), "{}", reply);
        assert!(reply.contains(r#""code":"limit""#), "{}", reply);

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
        assert!(client.ask(&auth_line(TOKEN)).contains("already logged in"));
        assert!(client.ask(&auth_line("not the token")).contains("already logged in"));
        assert!(client.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn a_wrong_token_is_refused_and_the_connection_closed() {
        let addr = start_locked(Limits { max_failed_logins: 100, ..Limits::default() });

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

    fn server_config(identity: &Identity) -> Arc<Tls> {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key.clone()));
        tls::config(vec![identity.cert.clone()], key).unwrap()
    }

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

    fn start_tls(config: Arc<Tls>, limits: Limits, token: Option<&str>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = token.map(String::from);
        let databases = Arc::new(Databases::memory());
        thread::spawn(move || {
            serve_with(listener, databases, UserStore::new(), limits, token, Some(config))
        });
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

        fn ask(&mut self, line: &str) -> String {
            let stream = self.reader.get_mut();
            if
                stream.write_all(format!("{}\n", with_db(line)).as_bytes()).is_err() ||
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
        let dir = tls_dir("pem_files");
        let (cert, key) = write_identity(&dir, &id);

        let config = tls::load(&cert, &key, None, None).unwrap();
        let addr = start_tls(config, Limits::default(), None);
        let mut client = TlsClient::connect(addr, &client_config(Some(&id)));
        assert!(client.ask(FIND).contains(r#""ok":true"#));

        let missing = dir.join("nope.pem");
        assert!(tls::load(&missing, &key, None, None).unwrap_err().contains("nope.pem"));
        assert!(tls::load(&cert, &missing, None, None).unwrap_err().contains("nope.pem"));
        assert!(tls::load(&key, &key, None, None).is_err(), "a key is not a certificate");
        assert!(tls::load(&cert, &cert, None, None).is_err(), "a certificate is not a key");

        let empty = dir.join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        assert!(tls::load(&empty, &key, None, None).unwrap_err().contains("no certificate"));

        let other = identity(&["localhost"]);
        let other_key = dir.join("other_key.pem");
        std::fs::write(&other_key, &other.key_pem).unwrap();
        assert!(
            tls::load(&cert, &other_key, None, None).is_err(),
            "the key of another certificate"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn tls_dir(name: &str) -> std::path::PathBuf {
        let dir = std::path::PathBuf::from(
            format!("target/ferrite_tls_{}_{}", name, std::process::id())
        );
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_identity(
        dir: &std::path::Path,
        id: &Identity
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert, &id.cert_pem).unwrap();
        std::fs::write(&key, &id.key_pem).unwrap();
        (cert, key)
    }

    fn authority_and_client() -> (String, CertificateDer<'static>, PrivateKeyDer<'static>) {
        use rcgen::{ BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose };

        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let ca_key = KeyPair::generate().unwrap();
        let ca = params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(params, ca_key);

        let client_key = KeyPair::generate().unwrap();
        let client = CertificateParams::new(vec![String::from("client")])
            .unwrap()
            .signed_by(&client_key, &issuer)
            .unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(client_key.serialize_der()));
        (ca.pem(), client.der().clone(), key)
    }

    fn client_config_with_certificate(
        trusts: &Identity,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>
    ) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots.add(trusts.cert.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(vec![cert], key)
            .unwrap();
        Arc::new(config)
    }

    #[test]
    fn with_client_authorities_only_a_client_with_a_certificate_from_them_gets_in() {
        let server = identity(&["localhost"]);
        let (ca_pem, client_cert, client_key) = authority_and_client();
        let (_, stranger_cert, stranger_key) = authority_and_client();
        let dir = tls_dir("clients");
        let (cert, key) = write_identity(&dir, &server);
        let ca = dir.join("ca.pem");
        std::fs::write(&ca, ca_pem).unwrap();

        let config = tls::load(&cert, &key, Some(&ca), None).unwrap();
        let addr = start_tls(config, Limits::default(), Some(TOKEN));

        let shown = client_config_with_certificate(&server, client_cert.clone(), client_key);
        let mut client = TlsClient::connect(addr, &shown);
        assert!(client.ask(&auth_line(TOKEN)).contains(r#""ok":true"#));
        assert!(client.ask(FIND).contains(r#""ok":true"#));

        let mut bare = TlsClient::connect(addr, &client_config(Some(&server)));
        assert_eq!(bare.ask(&auth_line(TOKEN)), "");

        let wrong = client_config_with_certificate(&server, stranger_cert, stranger_key);
        let mut impostor = TlsClient::connect(addr, &wrong);
        assert_eq!(impostor.ask(&auth_line(TOKEN)), "");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_of_authorities_that_cannot_be_used_stops_the_load() {
        let server = identity(&["localhost"]);
        let dir = tls_dir("bad_ca");
        let (cert, key) = write_identity(&dir, &server);

        let missing = dir.join("nope.pem");
        assert!(tls::load(&cert, &key, Some(&missing), None).unwrap_err().contains("nope.pem"));
        let empty = dir.join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        assert!(tls::load(&cert, &key, Some(&empty), None).unwrap_err().contains("no certificate"));
        assert!(tls::load(&cert, &key, Some(&key), None).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn trusted_within_a_while(addr: std::net::SocketAddr, id: &Identity) -> bool {
        let config = client_config(Some(id));
        for _ in 0..100 {
            if TlsClient::connect(addr, &config).ask(FIND).contains(r#""ok":true"#) {
                return true;
            }
            thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn a_changed_certificate_is_used_for_new_connections_and_a_bad_one_is_not() {
        let (first, second) = (identity(&["localhost"]), identity(&["localhost"]));
        let dir = tls_dir("reload");
        let (cert, key) = write_identity(&dir, &first);

        let config = tls::load_often(&cert, &key, None, None).unwrap();
        let addr = start_tls(config, Limits::default(), None);
        let mut open = TlsClient::connect(addr, &client_config(Some(&first)));
        assert!(open.ask(FIND).contains(r#""ok":true"#));
        assert_eq!(TlsClient::connect(addr, &client_config(Some(&second))).ask(FIND), "");

        write_identity(&dir, &second);
        assert!(trusted_within_a_while(addr, &second));
        assert_eq!(TlsClient::connect(addr, &client_config(Some(&first))).ask(FIND), "");
        assert!(open.ask(FIND).contains(r#""ok":true"#));

        std::fs::write(&cert, "not a certificate").unwrap();
        thread::sleep(std::time::Duration::from_millis(400));
        assert!(trusted_within_a_while(addr, &second));
        write_identity(&dir, &first);
        assert!(trusted_within_a_while(addr, &first));

        std::fs::remove_dir_all(&dir).unwrap();
    }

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

    fn ask_in(databases: &Databases, line: &str) -> String {
        document_to_json(&in_database(databases, DB, Request::parse(line).unwrap()))
    }

    #[test]
    fn a_panic_in_one_request_does_not_take_every_later_request_with_it() {
        let databases = Databases::memory();
        let handle = databases.get_or_create(DB).unwrap();

        let poisoner = Arc::clone(&handle);
        let result = thread
            ::spawn(move || {
                let _guard = poisoner.db.write().unwrap();
                panic!("a bug somewhere");
            })
            .join();
        assert!(result.is_err());
        assert!(handle.db.is_poisoned());

        let reply = ask_in(&databases, r#"{"cmd":"insert","collection":"c","doc":{"a":1}}"#);
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
        let reply = ask_in(&databases, r#"{"cmd":"count","collection":"c"}"#);
        assert!(reply.contains(r#""count":1"#), "{}", reply);
    }

    #[test]
    fn the_durability_state_survives_a_thread_that_panicked_holding_it() {
        use crate::storage::log::SyncPolicy;

        let dir = temp_dir("poisoned_state");
        let databases = Databases::open(&dir, SyncPolicy::Group).unwrap();
        let durable = databases.get_or_create(DB).unwrap().durable.clone().unwrap();

        let poisoner = durable.clone();
        let _ = thread::spawn(move || poisoner.poison_for_test()).join();

        let reply = ask_in(&databases, r#"{"cmd":"insert","collection":"c","doc":{"a":1}}"#);
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
        drop(databases);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn start_with_users(token: Option<&str>, users: &[(&str, &str, Role)]) -> std::net::SocketAddr {
        let mut store = UserStore::new();
        for (name, password, role) in users {
            store.create_user(name, User::new(password, *role).unwrap()).unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = token.map(String::from);
        let databases = Arc::new(Databases::memory());
        thread::spawn(move || {
            serve_with(listener, databases, store, Limits::default(), token, None)
        });
        addr
    }

    fn payload(reply: &str) -> String {
        let Value::Document(doc) = from_json(reply).unwrap() else { panic!("{}", reply) };
        doc.text_field("payload").unwrap_or_else(|_| panic!("no payload in {}", reply))
    }

    fn login_as(client: &mut Client, name: &str, password: &str) -> bool {
        let first = format!("n,,n={},r=clientnonce0123", name);
        let reply = client.ask(&format!(r#"{{"cmd":"scramStart","payload":"{}"}}"#, first));
        let (last, expected) = scram::client_final(password, &first, &payload(&reply));
        let reply = client.ask(&format!(r#"{{"cmd":"scramFinish","payload":"{}"}}"#, last));
        if !reply.contains(r#""ok":true"#) {
            return false;
        }
        assert_eq!(payload(&reply), expected, "the server did not prove it had the keys");
        true
    }

    const INSERT: &str = r#"{"cmd":"insert","collection":"u","doc":{"a":1},"db":"test"}"#;
    const MAKE_USER: &str =
        r#"{"cmd":"createUser","user":"zed","password":"zed has a password","role":"read"}"#;

    #[test]
    fn a_user_logs_in_with_a_password_and_gets_what_the_role_allows() {
        let addr = start_with_users(
            None,
            &[
                ("boss", "boss password", Role::Admin),
                ("reader", "reader password", Role::Read),
                ("writer", "writer password", Role::ReadWrite),
            ]
        );

        let mut client = Client::connect(addr);
        assert!(login_as(&mut client, "reader", "reader password"));
        assert!(client.ask(FIND).contains(r#""ok":true"#));
        let reply = client.ask(INSERT);
        assert!(reply.contains(r#""code":"unauthorized""#), "{}", reply);
        assert!(reply.contains("needs readWrite"), "{}", reply);
        assert!(client.ask(FIND).contains(r#""ok":true"#));

        let mut client = Client::connect(addr);
        assert!(login_as(&mut client, "writer", "writer password"));
        assert!(client.ask(INSERT).contains(r#""ok":true"#));
        assert!(client.ask(FIND).contains(r#""a":1"#));
        assert!(client.ask(r#"{"cmd":"compact"}"#).contains("needs admin"));
        assert!(client.ask(MAKE_USER).contains("needs admin"));
        assert!(client.ask(r#"{"cmd":"users"}"#).contains("needs admin"));

        let mut client = Client::connect(addr);
        assert!(login_as(&mut client, "boss", "boss password"));
        assert!(client.ask(INSERT).contains(r#""ok":true"#));
        assert!(client.ask(MAKE_USER).contains(r#""created":true"#));
        let listing = client.ask(r#"{"cmd":"users"}"#);
        assert!(listing.contains(r#""name":"zed""#) && listing.contains(r#""role":"read""#));
        assert!(!listing.contains("zed has a password"));
        assert!(!listing.contains("salt") && !listing.contains("key"));

        let mut other = Client::connect(addr);
        assert!(login_as(&mut other, "zed", "zed has a password"));
        assert!(other.ask(FIND).contains(r#""a":1"#));
    }

    #[test]
    fn a_read_only_user_can_aggregate() {
        let addr = start_with_users(
            None,
            &[
                ("boss", "boss password", Role::Admin),
                ("reader", "reader password", Role::Read),
            ]
        );
        let sums =
            r#"{"cmd":"aggregate","collection":"u","pipeline":[{"$group":{"_id":null,"total":{"$sum":"$a"}}}]}"#;

        let mut boss = Client::connect(addr);
        assert!(login_as(&mut boss, "boss", "boss password"));
        assert!(boss.ask(INSERT).contains(r#""ok":true"#));

        let mut reader = Client::connect(addr);
        assert!(login_as(&mut reader, "reader", "reader password"));
        let reply = reader.ask(sums);
        assert!(reply.contains(r#""docs":[{"_id":null,"total":1}]"#), "{}", reply);
        assert!(reader.ask(INSERT).contains("unauthorized"));

        let mut stranger = Client::connect(addr);
        assert!(stranger.ask(sums).contains("authentication required"));
    }

    #[test]
    fn nothing_is_answered_before_a_login_when_there_are_users() {
        let addr = start_with_users(None, &[("boss", "boss password", Role::Admin)]);

        let mut client = Client::connect(addr);
        for line in [
            FIND,
            INSERT,
            MAKE_USER,
            r#"{"cmd":"users"}"#,
            r#"{"cmd":"scramFinish","payload":"x"}"#,
        ] {
            let reply = client.ask(line);
            assert!(reply.contains("authentication required"), "{} gave {}", line, reply);
        }
        assert!(login_as(&mut client, "boss", "boss password"));
        assert!(client.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn a_wrong_password_an_unknown_name_and_a_wrong_token_all_get_the_same_answer() {
        let addr = start_with_users(Some(TOKEN), &[("boss", "boss password", Role::Admin)]);

        let mut answers = Vec::new();
        for attempt in 0..3 {
            let mut client = Client::connect(addr);
            let first = match attempt {
                0 => "n,,n=boss,r=nonce1",
                1 => "n,,n=nobody,r=nonce1",
                _ => "n,,n=boss,r=nonce1",
            };
            if attempt == 2 {
                answers.push(client.ask(&auth_line("not the token not the token")));
                continue;
            }
            let reply = client.ask(&format!(r#"{{"cmd":"scramStart","payload":"{}"}}"#, first));
            let (last, _) = scram::client_final("a password", first, &payload(&reply));
            answers.push(client.ask(&format!(r#"{{"cmd":"scramFinish","payload":"{}"}}"#, last)));
            assert_eq!(client.ask(FIND), "");
        }
        assert!(answers[0].contains("authentication failed"), "{}", answers[0]);
        assert_eq!(answers[0], answers[1]);
        assert_eq!(answers[0], answers[2]);
    }

    #[test]
    fn a_bad_login_message_is_refused_and_the_connection_closed() {
        let addr = start_with_users(None, &[("boss", "boss password", Role::Admin)]);
        for line in [
            r#"{"cmd":"scramStart","payload":"garbage"}"#,
            r#"{"cmd":"scramStart","payload":"n,,n=boss"}"#,
            r#"{"cmd":"auth","token":"x"}"#,
        ] {
            let mut client = Client::connect(addr);
            let reply = client.ask(line);
            assert!(reply.contains("authentication failed"), "{} gave {}", line, reply);
            assert_eq!(client.ask(FIND), "");
        }

        let mut client = Client::connect(addr);
        let first = "n,,n=boss,r=abc";
        let reply = client.ask(&format!(r#"{{"cmd":"scramStart","payload":"{}"}}"#, first));
        let (last, _) = scram::client_final("boss password", first, &payload(&reply));
        let mut other = Client::connect(addr);
        let reply = other.ask(&format!(r#"{{"cmd":"scramFinish","payload":"{}"}}"#, last));
        assert!(reply.contains("authentication required"), "{}", reply);
    }

    #[test]
    fn the_token_still_logs_in_as_an_admin_next_to_users() {
        let addr = start_with_users(
            Some(TOKEN),
            &[
                ("boss", "boss password", Role::Admin),
                ("reader", "reader password", Role::Read),
            ]
        );

        let mut client = Client::connect(addr);
        assert!(client.ask(&auth_line(TOKEN)).contains(r#""authenticated":true"#));
        assert!(client.ask(INSERT).contains(r#""ok":true"#));
        assert!(client.ask(MAKE_USER).contains(r#""created":true"#));
        assert!(client.ask(&auth_line(TOKEN)).contains("already logged in"));
        assert!(
            client
                .ask(r#"{"cmd":"scramStart","payload":"n,,n=reader,r=abc"}"#)
                .contains("already logged in")
        );

        let mut other = Client::connect(addr);
        assert!(login_as(&mut other, "reader", "reader password"));
        assert!(other.ask(INSERT).contains("needs readWrite"));
    }

    #[test]
    fn an_open_server_makes_the_first_user_and_then_wants_a_login() {
        let addr = start();
        let mut open = Client::connect(addr);
        assert!(open.ask(INSERT).contains(r#""ok":true"#));
        assert!(
            open
                .ask(
                    r#"{"cmd":"createUser","user":"boss","password":"boss password","role":"admin"}"#
                )
                .contains(r#""created":true"#)
        );
        assert!(open.ask(FIND).contains("authentication required"));
        assert!(login_as(&mut open, "boss", "boss password"));
        assert!(open.ask(FIND).contains(r#""a":1"#));
        let mut fresh = Client::connect(addr);
        assert!(fresh.ask(FIND).contains("authentication required"));
        assert!(login_as(&mut fresh, "boss", "boss password"));
        assert!(fresh.ask(FIND).contains(r#""a":1"#));
        let mut other = Client::connect(addr);
        assert!(other.ask(&auth_line(TOKEN)).contains("authentication failed"));
    }

    #[test]
    fn a_changed_password_and_a_dropped_user_take_effect_for_the_next_login() {
        let addr = start_with_users(
            None,
            &[
                ("boss", "boss password", Role::Admin),
                ("zed", "zed old password", Role::Read),
            ]
        );
        let mut boss = Client::connect(addr);
        assert!(login_as(&mut boss, "boss", "boss password"));

        assert!(
            boss
                .ask(r#"{"cmd":"updateUser","user":"zed","password":"zed new password"}"#)
                .contains(r#""updated":true"#)
        );
        assert!(!login_as(&mut Client::connect(addr), "zed", "zed old password"));
        assert!(login_as(&mut Client::connect(addr), "zed", "zed new password"));

        assert!(
            boss
                .ask(r#"{"cmd":"updateUser","user":"zed","role":"readWrite"}"#)
                .contains(r#""updated":true"#)
        );
        let mut zed = Client::connect(addr);
        assert!(login_as(&mut zed, "zed", "zed new password"));
        assert!(zed.ask(INSERT).contains(r#""ok":true"#));

        assert!(boss.ask(r#"{"cmd":"dropUser","user":"zed"}"#).contains(r#""dropped":true"#));
        assert!(!login_as(&mut Client::connect(addr), "zed", "zed new password"));
    }

    #[test]
    fn users_survive_a_restart_of_the_server() {
        let dir = temp_dir("users_restart");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(databases::USERS_LOG);
        {
            let mut store = UserStore::open(&path).unwrap();
            store.create_user("boss", User::new("boss password", Role::Admin).unwrap()).unwrap();
        }
        let store = UserStore::open(&path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let databases = Arc::new(Databases::memory());
        thread::spawn(move || {
            serve_with(listener, databases, store, Limits::default(), None, None)
        });
        let mut client = Client::connect(addr);
        assert!(client.ask(FIND).contains("authentication required"));
        assert!(login_as(&mut client, "boss", "boss password"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct Binary {
        stream: TcpStream,
    }

    impl Binary {
        fn connect(addr: std::net::SocketAddr) -> Binary {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.set_nodelay(true).unwrap();
            stream.write_all(&MAGIC).unwrap();
            Binary { stream }
        }

        fn send(&mut self, request: &Document) {
            let mut request = request.clone();
            if !request.fields.contains_key("db") {
                request.fields.insert("db", text(DB));
            }
            self.send_without_db(&request);
        }

        fn send_without_db(&mut self, request: &Document) {
            self.stream.write_all(&wire::encode(request)).unwrap();
        }

        fn receive(&mut self) -> Option<Document> {
            let mut len = [0u8; 4];
            self.stream.read_exact(&mut len).ok()?;
            let mut body = vec![0u8; u32::from_le_bytes(len) as usize];
            self.stream.read_exact(&mut body).ok()?;
            Some(wire::decode(&body).unwrap())
        }

        fn ask(&mut self, request: &Document) -> Document {
            self.send(request);
            self.receive().expect("the server closed the connection")
        }
    }

    fn text(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn request(pairs: Vec<(&str, Value)>) -> Document {
        Document::from_pairs(pairs)
    }

    fn succeeded(reply: &Document) -> bool {
        matches!(reply.fields.get("ok"), Some(Value::Bool(true)))
    }

    fn count_all() -> Document {
        request(vec![("cmd", text("count")), ("collection", text("c"))])
    }

    #[test]
    fn the_binary_wire_answers_in_binary() {
        let mut client = Binary::connect(start());

        let person = request(vec![("name", text("Dylan")), ("age", Value::Int(25))]);
        let reply = client.ask(
            &request(
                vec![
                    ("cmd", text("insert")),
                    ("collection", text("c")),
                    ("doc", Value::Document(person))
                ]
            )
        );
        assert!(succeeded(&reply));
        assert!(matches!(reply.fields.get("id"), Some(Value::ObjectId(_))));

        let over = request(vec![("$gt", Value::Int(18))]);
        let filter = request(vec![("age", Value::Document(over))]);
        let reply = client.ask(
            &request(
                vec![
                    ("cmd", text("find")),
                    ("collection", text("c")),
                    ("filter", Value::Document(filter))
                ]
            )
        );
        let Some(Value::Array(docs)) = reply.fields.get("docs") else { panic!("no docs") };
        assert_eq!(docs.len(), 1);

        assert!(matches!(client.ask(&count_all()).fields.get("count"), Some(Value::Int(1))));

        let reply = client.ask(&request(vec![("cmd", text("explode")), ("collection", text("c"))]));
        assert!(!succeeded(&reply));
        assert!(
            matches!(reply.fields.get("code"), Some(Value::String(code)) if code == "bad_request")
        );
        assert!(succeeded(&client.ask(&count_all())));
    }

    #[test]
    fn json_and_binary_clients_see_the_same_data_and_the_same_replies() {
        let addr = start();
        let mut json = Client::connect(addr);
        let mut binary = Binary::connect(addr);

        let line =
            r#"{"cmd":"insert","collection":"c","doc":{"n":1,"f":2.5,"t":"x","when":{"$date":1700000000000},"l":[1,{"a":null}],"yes":true}}"#;
        assert!(json.ask(line).contains(r#""ok":true"#));

        let find = r#"{"cmd":"find","collection":"c","sort":{"n":1}}"#;
        let from_json_reply = from_json(&json.ask(find)).unwrap();
        let Value::Document(from_json_reply) = from_json_reply else { panic!("not a document") };
        let Value::Document(find_request) = from_json(find).unwrap() else {
            panic!("not a document")
        };
        let from_binary_reply = binary.ask(&find_request);
        assert!(from_json_reply == from_binary_reply);

        let person = request(vec![("n", Value::Int(2)), ("id", Value::ObjectId(ObjectId::new()))]);
        assert!(
            succeeded(
                &binary.ask(
                    &request(
                        vec![
                            ("cmd", text("insert")),
                            ("collection", text("c")),
                            ("doc", Value::Document(person))
                        ]
                    )
                )
            )
        );
        let reply = json.ask(r#"{"cmd":"count","collection":"c"}"#);
        assert!(reply.contains(r#""count":2"#), "{}", reply);
    }

    #[test]
    fn the_wrong_magic_is_refused_and_the_connection_closed() {
        let mut stream = TcpStream::connect(start()).unwrap();
        stream.write_all(&[MAGIC[0], b'x', b'y', b'z']).unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_to_string(&mut reply).unwrap();
        assert!(reply.contains("not the ferrite protocol"), "{}", reply);
    }

    #[test]
    fn a_binary_message_over_the_limit_is_refused_and_one_that_lies_is_dropped() {
        let limits = Limits { max_line: 100, ..Limits::default() };
        let addr = start_limited(limits);

        let mut client = Binary::connect(addr);
        client.stream.write_all(&(1000u32).to_le_bytes()).unwrap();
        let reply = client.receive().expect("no answer");
        assert!(matches!(reply.fields.get("code"), Some(Value::String(code)) if code == "limit"));
        assert!(client.receive().is_none());

        let mut client = Binary::connect(addr);
        client.stream.write_all(&(90u32).to_le_bytes()).unwrap();
        client.stream.write_all(&[0u8; 10]).unwrap();
        client.stream.shutdown(Shutdown::Write).unwrap();
        assert!(client.receive().is_none());

        assert!(succeeded(&Binary::connect(addr).ask(&count_all())));
    }

    #[test]
    fn what_json_cannot_say_is_refused_on_the_binary_wire_too() {
        let mut client = Binary::connect(start());
        let nan = request(vec![("x", Value::Float(f64::NAN))]);
        let reply = client.ask(
            &request(
                vec![
                    ("cmd", text("insert")),
                    ("collection", text("c")),
                    ("doc", Value::Document(nan))
                ]
            )
        );
        assert!(
            matches!(reply.fields.get("code"), Some(Value::String(code)) if code == "bad_request")
        );

        for body in [vec![1u8, 2, 3], vec![0u8, 0, 0, 0, 7]] {
            client.stream.write_all(&(body.len() as u32).to_le_bytes()).unwrap();
            client.stream.write_all(&body).unwrap();
            let reply = client.receive().unwrap();
            assert!(!succeeded(&reply));
        }
        assert!(succeeded(&client.ask(&count_all())));
    }

    #[test]
    fn the_token_login_works_on_the_binary_wire() {
        let addr = start_locked(Limits::default());

        let mut client = Binary::connect(addr);
        let reply = client.ask(&count_all());
        assert!(
            matches!(reply.fields.get("code"), Some(Value::String(code)) if code == "unauthorized")
        );
        let login = request(vec![("cmd", text("auth")), ("token", text(TOKEN))]);
        assert!(succeeded(&client.ask(&login)));
        assert!(succeeded(&client.ask(&count_all())));

        let mut wrong = Binary::connect(addr);
        let reply = wrong.ask(&request(vec![("cmd", text("auth")), ("token", text("wrong"))]));
        assert!(
            matches!(reply.fields.get("error"), Some(Value::String(m)) if m == "authentication failed")
        );
        assert!(wrong.receive().is_none());
    }

    #[test]
    fn a_reply_that_would_be_too_big_is_an_error_instead_in_both_formats() {
        let big = request(vec![("s", Value::String("x".repeat(MAX_REPLY)))]);
        let json = render(Format::Json, &big);
        assert!(json.len() < 200 && String::from_utf8(json).unwrap().contains(r#""code":"limit""#));
        let binary = render(Format::Binary, &big);
        assert!(binary.len() < 200);
        let reply = wire::decode(&binary[4..]).unwrap();
        assert!(matches!(reply.fields.get("code"), Some(Value::String(code)) if code == "limit"));

        let small = request(vec![("s", text("x"))]);
        assert!(render(Format::Json, &small).len() < 30);
    }

    #[test]
    #[ignore]
    fn wire_bench() {
        use std::time::Instant;

        let clients = 8;
        let each = 10_000;
        let addr = start();

        let person = |n: i64| {
            request(
                vec![
                    ("n", Value::Int(n)),
                    ("name", text(&format!("user{}", n))),
                    ("age", Value::Int(20 + (n % 60))),
                    ("city", text("Leeds")),
                    ("active", Value::Bool(n % 2 == 0))
                ]
            )
        };
        let insert = |n: i64| {
            request(
                vec![
                    ("cmd", text("insert")),
                    ("collection", text("b")),
                    ("doc", Value::Document(person(n)))
                ]
            )
        };
        let find = request(
            vec![("cmd", text("find")), ("collection", text("b")), ("limit", Value::Int(100))]
        );

        let run = |name: &str, ops: usize, work: fn(std::net::SocketAddr, usize, Document)| {
            let start = Instant::now();
            let threads: Vec<_> = (0..clients)
                .map(|c| {
                    let sample = if name.contains("find") {
                        find.clone()
                    } else {
                        insert(c as i64)
                    };
                    thread::spawn(move || work(addr, ops, sample))
                })
                .collect();
            for t in threads {
                t.join().unwrap();
            }
            let secs = start.elapsed().as_secs_f64();
            println!("{:<22} {:>9.0} ops/s", name, ((clients * ops) as f64) / secs);
        };

        fn json_inserts(addr: std::net::SocketAddr, ops: usize, sample: Document) {
            let mut client = Client::connect(addr);
            let line = document_to_json(&sample);
            for _ in 0..ops {
                client.ask(&line);
            }
        }
        fn binary_inserts(addr: std::net::SocketAddr, ops: usize, sample: Document) {
            let mut client = Binary::connect(addr);
            for _ in 0..ops {
                client.ask(&sample);
            }
        }

        run("insert, JSON", each, json_inserts);
        run("insert, binary", each, binary_inserts);
        run("find 100, JSON", each / 10, json_inserts);
        run("find 100, binary", each / 10, binary_inserts);
    }

    #[test]
    fn an_ipv6_address_is_counted_by_its_64() {
        let ip = |text: &str| address_key(text.parse().unwrap());
        assert_eq!(ip("2001:db8::1"), ip("2001:db8::ffff:2"));
        assert_ne!(ip("2001:db8::1"), ip("2001:db8:0:1::1"));
        assert_eq!(ip("192.168.1.7"), "192.168.1.7".parse::<IpAddr>().unwrap());
        assert_ne!(ip("192.168.1.7"), ip("192.168.1.8"));
    }

    #[test]
    fn an_address_that_gets_logins_wrong_is_locked_until_it_has_been_quiet() {
        let failures = Failures::new(3, Duration::from_millis(300));
        let (one, other): (IpAddr, IpAddr) = (
            "10.0.0.1".parse().unwrap(),
            "10.0.0.2".parse().unwrap(),
        );

        failures.failed(one);
        failures.failed(one);
        assert!(!failures.locked(one));
        failures.failed(one);
        assert!(failures.locked(one));
        assert!(!failures.locked(other));

        thread::sleep(Duration::from_millis(350));
        assert!(!failures.locked(one));
        failures.failed(one);
        assert!(!failures.locked(one), "the count starts again after a quiet period");
    }

    #[test]
    fn wrong_logins_from_one_address_lock_it_out_for_a_while() {
        let limits = Limits {
            max_failed_logins: 2,
            lockout: Duration::from_millis(1500),
            ..Limits::default()
        };
        let addr = start_locked(limits);

        for _ in 0..2 {
            let reply = Client::connect(addr).ask(&auth_line("not the token not the token"));
            assert!(reply.contains("authentication failed"), "{}", reply);
        }
        let mut locked = Client::connect(addr);
        let reply = locked.ask(&auth_line(TOKEN));
        assert!(reply.contains("too many failed logins"), "{}", reply);
        assert!(reply.contains(r#""code":"limit""#), "{}", reply);
        assert_eq!(locked.ask(FIND), "");

        thread::sleep(Duration::from_millis(1400));
        assert!(Client::connect(addr).ask(&auth_line(TOKEN)).contains(r#""ok":true"#));
    }

    #[test]
    fn a_wrong_password_counts_as_a_wrong_login() {
        let limits = Limits { max_failed_logins: 1, ..Limits::default() };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut store = UserStore::new();
        store.create_user("boss", User::new("boss password", Role::Admin).unwrap()).unwrap();
        let databases = Arc::new(Databases::memory());
        thread::spawn(move || serve_with(listener, databases, store, limits, None, None));

        assert!(!login_as(&mut Client::connect(addr), "boss", "wrong password"));
        let mut client = Client::connect(addr);
        let reply = client.ask(r#"{"cmd":"scramStart","payload":"n,,n=boss,r=abc"}"#);
        assert!(reply.contains("too many failed logins"), "{}", reply);
    }

    #[test]
    fn a_connection_ends_when_its_user_is_dropped_or_has_another_role() {
        let addr = start_with_users(
            Some(TOKEN),
            &[
                ("boss", "boss password", Role::Admin),
                ("zed", "zed password", Role::ReadWrite),
                ("amy", "amy password", Role::ReadWrite),
            ]
        );
        let mut boss = Client::connect(addr);
        assert!(login_as(&mut boss, "boss", "boss password"));
        let mut by_token = Client::connect(addr);
        assert!(by_token.ask(&auth_line(TOKEN)).contains(r#""ok":true"#));
        let (mut zed, mut amy) = (Client::connect(addr), Client::connect(addr));
        assert!(login_as(&mut zed, "zed", "zed password"));
        assert!(login_as(&mut amy, "amy", "amy password"));
        assert!(zed.ask(INSERT).contains(r#""ok":true"#));
        assert!(amy.ask(INSERT).contains(r#""ok":true"#));

        let demote = r#"{"cmd":"updateUser","user":"zed","role":"read"}"#;
        assert!(boss.ask(demote).contains(r#""updated":true"#));
        let reply = zed.ask(INSERT);
        assert!(reply.contains("log in again"), "{}", reply);
        assert_eq!(zed.ask(FIND), "");
        let mut again = Client::connect(addr);
        assert!(login_as(&mut again, "zed", "zed password"));
        assert!(again.ask(INSERT).contains("needs readWrite"));

        assert!(boss.ask(r#"{"cmd":"dropUser","user":"amy"}"#).contains(r#""dropped":true"#));
        let reply = amy.ask(FIND);
        assert!(reply.contains("log in again"), "{}", reply);
        assert_eq!(amy.ask(FIND), "");

        let own = r#"{"cmd":"updateUser","user":"boss","password":"boss new password"}"#;
        assert!(boss.ask(own).contains(r#""updated":true"#));
        let reply = boss.ask(FIND);
        assert!(reply.contains("log in again"), "{}", reply);
        assert_eq!(boss.ask(FIND), "");
        assert!(by_token.ask(INSERT).contains(r#""ok":true"#));
        let mut boss = Client::connect(addr);
        assert!(!login_as(&mut boss, "boss", "boss password"));
        let mut boss = Client::connect(addr);
        assert!(login_as(&mut boss, "boss", "boss new password"));
        assert!(boss.ask(FIND).contains(r#""ok":true"#));
    }

    #[test]
    fn a_new_password_ends_the_connections_that_logged_in_with_the_old_one_even_if_it_is_alike() {
        let addr = start_with_users(
            None,
            &[
                ("boss", "boss password", Role::Admin),
                ("zed", "zed password", Role::ReadWrite),
                ("amy", "amy password", Role::ReadWrite),
            ]
        );
        let mut boss = Client::connect(addr);
        assert!(login_as(&mut boss, "boss", "boss password"));
        let (mut zed, mut zed_again, mut amy) = (
            Client::connect(addr),
            Client::connect(addr),
            Client::connect(addr),
        );
        assert!(login_as(&mut zed, "zed", "zed password"));
        assert!(login_as(&mut zed_again, "zed", "zed password"));
        assert!(login_as(&mut amy, "amy", "amy password"));

        let same = r#"{"cmd":"updateUser","user":"zed","password":"zed password"}"#;
        assert!(boss.ask(same).contains(r#""updated":true"#));
        for client in [&mut zed, &mut zed_again] {
            let reply = client.ask(INSERT);
            assert!(reply.contains("log in again"), "{}", reply);
            assert_eq!(client.ask(FIND), "");
        }
        assert!(amy.ask(INSERT).contains(r#""ok":true"#));
        assert!(boss.ask(FIND).contains(r#""ok":true"#));
        assert!(login_as(&mut Client::connect(addr), "zed", "zed password"));
    }

    #[test]
    fn a_user_who_logged_in_while_the_users_changed_is_checked_against_the_new_ones() {
        let addr = start_with_users(
            None,
            &[
                ("boss", "boss password", Role::Admin),
                ("zed", "zed password", Role::ReadWrite),
            ]
        );
        let mut boss = Client::connect(addr);
        assert!(login_as(&mut boss, "boss", "boss password"));

        let mut zed = Client::connect(addr);
        let first = "n,,n=zed,r=clientnonce0123";
        let reply = zed.ask(&format!(r#"{{"cmd":"scramStart","payload":"{}"}}"#, first));
        assert!(boss.ask(r#"{"cmd":"dropUser","user":"zed"}"#).contains(r#""dropped":true"#));
        let (last, _) = scram::client_final("zed password", first, &payload(&reply));
        let reply = zed.ask(&format!(r#"{{"cmd":"scramFinish","payload":"{}"}}"#, last));
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
        let reply = zed.ask(FIND);
        assert!(reply.contains("log in again"), "{}", reply);
    }

    #[test]
    fn a_connection_that_was_open_before_the_first_user_has_to_log_in_after_it() {
        let limits = Limits { login_timeout: Duration::from_millis(300), ..Limits::default() };
        let addr = start_limited(limits);
        let mut open = Client::connect(addr);
        assert!(open.ask(INSERT).contains(r#""ok":true"#));
        let mut other = Client::connect(addr);
        let make =
            r#"{"cmd":"createUser","user":"boss","password":"boss password","role":"admin"}"#;
        assert!(other.ask(make).contains(r#""created":true"#));

        let reply = open.ask(INSERT);
        assert!(reply.contains("authentication required"), "{}", reply);
        assert!(open.ask(FIND).contains("authentication required"));
        thread::sleep(Duration::from_millis(600));
        assert_eq!(open.ask(FIND), "");

        let mut again = Client::connect(addr);
        assert!(login_as(&mut again, "boss", "boss password"));
        assert!(again.ask(FIND).contains(r#""a":1"#));
    }

    #[test]
    fn dropping_every_user_does_not_open_the_server_again() {
        let addr = start_with_users(
            None,
            &[
                ("boss", "boss password", Role::Admin),
                ("zed", "zed password", Role::Read),
            ]
        );
        let mut boss = Client::connect(addr);
        assert!(login_as(&mut boss, "boss", "boss password"));
        assert!(boss.ask(r#"{"cmd":"dropUser","user":"zed"}"#).contains(r#""dropped":true"#));
        assert!(Client::connect(addr).ask(FIND).contains("authentication required"));
    }

    #[test]
    fn a_write_takes_its_own_place_in_the_log_and_nobody_elses() {
        let dir = temp_dir("own_place");
        let path = dir.join("test.log");
        let databases = Databases::open(&dir, SyncPolicy::Group).unwrap();

        let ask = |line: &str| {
            let reply = ask_in(&databases, line);
            assert!(reply.contains(r#""ok":true"#), "{}", reply);
            Database::take_position()
        };
        assert_eq!(ask(INSERT), None, "the place was taken by the server already");
        let nothing =
            r#"{"cmd":"update","collection":"u","filter":{"a":2},"update":{"$set":{"a":3}}}"#;
        assert_eq!(ask(nothing), None);
        drop(databases);
        assert_eq!(crate::storage::log::count_records(&path), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct Probe {
        deadline: Instant,
        when_stopped: Option<Instant>,
    }

    impl Read for Probe {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Ok(0)
        }
    }

    impl Write for Probe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Connection for Probe {
        fn set_deadline(&mut self, deadline: Instant) {
            self.deadline = deadline;
        }

        fn stop_sending(&mut self) -> io::Result<()> {
            self.when_stopped = Some(self.deadline);
            Ok(())
        }
    }

    #[test]
    fn hanging_up_sends_what_is_left_under_the_short_deadline() {
        let long = Instant::now() + Duration::from_secs(60);
        let mut reader = BufReader::new(Probe { deadline: long, when_stopped: None });
        hang_up(&mut reader).unwrap();
        let used = reader.get_ref().when_stopped.unwrap();
        assert!(used <= Instant::now() + HANG_UP_TIME, "{:?} left", used - Instant::now());
    }

    #[test]
    fn a_socket_timeout_is_set_again_only_when_it_has_drifted() {
        let ms = Duration::from_millis;
        assert!(drifted(Duration::ZERO, ms(5)));
        assert!(!drifted(ms(60_000), ms(59_000)));
        assert!(!drifted(ms(100), ms(95)));
        assert!(drifted(ms(100), ms(80)));
        assert!(drifted(ms(60_000), ms(30_000)));
        assert!(drifted(ms(10_000), ms(60_000)));
    }

    #[test]
    fn only_what_is_not_a_plain_client_or_not_tls_is_worth_a_line() {
        let wrapped = |e: rustls::Error| io::Error::new(ErrorKind::InvalidData, e);
        let not_tls = rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType);
        assert!(ordinary(&wrapped(not_tls)));
        let bad_certificate = rustls::Error::InvalidCertificate(
            rustls::CertificateError::BadSignature
        );
        assert!(!ordinary(&wrapped(bad_certificate)));
        assert!(!ordinary(&io::Error::new(ErrorKind::InvalidData, "something else")));
        for kind in [ErrorKind::TimedOut, ErrorKind::UnexpectedEof, ErrorKind::ConnectionReset] {
            assert!(ordinary(&io::Error::from(kind)));
        }
        assert!(!ordinary(&io::Error::from(ErrorKind::PermissionDenied)));
    }

    #[test]
    fn tls_is_version_1_3() {
        let id = identity(&["localhost"]);
        let addr = start_tls(server_config(&id), Limits::default(), None);
        let mut client = TlsClient::connect(addr, &client_config(Some(&id)));
        assert!(client.ask(FIND).contains(r#""ok":true"#));
        let version = client.reader.get_ref().conn.protocol_version();
        assert_eq!(version, Some(rustls::ProtocolVersion::TLSv1_3));
    }

    #[test]
    fn a_replaced_file_is_noticed_by_its_length_even_with_the_old_modified_time() {
        let first = identity(&["localhost"]);
        let second = identity(&["localhost", "a-much-longer-name.example.com"]);
        let dir = tls_dir("same_time");
        let (cert, key) = write_identity(&dir, &first);
        let times: Vec<_> = [&cert, &key]
            .iter()
            .map(|path| std::fs::metadata(path).unwrap().modified().unwrap())
            .collect();

        let config = tls::load_often(&cert, &key, None, None).unwrap();
        let addr = start_tls(config, Limits::default(), None);
        assert!(trusted_within_a_while(addr, &first));

        write_identity(&dir, &second);
        for (path, time) in [&cert, &key].iter().zip(times) {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        }
        assert!(trusted_within_a_while(addr, &second));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct Authority {
        pem: String,
        issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    }

    fn authority() -> Authority {
        use rcgen::{ BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose };

        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate().unwrap();
        let ca = params.self_signed(&key).unwrap();
        Authority { pem: ca.pem(), issuer: Issuer::new(params, key) }
    }

    fn client_of(
        authority: &Authority,
        serial: u64
    ) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        use rcgen::{ CertificateParams, KeyPair, SerialNumber };

        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![String::from("client")]).unwrap();
        params.serial_number = Some(SerialNumber::from(serial));
        let cert = params.signed_by(&key, &authority.issuer).unwrap();
        (cert.der().clone(), PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())))
    }

    fn revocations(authority: &Authority, revoked: &[u64]) -> String {
        use rcgen::{
            CertificateRevocationListParams,
            KeyIdMethod,
            RevocationReason,
            RevokedCertParams,
            SerialNumber,
            date_time_ymd,
        };

        let revoked_certs = revoked
            .iter()
            .map(|serial| RevokedCertParams {
                serial_number: SerialNumber::from(*serial),
                revocation_time: date_time_ymd(2024, 1, 1),
                reason_code: Some(RevocationReason::KeyCompromise),
                invalidity_date: None,
            })
            .collect();
        let list = CertificateRevocationListParams {
            this_update: date_time_ymd(2024, 1, 1),
            next_update: date_time_ymd(2099, 1, 1),
            crl_number: SerialNumber::from(1),
            issuing_distribution_point: None,
            revoked_certs,
            key_identifier_method: KeyIdMethod::Sha256,
        };
        list.signed_by(&authority.issuer).unwrap().pem().unwrap()
    }

    fn shown_certificate_gets_in(
        addr: std::net::SocketAddr,
        server: &Identity,
        client: &(CertificateDer<'static>, PrivateKeyDer<'static>)
    ) -> bool {
        let config = client_config_with_certificate(server, client.0.clone(), client.1.clone_key());
        TlsClient::connect(addr, &config).ask(FIND).contains(r#""ok":true"#)
    }

    fn eventually(mut check: impl FnMut() -> bool) -> bool {
        for _ in 0..100 {
            if check() {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn the_client_authorities_are_loaded_again_when_their_file_changes() {
        let server = identity(&["localhost"]);
        let (old, new) = (authority(), authority());
        let (from_old, from_new) = (client_of(&old, 1), client_of(&new, 1));
        let dir = tls_dir("new_ca");
        let (cert, key) = write_identity(&dir, &server);
        let ca = dir.join("ca.pem");
        std::fs::write(&ca, &old.pem).unwrap();

        let config = tls::load_often(&cert, &key, Some(&ca), None).unwrap();
        let addr = start_tls(config, Limits::default(), None);
        assert!(shown_certificate_gets_in(addr, &server, &from_old));
        assert!(!shown_certificate_gets_in(addr, &server, &from_new));

        std::fs::write(&ca, &new.pem).unwrap();
        assert!(eventually(|| shown_certificate_gets_in(addr, &server, &from_new)));
        assert!(!shown_certificate_gets_in(addr, &server, &from_old));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_revoked_client_certificate_is_refused_and_a_new_list_is_used() {
        let server = identity(&["localhost"]);
        let ca = authority();
        let (kept, revoked) = (client_of(&ca, 1), client_of(&ca, 2));
        let dir = tls_dir("revoked");
        let (cert, key) = write_identity(&dir, &server);
        let (ca_file, crl) = (dir.join("ca.pem"), dir.join("crl.pem"));
        std::fs::write(&ca_file, &ca.pem).unwrap();
        std::fs::write(&crl, revocations(&ca, &[2])).unwrap();

        let config = tls::load_often(&cert, &key, Some(&ca_file), Some(&crl)).unwrap();
        let addr = start_tls(config, Limits::default(), None);
        assert!(shown_certificate_gets_in(addr, &server, &kept));
        assert!(!shown_certificate_gets_in(addr, &server, &revoked));

        std::fs::write(&crl, revocations(&ca, &[1, 2])).unwrap();
        assert!(eventually(|| !shown_certificate_gets_in(addr, &server, &kept)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_list_of_revocations_has_to_be_usable_and_needs_authorities() {
        let server = identity(&["localhost"]);
        let ca = authority();
        let dir = tls_dir("bad_crl");
        let (cert, key) = write_identity(&dir, &server);
        let (ca_file, crl) = (dir.join("ca.pem"), dir.join("crl.pem"));
        std::fs::write(&ca_file, &ca.pem).unwrap();
        std::fs::write(&crl, revocations(&ca, &[])).unwrap();

        assert!(tls::load(&cert, &key, None, Some(&crl)).unwrap_err().contains("CLIENT_CA"));
        let missing = dir.join("nope.pem");
        assert!(
            tls::load(&cert, &key, Some(&ca_file), Some(&missing)).unwrap_err().contains("nope.pem")
        );
        let empty = dir.join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        let error = tls::load(&cert, &key, Some(&ca_file), Some(&empty)).unwrap_err();
        assert!(error.contains("no revocation list"), "{}", error);
        assert!(tls::load(&cert, &key, Some(&ca_file), Some(&crl)).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_collection_commands_are_refused_for_a_role_that_cannot_write_and_drop_database_for_one_that_is_not_admin() {
        let addr = start_with_users(
            None,
            &[
                ("boss", "boss password", Role::Admin),
                ("reader", "reader password", Role::Read),
                ("writer", "writer password", Role::ReadWrite),
            ]
        );
        let writes = [
            r#"{"cmd":"insert","collection":"u","docs":[{"a":1}]}"#,
            r#"{"cmd":"findOneAndUpdate","collection":"u","filter":{},"update":{"$set":{"a":2}}}"#,
            r#"{"cmd":"findOneAndDelete","collection":"u","filter":{}}"#,
            r#"{"cmd":"replace","collection":"u","filter":{},"doc":{"a":3}}"#,
            r#"{"cmd":"drop","collection":"u"}"#,
            r#"{"cmd":"dropDatabase"}"#,
        ];

        let mut boss = Client::connect(addr);
        assert!(login_as(&mut boss, "boss", "boss password"));
        assert!(boss.ask(INSERT).contains(r#""ok":true"#));

        let mut reader = Client::connect(addr);
        assert!(login_as(&mut reader, "reader", "reader password"));
        for line in writes {
            let reply = reader.ask(line);
            assert!(reply.contains(r#""code":"unauthorized""#), "{} gave {}", line, reply);
        }
        assert!(
            reader
                .ask(r#"{"cmd":"distinct","collection":"u","field":"a"}"#)
                .contains(r#""values":[1]"#)
        );
        assert!(reader.ask(r#"{"cmd":"listCollections"}"#).contains(r#""collections":["u"]"#));
        assert!(reader.ask(FIND).contains(r#""a":1"#));

        let mut writer = Client::connect(addr);
        assert!(login_as(&mut writer, "writer", "writer password"));
        let reply = writer.ask(writes[5]);
        assert!(
            reply.contains(r#""code":"unauthorized""#) && reply.contains("needs admin"),
            "{}",
            reply
        );
        assert!(writer.ask(writes[0]).contains(r#""ids":["#));
        assert!(writer.ask(writes[3]).contains(r#""count":1"#));
        assert!(writer.ask(writes[4]).contains(r#""dropped":true"#));
        assert!(boss.ask(FIND).contains(r#""docs":[]"#));

        assert!(boss.ask(writes[0]).contains(r#""ids":["#));
        assert!(boss.ask(writes[5]).contains(r#""dropped":1"#));
        assert!(boss.ask(r#"{"cmd":"listCollections"}"#).contains(r#""collections":[]"#));
    }

    fn raw(client: &mut Client, line: &str) -> String {
        client.stream.write_all(format!("{}\n", line).as_bytes()).unwrap();
        let mut reply = String::new();
        client.reader.read_line(&mut reply).unwrap();
        reply
    }

    #[test]
    fn use_sets_the_default_database_of_a_connection_only() {
        let addr = start();
        let mut one = Client::connect(addr);
        let mut other = Client::connect(addr);

        let reply = raw(&mut one, r#"{"cmd":"use","db":"shop"}"#);
        assert_eq!(reply.trim(), r#"{"db":"shop","ok":true}"#);
        let reply = raw(&mut one, r#"{"cmd":"insert","collection":"c","doc":{"a":1}}"#);
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
        let reply = raw(&mut one, r#"{"cmd":"count","collection":"c"}"#);
        assert!(reply.contains(r#""count":1"#), "{}", reply);

        let reply = raw(&mut other, r#"{"cmd":"count","collection":"c"}"#);
        assert!(reply.contains(r#""code":"bad_request""#), "{}", reply);
        let reply = raw(&mut other, r#"{"cmd":"count","collection":"c","db":"shop"}"#);
        assert!(reply.contains(r#""count":1"#), "{}", reply);

        let reply = raw(&mut one, r#"{"cmd":"count","collection":"c","db":"elsewhere"}"#);
        assert!(reply.contains(r#""count":0"#), "{}", reply);
        let reply = raw(&mut one, r#"{"cmd":"count","collection":"c"}"#);
        assert!(reply.contains(r#""count":1"#), "{}", reply);

        let reply = raw(&mut one, r#"{"cmd":"use","db":"second"}"#);
        assert!(reply.contains(r#""db":"second""#), "{}", reply);
        let reply = raw(&mut one, r#"{"cmd":"count","collection":"c"}"#);
        assert!(reply.contains(r#""count":0"#), "{}", reply);
    }

    #[test]
    fn use_refuses_a_bad_name_and_keeps_the_database_it_had() {
        let mut client = Client::connect(start());
        raw(&mut client, r#"{"cmd":"use","db":"shop"}"#);

        for line in [
            r#"{"cmd":"use","db":"admin"}"#,
            r#"{"cmd":"use","db":"local"}"#,
            r#"{"cmd":"use","db":"_users"}"#,
            r#"{"cmd":"use","db":""}"#,
            r#"{"cmd":"use","db":"a b"}"#,
            r#"{"cmd":"use","db":"../x"}"#,
        ] {
            let reply = raw(&mut client, line);
            assert!(reply.contains(r#""code":"invalid""#), "{} {}", line, reply);
        }
        for line in [r#"{"cmd":"use"}"#, r#"{"cmd":"use","db":5}"#] {
            let reply = raw(&mut client, line);
            assert!(reply.contains(r#""code":"bad_request""#), "{} {}", line, reply);
        }
        let reply = raw(&mut client, r#"{"cmd":"insert","collection":"c","doc":{}}"#);
        assert!(reply.contains(r#""ok":true"#), "{}", reply);
        let reply = raw(&mut client, r#"{"cmd":"listDatabases"}"#);
        assert_eq!(reply.trim(), r#"{"databases":["shop"],"ok":true}"#);

        let reply = raw(&mut client, r#"{"cmd":"insert","collection":"c","doc":{},"db":"admin"}"#);
        assert!(reply.contains(r#""code":"invalid""#), "{}", reply);
        let reply = raw(&mut client, r#"{"cmd":"find","collection":"c","db":"a/b"}"#);
        assert!(reply.contains(r#""code":"invalid""#), "{}", reply);
    }

    #[test]
    fn a_request_for_a_database_with_none_given_is_a_bad_request() {
        let mut client = Client::connect(start());
        for line in [
            r#"{"cmd":"find","collection":"c"}"#,
            r#"{"cmd":"insert","collection":"c","doc":{}}"#,
            r#"{"cmd":"listCollections"}"#,
            r#"{"cmd":"dropDatabase"}"#,
            r#"{"cmd":"compact"}"#,
        ] {
            let reply = raw(&mut client, line);
            assert!(reply.contains(r#""ok":false"#), "{}", reply);
            assert!(reply.contains(r#""code":"bad_request""#), "{} {}", line, reply);
            assert!(reply.contains("no database"), "{}", reply);
        }
        let reply = raw(&mut client, r#"{"cmd":"listDatabases"}"#);
        assert_eq!(reply.trim(), r#"{"databases":[],"ok":true}"#);
    }

    #[test]
    fn a_database_is_made_by_a_write_listed_and_dropped() {
        let mut client = Client::connect(start());
        let list = |client: &mut Client| raw(client, r#"{"cmd":"listDatabases"}"#);

        let reply = client.ask(r#"{"cmd":"find","collection":"c","db":"ghost"}"#);
        assert!(reply.contains(r#""docs":[]"#), "{}", reply);
        let reply = client.ask(r#"{"cmd":"listCollections","db":"ghost"}"#);
        assert!(reply.contains(r#""collections":[]"#), "{}", reply);
        let reply = client.ask(
            r#"{"cmd":"update","collection":"c","filter":{},"update":{"$set":{"a":1}},"db":"ghost"}"#
        );
        assert!(reply.contains(r#""count":0"#), "{}", reply);
        assert!(list(&mut client).contains(r#""databases":[]"#));

        for name in ["b", "a"] {
            let line =
                format!(r#"{{"cmd":"insert","collection":"c","doc":{{"x":1}},"db":"{}"}}"#, name);
            assert!(client.ask(&line).contains(r#""ok":true"#));
        }
        assert_eq!(list(&mut client).trim(), r#"{"databases":["a","b"],"ok":true}"#);

        let reply = client.ask(r#"{"cmd":"dropDatabase","db":"a"}"#);
        assert_eq!(reply.trim(), r#"{"dropped":1,"ok":true}"#);
        assert_eq!(list(&mut client).trim(), r#"{"databases":["b"],"ok":true}"#);
        let reply = client.ask(r#"{"cmd":"dropDatabase","db":"a"}"#);
        assert_eq!(reply.trim(), r#"{"dropped":0,"ok":true}"#);
        let reply = client.ask(r#"{"cmd":"count","collection":"c","db":"b"}"#);
        assert!(reply.contains(r#""count":1"#), "{}", reply);
        let reply = client.ask(r#"{"cmd":"count","collection":"c","db":"a"}"#);
        assert!(reply.contains(r#""count":0"#), "{}", reply);

        assert!(
            client
                .ask(r#"{"cmd":"insert","collection":"c","doc":{},"db":"a"}"#)
                .contains(r#""ok":true"#)
        );
        assert_eq!(list(&mut client).trim(), r#"{"databases":["a","b"],"ok":true}"#);
    }

    #[test]
    fn dropping_a_database_over_the_wire_deletes_its_file_and_only_that_one() {
        let dir = temp_dir("drop_wire");
        let addr = start_with(Databases::open(&dir, SyncPolicy::Group).unwrap());
        let mut client = Client::connect(addr);
        for name in ["one", "two"] {
            let line =
                format!(r#"{{"cmd":"insert","collection":"c","doc":{{"x":1}},"db":"{}"}}"#, name);
            assert!(client.ask(&line).contains(r#""ok":true"#));
        }
        assert!(dir.join("one.log").exists() && dir.join("two.log").exists());

        let reply = client.ask(r#"{"cmd":"dropDatabase","db":"one"}"#);
        assert!(reply.contains(r#""dropped":1"#), "{}", reply);
        assert!(!dir.join("one.log").exists());
        assert!(dir.join("two.log").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_databases_over_the_wire_keep_a_collection_of_the_same_name_apart() {
        let mut client = Client::connect(start());
        assert!(
            client
                .ask(r#"{"cmd":"insert","collection":"people","doc":{"n":1},"db":"one"}"#)
                .contains(r#""ok":true"#)
        );
        assert!(
            client
                .ask(r#"{"cmd":"insert","collection":"people","doc":{"n":2},"db":"one"}"#)
                .contains(r#""ok":true"#)
        );
        assert!(
            client
                .ask(r#"{"cmd":"insert","collection":"people","doc":{"n":9},"db":"two"}"#)
                .contains(r#""ok":true"#)
        );
        assert!(
            client
                .ask(r#"{"cmd":"createIndex","collection":"people","field":"n","db":"two"}"#)
                .contains(r#""ok":true"#)
        );

        let reply = client.ask(r#"{"cmd":"count","collection":"people","db":"one"}"#);
        assert!(reply.contains(r#""count":2"#), "{}", reply);
        let reply = client.ask(r#"{"cmd":"count","collection":"people","db":"two"}"#);
        assert!(reply.contains(r#""count":1"#), "{}", reply);
        let reply = client.ask(r#"{"cmd":"listIndexes","collection":"people","db":"one"}"#);
        assert!(reply.contains(r#""indexes":[]"#), "{}", reply);
        let reply = client.ask(r#"{"cmd":"listCollections","db":"two"}"#);
        assert!(reply.contains(r#""collections":["people"]"#), "{}", reply);
    }

    #[test]
    fn users_belong_to_the_server_and_need_no_database() {
        let addr = start_with_users(Some(TOKEN), &[]);
        let mut client = Client::connect(addr);
        assert!(raw(&mut client, &auth_line(TOKEN)).contains(r#""ok":true"#));

        let made =
            r#"{"cmd":"createUser","user":"boss","password":"boss password","role":"admin"}"#;
        assert!(raw(&mut client, made).contains(r#""created":true"#));
        let reply = raw(&mut client, r#"{"cmd":"users","db":"somewhere"}"#);
        assert!(reply.contains(r#""name":"boss""#), "{}", reply);
        let reply = raw(&mut client, r#"{"cmd":"users","db":"elsewhere"}"#);
        assert!(reply.contains(r#""name":"boss""#), "{}", reply);
    }

    fn binary_ask(client: &mut Binary, pairs: Vec<(&str, Value)>) -> Document {
        client.send_without_db(&request(pairs));
        client.receive().expect("the server closed the connection")
    }

    #[test]
    fn the_binary_wire_takes_a_db_in_the_request_and_use() {
        let mut client = Binary::connect(start());
        let person = |n: i64| Value::Document(request(vec![("n", Value::Int(n))]));
        let insert = |n: i64, db: Option<&'static str>| {
            let mut pairs = vec![
                ("cmd", text("insert")),
                ("collection", text("c")),
                ("doc", person(n))
            ];
            if let Some(db) = db {
                pairs.push(("db", text(db)));
            }
            pairs
        };

        let reply = binary_ask(&mut client, insert(1, None));
        assert!(
            matches!(reply.fields.get("code"), Some(Value::String(code)) if code == "bad_request")
        );

        assert!(succeeded(&binary_ask(&mut client, insert(1, Some("x")))));
        let reply = binary_ask(&mut client, vec![("cmd", text("use")), ("db", text("y"))]);
        assert!(succeeded(&reply));
        assert!(matches!(reply.fields.get("db"), Some(Value::String(db)) if db == "y"));
        assert!(succeeded(&binary_ask(&mut client, insert(2, None))));
        assert!(succeeded(&binary_ask(&mut client, insert(3, None))));

        let count = |client: &mut Binary, db: Option<&'static str>| {
            let mut pairs = vec![("cmd", text("count")), ("collection", text("c"))];
            if let Some(db) = db {
                pairs.push(("db", text(db)));
            }
            match binary_ask(client, pairs).fields.get("count") {
                Some(Value::Int(count)) => *count,
                other => panic!("no count, {}", other.is_some()),
            }
        };
        assert_eq!(count(&mut client, None), 2);
        assert_eq!(count(&mut client, Some("x")), 1);
        assert_eq!(count(&mut client, Some("y")), 2);

        let reply = binary_ask(&mut client, vec![("cmd", text("listDatabases"))]);
        let Some(Value::Array(names)) = reply.fields.get("databases") else { panic!("no list") };
        assert_eq!(names.len(), 2);
        assert!(names[0].equals(&text("x")) && names[1].equals(&text("y")));

        let reply = binary_ask(&mut client, vec![("cmd", text("dropDatabase")), ("db", text("x"))]);
        assert!(matches!(reply.fields.get("dropped"), Some(Value::Int(1))));
        assert_eq!(count(&mut client, Some("x")), 0);
    }

    fn grants(list: &[(&str, Role)]) -> Vec<Grant> {
        list.iter()
            .map(|(db, role)| Grant { db: db.to_string(), collection: None, role: *role })
            .collect()
    }

    fn scoped(db: &str, collection: &str, role: Role) -> Grant {
        Grant { db: db.to_string(), collection: Some(collection.to_string()), role }
    }

    fn grant_store(users: &[(&str, Vec<Grant>)]) -> UserStore {
        let mut store = UserStore::new();
        for (name, grants) in users {
            let user = User::with_grants(&format!("{} password", name), grants.clone()).unwrap();
            store.create_user(name, user).unwrap();
        }
        store
    }

    fn start_with_store(store: UserStore, token: Option<&str>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = token.map(String::from);
        let databases = Arc::new(Databases::memory());
        thread::spawn(move || {
            serve_with(listener, databases, store, Limits::default(), token, None)
        });
        addr
    }

    // every user has the password "<name> password"
    fn logged_in(addr: std::net::SocketAddr, name: &str) -> Client {
        let mut client = Client::connect(addr);
        assert!(login_as(&mut client, name, &format!("{} password", name)));
        client
    }

    fn on(db: &str, line: &str) -> String {
        format!(r#"{{"db":"{}",{}"#, db, &line[1..])
    }

    fn refused(reply: &str) -> bool {
        reply.contains(r#""code":"unauthorized""#)
    }

    fn worked(reply: &str) -> bool {
        reply.contains(r#""ok":true"#)
    }

    const PUT: &str = r#"{"cmd":"insert","collection":"u","doc":{"a":1}}"#;
    const GET_ALL: &str = r#"{"cmd":"find","collection":"u"}"#;

    fn grant_server() -> std::net::SocketAddr {
        let store = grant_store(
            &[
                ("boss", grants(&[("*", Role::Admin)])),
                ("shopper", grants(&[("shop", Role::ReadWrite)])),
                (
                    "auditor",
                    grants(
                        &[
                            ("shop", Role::Read),
                            ("logs", Role::Read),
                        ]
                    ),
                ),
                ("ops", grants(&[("shop", Role::Admin)])),
                ("viewer", grants(&[("*", Role::Read)])),
                (
                    "mixed",
                    grants(
                        &[
                            ("a", Role::Read),
                            ("b", Role::ReadWrite),
                            ("c", Role::Admin),
                        ]
                    ),
                ),
            ]
        );
        let addr = start_with_store(store, Some(TOKEN));
        let mut boss = logged_in(addr, "boss");
        for db in ["shop", "logs", "other"] {
            assert!(worked(&boss.ask(&on(db, PUT))));
        }
        addr
    }

    #[test]
    fn a_grant_on_one_database_does_not_reach_another_for_find_count_listcollections_use_and_insert() {
        let addr = grant_server();
        let mut shopper = logged_in(addr, "shopper");
        for line in [
            GET_ALL,
            r#"{"cmd":"count","collection":"u"}"#,
            r#"{"cmd":"listCollections"}"#,
            PUT,
        ] {
            assert!(worked(&shopper.ask(&on("shop", line))), "{}", line);
            let reply = shopper.ask(&on("other", line));
            assert!(refused(&reply), "{} gave {}", line, reply);
            assert!(reply.contains("no access"), "{}", reply);
        }
        let reply = shopper.ask(&on("other", GET_ALL));
        assert!(!reply.contains(r#""a":1"#), "{}", reply);

        assert!(refused(&shopper.ask(r#"{"cmd":"use","db":"other"}"#)));
        let reply = raw(&mut shopper, GET_ALL);
        assert!(reply.contains("no database"), "a refused use must not select one: {}", reply);
        assert!(worked(&shopper.ask(r#"{"cmd":"use","db":"shop"}"#)));
        assert!(worked(&shopper.ask(r#"{"cmd":"find","collection":"u","db":"shop"}"#)));
        let reply = shopper.ask(r#"{"cmd":"find","collection":"u","db":"other"}"#);
        assert!(refused(&reply), "{}", reply);
        assert!(refused(&shopper.ask(r#"{"cmd":"use","db":"never_made"}"#)));
        assert!(worked(&raw(&mut shopper, GET_ALL)));
    }

    #[test]
    fn a_grant_on_every_database_reaches_all_of_them_and_a_read_one_does_not_write() {
        let addr = grant_server();
        let mut viewer = logged_in(addr, "viewer");
        for db in ["shop", "logs", "other", "not_there_yet"] {
            assert!(worked(&viewer.ask(&on(db, GET_ALL))), "{}", db);
            assert!(worked(&viewer.ask(&format!(r#"{{"cmd":"use","db":"{}"}}"#, db))), "{}", db);
            assert!(refused(&viewer.ask(&on(db, PUT))), "{}", db);
        }
    }

    #[test]
    fn an_out_or_merge_needs_write_access_to_both_databases_and_writes_to_the_other_one() {
        let addr = grant_server();
        let out = |target: &str|
            format!(
                r#"{{"cmd":"aggregate","collection":"u","pipeline":[{{"$out":{}}}]}}"#,
                target
            );
        let merge = |target: &str|
            format!(
                r#"{{"cmd":"aggregate","collection":"u","pipeline":[{{"$merge":{{"into":{},"whenMatched":"keepExisting"}}}}]}}"#,
                target
            );
        let to = |db: &str| format!(r#"{{"db":"{}","coll":"copy"}}"#, db);

        let mut shopper = logged_in(addr, "shopper");
        let reply = shopper.ask(&on("shop", &out(r#""copy""#)));
        assert!(worked(&reply) && reply.contains(r#""count":1"#), "{}", reply);
        assert!(worked(&shopper.ask(&on("shop", &out(&to("shop"))))));
        assert!(refused(&shopper.ask(&on("shop", &out(&to("logs"))))));
        assert!(refused(&shopper.ask(&on("shop", &merge(&to("logs"))))));
        assert!(refused(&shopper.ask(&on("logs", &out(r#""copy""#)))));

        let mut auditor = logged_in(addr, "auditor");
        assert!(refused(&auditor.ask(&on("shop", &out(r#""copy""#)))));
        assert!(refused(&auditor.ask(&on("shop", &out(&to("logs"))))));
        assert!(worked(&auditor.ask(&on("shop", GET_ALL))));

        let mut mixed = logged_in(addr, "mixed");
        // the source only has to be read, the write is the target's
        assert!(worked(&mixed.ask(&on("a", &out(&to("b"))))));
        assert!(refused(&mixed.ask(&on("b", &out(&to("a"))))));
        let reply = mixed.ask(&on("b", &out(&to("c"))));
        assert!(worked(&reply) && reply.contains(r#""count":0"#), "{}", reply);

        let mut boss = logged_in(addr, "boss");
        let reply = boss.ask(&on("shop", &out(&to("other"))));
        assert!(worked(&reply) && reply.contains(r#""count":1"#), "{}", reply);
        let reply = boss.ask(&on("other", r#"{"cmd":"find","collection":"copy"}"#));
        assert!(reply.contains(r#""a":1"#), "{}", reply);
        let reply = boss.ask(&on("shop", &out(&to("fresh"))));
        assert!(worked(&reply), "{}", reply);
        let reply = boss.ask(&on("fresh", r#"{"cmd":"count","collection":"copy"}"#));
        assert!(reply.contains(r#""count":1"#), "{}", reply);
        let reply = boss.ask(&on("shop", &merge(&to("other"))));
        assert!(worked(&reply) && reply.contains(r#""count":0"#), "{}", reply);
        let reply = boss.ask(&on("shop", &out(r#"{"db":"admin","coll":"x"}"#)));
        assert!(reply.contains("invalid"), "{}", reply);
    }

    #[test]
    fn read_readwrite_and_admin_grants_each_allow_their_commands_on_their_own_database_only() {
        let addr = grant_server();
        let mut mixed = logged_in(addr, "mixed");
        // read on a, readWrite on b, admin on c, and what each command takes. dropDatabase goes last
        let granted = [
            ("a", Role::Read),
            ("b", Role::ReadWrite),
            ("c", Role::Admin),
        ];
        let commands = [
            (r#"{"cmd":"find","collection":"u"}"#, Role::Read),
            (r#"{"cmd":"count","collection":"u"}"#, Role::Read),
            (r#"{"cmd":"distinct","collection":"u","field":"a"}"#, Role::Read),
            (r#"{"cmd":"listCollections"}"#, Role::Read),
            (r#"{"cmd":"listIndexes","collection":"u"}"#, Role::Read),
            (r#"{"cmd":"insert","collection":"u","doc":{"a":1}}"#, Role::ReadWrite),
            (
                r#"{"cmd":"update","collection":"u","filter":{},"update":{"$set":{"a":2}}}"#,
                Role::ReadWrite,
            ),
            (r#"{"cmd":"delete","collection":"u","filter":{"a":99}}"#, Role::ReadWrite),
            (r#"{"cmd":"createIndex","collection":"u","field":"a"}"#, Role::ReadWrite),
            (r#"{"cmd":"dropIndex","collection":"u","field":"a"}"#, Role::ReadWrite),
            (r#"{"cmd":"drop","collection":"u"}"#, Role::ReadWrite),
            (r#"{"cmd":"compact"}"#, Role::Admin),
            (r#"{"cmd":"dropDatabase"}"#, Role::Admin),
        ];
        for (line, needs) in commands {
            for (db, role) in granted {
                let reply = mixed.ask(&on(db, line));
                if role >= needs {
                    // a database in memory has no log to compact
                    let compacting = line.contains("compact");
                    assert!(worked(&reply) || compacting, "{} on {} gave {}", line, db, reply);
                    assert!(!refused(&reply), "{} on {} gave {}", line, db, reply);
                } else {
                    assert!(refused(&reply), "{} on {} gave {}", line, db, reply);
                    assert!(reply.contains(role.name()), "{}", reply);
                }
            }
        }
        let mut boss = logged_in(addr, "boss");
        assert!(worked(&boss.ask(&on("a", PUT))));
        assert!(refused(&mixed.ask(&on("a", r#"{"cmd":"dropDatabase"}"#))));
        assert!(boss.ask(&on("a", GET_ALL)).contains(r#""a":1"#));
        assert!(
            boss
                .ask(r#"{"cmd":"listDatabases"}"#)
                .contains(r#""databases":["a","b","logs","other","shop"]"#)
        );
    }

    #[test]
    fn listdatabases_shows_only_the_databases_with_a_grant_and_everything_for_a_star_grant_or_the_token() {
        let addr = grant_server();
        let list = r#"{"cmd":"listDatabases"}"#;
        let all = r#""databases":["logs","other","shop"]"#;

        assert!(logged_in(addr, "shopper").ask(list).contains(r#""databases":["shop"]"#));
        assert!(logged_in(addr, "auditor").ask(list).contains(r#""databases":["logs","shop"]"#));
        assert!(logged_in(addr, "ops").ask(list).contains(r#""databases":["shop"]"#));
        assert!(logged_in(addr, "viewer").ask(list).contains(all));
        assert!(logged_in(addr, "boss").ask(list).contains(all));
        assert!(logged_in(addr, "mixed").ask(list).contains(r#""databases":[]"#));
        let mut token = Client::connect(addr);
        assert!(worked(&token.ask(&auth_line(TOKEN))));
        assert!(token.ask(list).contains(all));
    }

    #[test]
    fn createuser_updateuser_dropuser_and_users_need_admin_on_every_database() {
        let addr = grant_server();
        let make =
            r#"{"cmd":"createUser","user":"zed","password":"zed password","grants":[{"db":"shop","role":"read"}]}"#;
        let change =
            r#"{"cmd":"updateUser","user":"shopper","grants":[{"db":"*","role":"admin"}]}"#;
        let drop = r#"{"cmd":"dropUser","user":"shopper"}"#;
        let list = r#"{"cmd":"users"}"#;

        for name in ["ops", "viewer", "shopper", "mixed"] {
            let mut client = logged_in(addr, name);
            for line in [make, change, drop, list] {
                for line in [line.to_string(), on("shop", line)] {
                    let reply = client.ask(&line);
                    assert!(refused(&reply), "{} with {} gave {}", name, line, reply);
                    assert!(reply.contains("needs admin on all databases"), "{}", reply);
                }
            }
        }
        let mut boss = logged_in(addr, "boss");
        assert!(boss.ask(list).contains(r#""name":"shopper""#));
        assert!(worked(&boss.ask(make)));
        let mut token = Client::connect(addr);
        assert!(worked(&token.ask(&auth_line(TOKEN))));
        assert!(token.ask(r#"{"cmd":"dropUser","user":"zed"}"#).contains(r#""dropped":true"#));

        let mut ops = logged_in(addr, "ops");
        assert!(!refused(&ops.ask(&on("shop", r#"{"cmd":"compact"}"#))));
        assert!(refused(&ops.ask(&on("logs", r#"{"cmd":"compact"}"#))));
    }

    #[test]
    fn the_role_shorthand_is_one_grant_on_every_database_and_grants_are_checked() {
        let addr = grant_server();
        let mut boss = logged_in(addr, "boss");
        let make = |name: &str, rest: &str| {
            format!(
                r#"{{"cmd":"createUser","user":"{}","password":"{} password",{}}}"#,
                name,
                name,
                rest
            )
        };

        assert!(worked(&boss.ask(&make("old", r#""role":"readWrite""#))));
        let two = r#""grants":[{"db":"logs","role":"read"},{"db":"shop","role":"readWrite"}]"#;
        assert!(worked(&boss.ask(&make("new", two))));
        let star_and_one = r#""grants":[{"db":"*","role":"read"},{"db":"shop","role":"admin"}]"#;
        assert!(worked(&boss.ask(&make("both", star_and_one))));
        let listing = boss.ask(r#"{"cmd":"users"}"#);
        assert!(
            listing.contains(
                r#"{"grants":[{"db":"*","role":"readWrite"}],"name":"old","role":"readWrite"}"#
            ),
            "{}",
            listing
        );
        assert!(
            listing.contains(
                r#"{"grants":[{"db":"logs","role":"read"},{"db":"shop","role":"readWrite"}],"name":"new"}"#
            ),
            "{}",
            listing
        );
        assert!(listing.contains(r#","name":"both"}"#), "{}", listing);

        let mut old = logged_in(addr, "old");
        assert!(worked(&old.ask(&on("other", PUT))));
        let mut new = logged_in(addr, "new");
        assert!(worked(&new.ask(&on("shop", PUT))));
        assert!(worked(&new.ask(&on("logs", GET_ALL))));
        assert!(refused(&new.ask(&on("logs", PUT))));
        assert!(refused(&new.ask(&on("other", GET_ALL))));
        // the strongest of the grants that match counts
        let mut both = logged_in(addr, "both");
        assert!(worked(&both.ask(&on("other", GET_ALL))));
        assert!(refused(&both.ask(&on("other", PUT))));
        assert!(!refused(&both.ask(&on("shop", r#"{"cmd":"compact"}"#))));

        let bad = [
            (r#""role":"read","grants":[{"db":"shop","role":"read"}]"#, "bad_request"),
            (r#""grants":[]"#, "invalid"),
            (r#""grants":"shop""#, "bad_request"),
            (r#""grants":["shop"]"#, "bad_request"),
            (r#""grants":[{"db":"shop"}]"#, "bad_request"),
            (r#""grants":[{"role":"read"}]"#, "bad_request"),
            (r#""grants":[{"db":"shop","role":"root"}]"#, "bad_request"),
            (r#""grants":[{"db":"a b","role":"read"}]"#, "invalid"),
            (r#""grants":[{"db":"","role":"read"}]"#, "invalid"),
            (r#""grants":[{"db":"admin","role":"read"}]"#, "invalid"),
            (r#""grants":[{"db":"shop","role":"read"},{"db":"shop","role":"admin"}]"#, "invalid"),
            (r#""grants":[{"db":"*","role":"read"},{"db":"*","role":"read"}]"#, "invalid"),
            (r#""x":1"#, "bad_request"),
        ];
        for (rest, code) in bad {
            let reply = boss.ask(&make("bad", rest));
            assert!(reply.contains(&format!(r#""code":"{}""#, code)), "{} gave {}", rest, reply);
        }
        assert!(!boss.ask(r#"{"cmd":"users"}"#).contains(r#""name":"bad""#));
    }

    #[test]
    fn updateuser_changes_the_grants_and_ends_the_connections_that_had_the_old_ones() {
        let addr = grant_server();
        let mut boss = logged_in(addr, "boss");
        let mut shopper = logged_in(addr, "shopper");
        assert!(worked(&shopper.ask(&on("shop", GET_ALL))));
        assert!(refused(&shopper.ask(&on("logs", GET_ALL))));

        let change =
            r#"{"cmd":"updateUser","user":"shopper","grants":[{"db":"logs","role":"read"}]}"#;
        assert!(boss.ask(change).contains(r#""updated":true"#));
        let reply = shopper.ask(&on("shop", GET_ALL));
        assert!(reply.contains("log in again"), "{}", reply);
        assert_eq!(shopper.ask(GET_ALL), "");

        let mut shopper = logged_in(addr, "shopper");
        assert!(worked(&shopper.ask(&on("logs", GET_ALL))));
        assert!(refused(&shopper.ask(&on("logs", PUT))));
        assert!(refused(&shopper.ask(&on("shop", GET_ALL))));
        assert!(refused(&shopper.ask(r#"{"cmd":"use","db":"shop"}"#)));
        assert!(shopper.ask(r#"{"cmd":"listDatabases"}"#).contains(r#""databases":["logs"]"#));

        let shorthand = r#"{"cmd":"updateUser","user":"shopper","role":"read"}"#;
        assert!(boss.ask(shorthand).contains(r#""updated":true"#));
        let mut shopper = logged_in(addr, "shopper");
        assert!(worked(&shopper.ask(&on("other", GET_ALL))));
        assert!(refused(&shopper.ask(&on("other", PUT))));

        let password = r#"{"cmd":"updateUser","user":"shopper","password":"shopper new password"}"#;
        assert!(boss.ask(password).contains(r#""updated":true"#));
        let mut shopper = Client::connect(addr);
        assert!(login_as(&mut shopper, "shopper", "shopper new password"));
        assert!(worked(&shopper.ask(&on("other", GET_ALL))));

        let demote =
            r#"{"cmd":"updateUser","user":"boss","grants":[{"db":"shop","role":"admin"}]}"#;
        let reply = boss.ask(demote);
        assert!(reply.contains(r#""code":"invalid""#), "{}", reply);
        assert!(worked(&boss.ask(&on("logs", GET_ALL))));
    }

    fn collection_server() -> std::net::SocketAddr {
        let store = grant_store(
            &[
                ("boss", grants(&[("*", Role::Admin)])),
                ("clerk", vec![scoped("shop", "orders", Role::ReadWrite)]),
                ("viewer", vec![scoped("shop", "orders", Role::Read)]),
                (
                    "limited",
                    vec![
                        Grant { db: "shop".to_string(), collection: None, role: Role::ReadWrite },
                        scoped("shop", "secrets", Role::Read)
                    ],
                ),
                (
                    "joiner",
                    vec![
                        scoped("shop", "orders", Role::Read),
                        scoped("shop", "people", Role::Read)
                    ],
                ),
                (
                    "copier",
                    vec![
                        Grant { db: "shop".to_string(), collection: None, role: Role::Read },
                        scoped("shop", "copy", Role::ReadWrite)
                    ],
                ),
            ]
        );
        let addr = start_with_store(store, Some(TOKEN));
        let mut boss = logged_in(addr, "boss");
        for collection in ["orders", "secrets", "people", "other"] {
            let line = in_collection("insert", collection);
            assert!(worked(&boss.ask(&on("shop", &line))));
        }
        addr
    }

    fn in_collection(command: &str, collection: &str) -> String {
        let more = match command {
            "insert" => r#","doc":{"a":2}"#,
            "delete" => r#","filter":{"a":2}"#,
            "distinct" | "createIndex" => r#","field":"a""#,
            "update" => r#","filter":{},"update":{"$set":{"a":3}}"#,
            "aggregate" => r#","pipeline":[]"#,
            "get" => r#","id":{"$oid":"000000000000000000000000"}"#,
            _ => "",
        };
        format!(r#"{{"cmd":"{}","collection":"{}"{}}}"#, command, collection, more)
    }

    #[test]
    fn a_grant_on_one_collection_reaches_that_collection_and_no_other() {
        let addr = collection_server();
        let mut clerk = logged_in(addr, "clerk");
        let allowed = ["find", "count", "insert", "update", "delete", "listIndexes", "createIndex"];
        for command in allowed {
            let line = in_collection(command, "orders");
            assert!(worked(&clerk.ask(&on("shop", &line))), "{}", line);
        }
        let all = [
            "find",
            "count",
            "insert",
            "update",
            "delete",
            "drop",
            "listIndexes",
            "distinct",
            "createIndex",
            "aggregate",
            "get",
        ];
        for command in all {
            let line = in_collection(command, "secrets");
            let reply = clerk.ask(&on("shop", &line));
            assert!(refused(&reply), "{} gave {}", line, reply);
            assert!(reply.contains("no access to that collection"), "{}", reply);
        }
        assert!(refused(&clerk.ask(&on("logs", &in_collection("find", "orders")))));
        // nothing here is a collection, so a grant on one is not enough
        for line in [
            r#"{"cmd":"listCollections"}"#,
            r#"{"cmd":"compact"}"#,
            r#"{"cmd":"dropDatabase"}"#,
        ] {
            assert!(refused(&clerk.ask(&on("shop", line))), "{}", line);
        }

        assert!(worked(&clerk.ask(r#"{"cmd":"use","db":"shop"}"#)));
        assert!(worked(&raw(&mut clerk, &in_collection("find", "orders"))));
        assert!(refused(&raw(&mut clerk, &in_collection("find", "people"))));
        assert!(refused(&clerk.ask(r#"{"cmd":"use","db":"logs"}"#)));
        assert!(clerk.ask(r#"{"cmd":"listDatabases"}"#).contains(r#""databases":["shop"]"#));
        assert!(worked(&clerk.ask(&on("shop", &in_collection("drop", "orders")))));
    }

    #[test]
    fn a_read_grant_on_a_collection_does_not_write_to_it() {
        let addr = collection_server();
        let mut viewer = logged_in(addr, "viewer");
        assert!(worked(&viewer.ask(&on("shop", &in_collection("find", "orders")))));
        for command in ["insert", "delete", "drop"] {
            let reply = viewer.ask(&on("shop", &in_collection(command, "orders")));
            assert!(refused(&reply), "{} gave {}", command, reply);
            assert!(reply.contains("needs readWrite"), "{}", reply);
        }
        assert!(refused(&viewer.ask(&on("shop", &in_collection("find", "people")))));
    }

    #[test]
    fn a_collection_grant_takes_the_place_of_the_database_grant_for_its_collection() {
        let addr = collection_server();
        let mut limited = logged_in(addr, "limited");
        assert!(worked(&limited.ask(&on("shop", &in_collection("insert", "orders")))));
        assert!(worked(&limited.ask(&on("shop", &in_collection("find", "secrets")))));
        let reply = limited.ask(&on("shop", &in_collection("insert", "secrets")));
        assert!(refused(&reply) && reply.contains("needs readWrite"), "{}", reply);
        assert!(refused(&limited.ask(&on("shop", &in_collection("drop", "secrets")))));
        assert!(worked(&limited.ask(&on("shop", r#"{"cmd":"listCollections"}"#))));
    }

    #[test]
    fn a_lookup_needs_a_grant_on_the_collection_it_reads_from() {
        let addr = collection_server();
        let join = |from: &str| {
            format!(
                r#"{{"cmd":"aggregate","collection":"orders","pipeline":[{{"$lookup":{{"from":"{}","localField":"a","foreignField":"a","as":"x"}}}}]}}"#,
                from
            )
        };
        let mut clerk = logged_in(addr, "clerk");
        assert!(worked(&clerk.ask(&on("shop", &join("orders")))));
        let reply = clerk.ask(&on("shop", &join("secrets")));
        assert!(refused(&reply), "{}", reply);
        assert!(!reply.contains(r#""a":2"#), "{}", reply);

        let mut joiner = logged_in(addr, "joiner");
        let reply = joiner.ask(&on("shop", &join("people")));
        assert!(worked(&reply) && reply.contains(r#""x":[{"#), "{}", reply);
        assert!(refused(&joiner.ask(&on("shop", &join("secrets")))));
    }

    #[test]
    fn every_stage_that_reads_another_collection_needs_a_grant_on_it() {
        let addr = collection_server();
        let plain = |from: &str| {
            format!(r#"{{"$lookup":{{"from":"{}","localField":"a","foreignField":"a","as":"x"}}}}"#, from)
        };
        let piped = |from: &str| {
            format!(r#"{{"$lookup":{{"from":"{}","let":{{"v":"$a"}},"pipeline":[{{"$match":{{"$expr":{{"$eq":["$a","$$v"]}}}}}}],"as":"x"}}}}"#, from)
        };
        let bare = |from: &str| format!(r#"{{"$lookup":{{"from":"{}","pipeline":[],"as":"x"}}}}"#, from);
        let graph = |from: &str| {
            format!(r#"{{"$graphLookup":{{"from":"{}","startWith":"$a","connectFromField":"a","connectToField":"a","as":"x"}}}}"#, from)
        };
        let faceted = |from: &str| format!(r#"{{"$facet":{{"f":[{}]}}}}"#, plain(from));
        let nested = |from: &str| {
            format!(r#"{{"$lookup":{{"from":"orders","pipeline":[{}],"as":"y"}}}}"#, plain(from))
        };
        let facet_nested = |from: &str| format!(r#"{{"$facet":{{"f":[{}]}}}}"#, nested(from));
        let stages: [&dyn Fn(&str) -> String; 7] = [
            &plain,
            &piped,
            &bare,
            &graph,
            &faceted,
            &nested,
            &facet_nested,
        ];
        let run = |stage: String| {
            format!(r#"{{"cmd":"aggregate","collection":"orders","pipeline":[{}]}}"#, stage)
        };
        let mut clerk = logged_in(addr, "clerk");
        for (at, stage) in stages.iter().enumerate() {
            assert!(worked(&clerk.ask(&on("shop", &run(stage("orders"))))), "stage {} on orders", at);
            let reply = clerk.ask(&on("shop", &run(stage("secrets"))));
            assert!(refused(&reply), "stage {} on secrets gave {}", at, reply);
            assert!(!reply.contains(r#""a":2"#), "{}", reply);
        }
        let mut joiner = logged_in(addr, "joiner");
        for (at, stage) in stages.iter().enumerate() {
            let reply = joiner.ask(&on("shop", &run(stage("people"))));
            assert!(worked(&reply) && reply.contains(r#""a":2"#), "stage {} gave {}", at, reply);
            assert!(refused(&joiner.ask(&on("shop", &run(stage("secrets"))))), "stage {}", at);
        }
    }

    #[test]
    fn an_out_or_merge_needs_write_on_its_collection_even_when_it_names_the_database() {
        let addr = collection_server();
        let out = |target: &str| {
            format!(r#"{{"cmd":"aggregate","collection":"orders","pipeline":[{{"$out":{}}}]}}"#, target)
        };
        let merge = |target: &str| {
            format!(r#"{{"cmd":"aggregate","collection":"orders","pipeline":[{{"$merge":{{"into":{}}}}}]}}"#, target)
        };
        let to = |coll: &str| format!(r#"{{"db":"shop","coll":"{}"}}"#, coll);

        let mut clerk = logged_in(addr, "clerk");
        assert!(worked(&clerk.ask(&on("shop", &out(&to("orders"))))));
        for line in [out(r#""secrets""#), out(&to("secrets")), merge(r#""secrets""#), merge(&to("secrets"))] {
            let reply = clerk.ask(&on("shop", &line));
            assert!(refused(&reply), "{} gave {}", line, reply);
        }
        let mut boss = logged_in(addr, "boss");
        let reply = boss.ask(&on("shop", &in_collection("find", "secrets")));
        assert!(reply.contains(r#""a":2"#) && !reply.contains(r#""docs":[]"#), "{}", reply);

        let mut viewer = logged_in(addr, "viewer");
        assert!(refused(&viewer.ask(&on("shop", &out(&to("orders"))))));
        assert!(refused(&viewer.ask(&on("shop", &out(r#""orders""#)))));

        let mut copier = logged_in(addr, "copier");
        let from_orders = |target: &str| on("shop", &out(target));
        assert!(worked(&copier.ask(&from_orders(&to("copy")))));
        assert!(worked(&copier.ask(&from_orders(r#""copy""#))));
        assert!(refused(&copier.ask(&from_orders(&to("orders")))));
        assert!(refused(&copier.ask(&from_orders(r#""orders""#))));
    }

    #[test]
    fn collection_grants_are_made_listed_and_changed_through_the_wire() {
        let addr = collection_server();
        let mut boss = logged_in(addr, "boss");
        let make = r#"{"cmd":"createUser","user":"temp","password":"temp password","grants":[{"db":"shop","collection":"orders","role":"read"}]}"#;
        assert!(worked(&boss.ask(make)));
        let listing = boss.ask(r#"{"cmd":"users"}"#);
        assert!(
            listing.contains(
                r#"{"grants":[{"collection":"orders","db":"shop","role":"read"}],"name":"temp"}"#
            ),
            "{}",
            listing
        );
        let mut temp = logged_in(addr, "temp");
        assert!(worked(&temp.ask(&on("shop", &in_collection("find", "orders")))));
        assert!(refused(&temp.ask(&on("shop", &in_collection("find", "people")))));

        let change = r#"{"cmd":"updateUser","user":"temp","grants":[{"db":"shop","collection":"people","role":"read"}]}"#;
        assert!(worked(&boss.ask(change)));
        let reply = temp.ask(&on("shop", &in_collection("find", "orders")));
        assert!(reply.contains("log in again"), "{}", reply);
        assert_eq!(temp.ask(GET_ALL), "");
        let mut temp = logged_in(addr, "temp");
        assert!(refused(&temp.ask(&on("shop", &in_collection("find", "orders")))));
        assert!(worked(&temp.ask(&on("shop", &in_collection("find", "people")))));

        let to_db = r#"{"cmd":"updateUser","user":"temp","grants":[{"db":"shop","role":"read"}]}"#;
        assert!(worked(&boss.ask(to_db)));
        let reply = temp.ask(&on("shop", &in_collection("find", "people")));
        assert!(reply.contains("log in again"), "{}", reply);
        assert_eq!(temp.ask(GET_ALL), "");
        let mut temp = logged_in(addr, "temp");
        assert!(worked(&temp.ask(&on("shop", &in_collection("find", "orders")))));
    }

    #[test]
    fn a_dropped_user_with_collection_grants_loses_the_connection_too() {
        let addr = collection_server();
        let mut boss = logged_in(addr, "boss");
        let mut clerk = logged_in(addr, "clerk");
        assert!(worked(&clerk.ask(&on("shop", &in_collection("find", "orders")))));
        assert!(boss.ask(r#"{"cmd":"dropUser","user":"clerk"}"#).contains(r#""dropped":true"#));
        let reply = clerk.ask(&on("shop", &in_collection("find", "orders")));
        assert!(reply.contains("log in again"), "{}", reply);
        assert_eq!(clerk.ask(GET_ALL), "");
        assert!(!login_as(&mut Client::connect(addr), "clerk", "clerk password"));
    }

    #[test]
    fn collection_grants_are_what_they_were_after_a_restart() {
        let dir = temp_dir("collection_grants_restart");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(databases::USERS_LOG);
        {
            let mut store = UserStore::open(&path).unwrap();
            put_user_lines(
                &mut store,
                &[
                    r#"{"cmd":"createUser","user":"boss","password":"boss password","role":"admin"}"#,
                    r#"{"cmd":"createUser","user":"amy","password":"amy password","grants":[{"db":"shop","collection":"orders","role":"readWrite"}]}"#,
                ]
            );
        }
        let addr = start_with_store(UserStore::open(&path).unwrap(), None);
        let mut amy = logged_in(addr, "amy");
        assert!(worked(&amy.ask(&on("shop", &in_collection("insert", "orders")))));
        assert!(refused(&amy.ask(&on("shop", &in_collection("find", "people")))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn put_user_lines(store: &mut UserStore, lines: &[&str]) {
        for line in lines {
            let Ok(Call { request, .. }) = Call::parse(line) else { panic!("{}", line) };
            let keys = request.keys();
            let reply = write_users(store, request, keys);
            assert!(matches!(reply.fields.get("ok"), Some(Value::Bool(true))), "{}", line);
        }
    }

    #[test]
    fn grants_and_a_dropped_user_are_what_they_were_after_a_restart() {
        let dir = temp_dir("grants_restart");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(databases::USERS_LOG);
        {
            let mut store = UserStore::open(&path).unwrap();
            put_user_lines(
                &mut store,
                &[
                    r#"{"cmd":"createUser","user":"boss","password":"boss password","role":"admin"}"#,
                    r#"{"cmd":"createUser","user":"zed","password":"zed password","grants":[{"db":"shop","role":"admin"}]}"#,
                    r#"{"cmd":"createUser","user":"amy","password":"amy password","grants":[{"db":"shop","role":"read"}]}"#,
                    r#"{"cmd":"updateUser","user":"amy","grants":[{"db":"logs","role":"readWrite"},{"db":"shop","role":"read"}]}"#,
                    r#"{"cmd":"dropUser","user":"zed"}"#,
                ]
            );
        }
        let addr = start_with_store(UserStore::open(&path).unwrap(), None);

        assert!(!login_as(&mut Client::connect(addr), "zed", "zed password"));
        let mut amy = logged_in(addr, "amy");
        assert!(worked(&amy.ask(&on("logs", PUT))));
        assert!(worked(&amy.ask(&on("shop", GET_ALL))));
        assert!(refused(&amy.ask(&on("shop", PUT))));
        assert!(refused(&amy.ask(&on("other", GET_ALL))));
        let mut boss = logged_in(addr, "boss");
        let listing = boss.ask(r#"{"cmd":"users"}"#);
        assert!(!listing.contains("zed"), "{}", listing);
        assert!(listing.contains(r#"{"db":"logs","role":"readWrite"}"#), "{}", listing);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_users_log_from_before_grants_logs_everyone_in_with_a_grant_on_every_database() {
        let dir = temp_dir("old_users_log");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(databases::USERS_LOG);
        std::fs::write(&path, include_bytes!("../users/fixtures/old_users.bin")).unwrap();
        let addr = start_with_store(UserStore::open(&path).unwrap(), None);

        assert!(!login_as(&mut Client::connect(addr), "gone", "gone password"));
        assert!(!login_as(&mut Client::connect(addr), "reader", "wrong password"));
        let mut boss = logged_in(addr, "boss");
        let mut writer = logged_in(addr, "writer");
        let mut reader = logged_in(addr, "reader");
        for db in ["shop", "logs"] {
            assert!(worked(&boss.ask(&on(db, PUT))));
            assert!(worked(&writer.ask(&on(db, PUT))));
            assert!(worked(&reader.ask(&on(db, GET_ALL))));
            assert!(refused(&reader.ask(&on(db, PUT))));
            assert!(refused(&writer.ask(&on(db, r#"{"cmd":"compact"}"#))));
        }
        assert!(refused(&writer.ask(r#"{"cmd":"users"}"#)));
        let listing = boss.ask(r#"{"cmd":"users"}"#);
        assert!(
            listing.contains(
                r#"{"grants":[{"db":"*","role":"read"}],"name":"reader","role":"read"}"#
            ),
            "{}",
            listing
        );
        assert!(listing.contains(r#""name":"writer","role":"readWrite""#), "{}", listing);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_binary_wire_checks_grants_too() {
        let addr = grant_server();
        let mut boss = Binary::connect(addr);
        let login = |client: &mut Binary, name: &str| {
            let first = format!("n,,n={},r=clientnonce0123", name);
            let reply = binary_ask(
                client,
                vec![("cmd", text("scramStart")), ("payload", text(&first))]
            );
            let Some(Value::String(server_first)) = reply.fields.get("payload") else {
                panic!("no payload")
            };
            let (last, _) = scram::client_final(
                &format!("{} password", name),
                &first,
                server_first
            );
            let reply = binary_ask(
                client,
                vec![("cmd", text("scramFinish")), ("payload", text(&last))]
            );
            assert!(succeeded(&reply));
        };
        login(&mut boss, "boss");
        let grants = Value::Array(
            vec![
                Value::Document(request(vec![("db", text("shop")), ("role", text("readWrite"))])),
                Value::Document(request(vec![("db", text("logs")), ("role", text("read"))]))
            ]
        );
        let reply = binary_ask(
            &mut boss,
            vec![
                ("cmd", text("createUser")),
                ("user", text("bin")),
                ("password", text("bin password")),
                ("grants", grants)
            ]
        );
        assert!(succeeded(&reply));

        let mut bin = Binary::connect(addr);
        login(&mut bin, "bin");
        let ask = |client: &mut Binary, cmd: &str, db: &str| {
            let mut pairs = vec![("cmd", text(cmd)), ("db", text(db)), ("collection", text("u"))];
            if cmd == "insert" {
                pairs.push(("doc", Value::Document(request(vec![("a", Value::Int(1))]))));
            }
            binary_ask(client, pairs)
        };
        assert!(succeeded(&ask(&mut bin, "insert", "shop")));
        assert!(succeeded(&ask(&mut bin, "find", "logs")));
        for (cmd, db) in [
            ("insert", "logs"),
            ("find", "other"),
            ("insert", "other"),
        ] {
            let reply = ask(&mut bin, cmd, db);
            assert!(
                matches!(reply.fields.get("code"), Some(Value::String(code)) if code == "unauthorized"),
                "{} on {}",
                cmd,
                db
            );
        }
        let reply = binary_ask(&mut bin, vec![("cmd", text("use")), ("db", text("other"))]);
        assert!(!succeeded(&reply));
        let reply = binary_ask(&mut bin, vec![("cmd", text("listDatabases"))]);
        let Some(Value::Array(names)) = reply.fields.get("databases") else { panic!("no list") };
        assert_eq!(names.len(), 2);
        assert!(names[0].equals(&text("logs")) && names[1].equals(&text("shop")));
        let reply = binary_ask(&mut bin, vec![("cmd", text("users"))]);
        assert!(!succeeded(&reply));
    }

    mod transaction;
    mod watch;
}
