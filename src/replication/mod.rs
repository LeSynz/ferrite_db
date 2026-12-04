use std::collections::HashMap;
use std::io::{ self, Read };
use std::sync::atomic::{ AtomicBool, AtomicU64, Ordering };
use std::sync::{ Arc, Mutex, MutexGuard, RwLock };
use std::time::Instant;

use crate::document::document::Document;
use crate::document::value::Value;
use crate::engine::databases::{ Databases, USERS_LOG_NAME };
use crate::users::store::UserStore;

pub mod follower;

// the most a frame may hold, a record can't be bigger than a transaction
const MAX_FRAME: usize = 256 << 20;

const NAMES: u8 = 1;
const RESET: u8 = 2;
const RECORDS: u8 = 3;
const DROP: u8 = 4;
const BEAT: u8 = 5;

// What a leader sends after it has answered `replicate`: u32 length, then the frame
pub enum Frame {
    // every database the leader has, sent first, so the follower can drop what the leader doesn't have
    Names(Vec<String>),
    // this log starts again from nothing, because it was rewritten on the leader or the follower is not on it
    Reset(String),
    // whole records of a log, byte for byte as the leader has them. `end` is where the leader's log ends
    Records {
        name: String,
        start: u64,
        end: u64,
        bytes: Vec<u8>,
    },
    Drop(String),
    // so a follower can tell a quiet leader from a dead one
    Beat,
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    out.push(name.len() as u8);
    out.extend_from_slice(name.as_bytes());
}

pub fn encode(frame: &Frame) -> Vec<u8> {
    let mut out = vec![0u8; 4];
    match frame {
        Frame::Names(names) => {
            out.push(NAMES);
            out.extend_from_slice(&(names.len() as u32).to_le_bytes());
            for name in names {
                put_name(&mut out, name);
            }
        }
        Frame::Reset(name) => {
            out.push(RESET);
            put_name(&mut out, name);
        }
        Frame::Records { name, start, end, bytes } => {
            out.reserve(bytes.len() + 32);
            out.push(RECORDS);
            put_name(&mut out, name);
            out.extend_from_slice(&start.to_le_bytes());
            out.extend_from_slice(&end.to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Frame::Drop(name) => {
            out.push(DROP);
            put_name(&mut out, name);
        }
        Frame::Beat => out.push(BEAT),
    }
    let len = (out.len() - 4) as u32;
    out[..4].copy_from_slice(&len.to_le_bytes());
    out
}

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("bad replication frame: {}", why))
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(bad("it ends too soon"));
        }
        let (taken, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(taken)
    }

    fn number(&mut self) -> io::Result<u64> {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(bytes))
    }

    fn name(&mut self) -> io::Result<String> {
        let len = self.take(1)?[0] as usize;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| bad("a name is not text"))
    }
}

pub fn read_frame(input: &mut impl Read) -> io::Result<Frame> {
    let mut len = [0u8; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(bad("its length is not possible"));
    }
    // read as it comes, so a length that lies doesn't get a buffer of that size
    let mut body = Vec::new();
    if (&mut *input).take(len as u64).read_to_end(&mut body)? != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }

    let mut cursor = Cursor(&body[1..]);
    match body[0] {
        NAMES => {
            let mut count = [0u8; 4];
            count.copy_from_slice(cursor.take(4)?);
            let mut names = Vec::new();
            for _ in 0..u32::from_le_bytes(count) {
                names.push(cursor.name()?);
            }
            Ok(Frame::Names(names))
        }
        RESET => Ok(Frame::Reset(cursor.name()?)),
        RECORDS => {
            let name = cursor.name()?;
            let (start, end) = (cursor.number()?, cursor.number()?);
            Ok(Frame::Records { name, start, end, bytes: cursor.0.to_vec() })
        }
        DROP => Ok(Frame::Drop(cursor.name()?)),
        BEAT => Ok(Frame::Beat),
        _ => Err(bad("unknown kind")),
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// one connected follower as the leader sees it: for each log what has been sent and where the log ends
pub struct Row {
    peer: String,
    since: Instant,
    pub logs: HashMap<String, (u64, u64)>,
}

// Whether this server follows another, and for a leader the followers connected to it
pub struct Status {
    leader: Option<String>,
    connected: AtomicBool,
    // bytes the leader had that this follower had not yet, as of the last frame
    lag: AtomicU64,
    followers: Mutex<Vec<Arc<Mutex<Row>>>>,
}

// takes the follower off the list when its connection ends, however it ends
pub struct Joined {
    status: Arc<Status>,
    row: Arc<Mutex<Row>>,
}

impl Joined {
    pub fn update(&self, name: &str, sent: u64, end: u64) {
        locked(&self.row).logs.insert(name.to_string(), (sent, end));
    }

    pub fn forget(&self, name: &str) {
        locked(&self.row).logs.remove(name);
    }
}

impl Drop for Joined {
    fn drop(&mut self) {
        locked(&self.status.followers).retain(|row| !Arc::ptr_eq(row, &self.row));
    }
}

impl Status {
    pub fn leader() -> Status {
        Status {
            leader: None,
            connected: AtomicBool::new(false),
            lag: AtomicU64::new(0),
            followers: Mutex::new(Vec::new()),
        }
    }

    pub fn follower(of: &str) -> Status {
        Status { leader: Some(of.to_string()), ..Status::leader() }
    }

    pub fn is_follower(&self) -> bool {
        self.leader.is_some()
    }

    pub fn join(self: &Arc<Status>, peer: String) -> Joined {
        let row = Arc::new(Mutex::new(Row { peer, since: Instant::now(), logs: HashMap::new() }));
        locked(&self.followers).push(row.clone());
        Joined { status: self.clone(), row }
    }

    pub fn connected(&self, yes: bool) {
        self.connected.store(yes, Ordering::Relaxed);
    }

    pub fn lagging(&self, bytes: u64) {
        self.lag.store(bytes, Ordering::Relaxed);
    }

    pub fn lag(&self) -> u64 {
        self.lag.load(Ordering::Relaxed)
    }

    // what `replicationStatus` answers
    pub fn report(&self, databases: &Databases, users: &RwLock<UserStore>) -> Document {
        let text = |text: &str| Value::String(text.to_string());
        let mut out = Document::new();
        out.fields.insert("ok", Value::Bool(true));
        let Some(leader) = &self.leader else {
            out.fields.insert("role", text("leader"));
            let mut list = Vec::new();
            for row in locked(&self.followers).iter() {
                let row = locked(row);
                let mut logs = Document::new();
                let mut lag = 0;
                for (name, (sent, end)) in &row.logs {
                    logs.fields.insert(name.as_str(), Value::Int(*sent as i64));
                    lag += end.saturating_sub(*sent);
                }
                let mut one = Document::new();
                one.fields.insert("address", text(&row.peer));
                one.fields.insert("seconds", Value::Int(row.since.elapsed().as_secs() as i64));
                one.fields.insert("positions", Value::Document(logs));
                one.fields.insert("lagBytes", Value::Int(lag as i64));
                list.push(Value::Document(one));
            }
            out.fields.insert("followers", Value::Array(list));
            return out;
        };

        out.fields.insert("role", text("follower"));
        out.fields.insert("leader", text(leader));
        out.fields.insert("connected", Value::Bool(self.connected.load(Ordering::Relaxed)));
        out.fields.insert("lagBytes", Value::Int(self.lag() as i64));
        let mut logs = Document::new();
        for name in databases.names() {
            let end = databases.get(&name).and_then(|handle| handle.mark.as_ref().map(|m| m.read().1));
            logs.fields.insert(name.as_str(), Value::Int(end.unwrap_or(0) as i64));
        }
        let users = users.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(mark) = users.mark() {
            logs.fields.insert(USERS_LOG_NAME, Value::Int(mark.read().1 as i64));
        }
        out.fields.insert("positions", Value::Document(logs));
        out
    }
}
