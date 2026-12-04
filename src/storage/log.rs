use std::fs::{ self, File, OpenOptions };
use std::io::{ self, BufReader, BufWriter, Read, Seek, SeekFrom, Write };
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{ Path, PathBuf };
use std::sync::{ Arc, Condvar, Mutex, MutexGuard };
use std::sync::atomic::{ AtomicBool, AtomicU64, Ordering };
use std::sync::mpsc::{ self, Receiver, RecvTimeoutError, Sender };
use std::thread::{ self, JoinHandle };
use std::time::{ Duration, Instant };

use crate::error::Error;
use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::engine::databases;
use crate::users::{ check_collection_grant, Grant, Role, User, ALL };
use super::binary::{ put_document, put_id, put_string, put_u32, Reader };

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
    CreateIndex {
        collection: String,
        fields: Vec<String>,
        unique: bool,
    },
    DropIndex {
        collection: String,
        fields: Vec<String>,
    },
    DeleteMany {
        collection: String,
        ids: Vec<ObjectId>,
    },
    PutUser {
        name: String,
        user: User,
    },
    DropUser {
        name: String,
    },
    Replace {
        collection: String,
        doc: Document,
    },
    Drop {
        collection: String,
    },
    DropDatabase,
}

const INSERT: u8 = 1;
const UPDATE: u8 = 2;
const DELETE: u8 = 3;
const DELETE_MANY: u8 = 4;
const CREATE_INDEX: u8 = 5;
// old user form: one role for everything. Only read now, written as PUT_USER_GRANTS
const PUT_USER: u8 = 6;
const DROP_USER: u8 = 7;
const REPLACE: u8 = 8;
const DROP: u8 = 9;
const DROP_DATABASE: u8 = 10;
const CREATE_INDEX_WITH: u8 = 20;
const DROP_INDEX: u8 = 21;
const PUT_USER_GRANTS: u8 = 22;
// the same with a collection after each database, "" for all of it. Only for a user that has one
const PUT_USER_SCOPED: u8 = 23;
// entries that are applied together: a count, then each entry with its length in front
const GROUP: u8 = 30;

impl Entry {
    pub fn collection(&self) -> Option<&str> {
        match self {
            | Entry::Insert { collection, .. }
            | Entry::Update { collection, .. }
            | Entry::Delete { collection, .. }
            | Entry::DeleteMany { collection, .. }
            | Entry::Replace { collection, .. } => Some(collection),
            _ => None,
        }
    }

    pub fn adds(&self) -> bool {
        !matches!(self, Entry::Delete { .. } | Entry::DeleteMany { .. } | Entry::Drop { .. })
    }

    #[cfg(test)]
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Entry::Insert { collection, doc } => {
                out.push(INSERT);
                put_string(out, collection);
                put_document(out, doc, false);
            }
            Entry::Update { collection, filter, update } => {
                out.push(UPDATE);
                put_string(out, collection);
                put_document(out, filter, false);
                put_document(out, update, false);
            }
            Entry::Delete { collection, id } => {
                out.push(DELETE);
                put_string(out, collection);
                put_id(out, id);
            }
            Entry::DeleteMany { collection, ids } => {
                out.push(DELETE_MANY);
                put_string(out, collection);
                put_u32(out, ids.len() as u32);
                for id in ids {
                    put_id(out, id);
                }
            }
            Entry::CreateIndex { collection, fields, unique } => {
                // a plain index on one field keeps the shape older versions wrote
                if let ([field], false) = (fields.as_slice(), unique) {
                    out.push(CREATE_INDEX);
                    put_string(out, collection);
                    put_string(out, field);
                    return;
                }
                out.push(CREATE_INDEX_WITH);
                put_string(out, collection);
                out.push(*unique as u8);
                put_fields(out, fields);
            }
            Entry::DropIndex { collection, fields } => {
                out.push(DROP_INDEX);
                put_string(out, collection);
                put_fields(out, fields);
            }
            Entry::PutUser { name, user } => {
                let scoped = user.grants.iter().any(|grant| grant.collection.is_some());
                out.push(if scoped { PUT_USER_SCOPED } else { PUT_USER_GRANTS });
                put_string(out, name);
                put_u32(out, user.grants.len() as u32);
                for grant in &user.grants {
                    put_string(out, &grant.db);
                    if scoped {
                        put_string(out, grant.collection.as_deref().unwrap_or(""));
                    }
                    out.push(grant.role.byte());
                }
                put_u32(out, user.iterations);
                put_u32(out, user.salt.len() as u32);
                out.extend_from_slice(&user.salt);
                out.extend_from_slice(&user.stored_key);
                out.extend_from_slice(&user.server_key);
            }
            Entry::DropUser { name } => {
                out.push(DROP_USER);
                put_string(out, name);
            }
            Entry::Replace { collection, doc } => {
                out.push(REPLACE);
                put_string(out, collection);
                put_document(out, doc, false);
            }
            Entry::Drop { collection } => {
                out.push(DROP);
                put_string(out, collection);
            }
            Entry::DropDatabase => {
                out.push(DROP_DATABASE);
                put_string(out, "");
            }
        }
    }

    fn decode(bytes: &[u8]) -> Result<Entry, Error> {
        let mut reader = Reader::new(bytes);
        let op = reader.byte()?;
        let collection = reader.string()?;
        let entry = match op {
            INSERT => Entry::Insert { collection, doc: reader.document()? },
            UPDATE =>
                Entry::Update {
                    collection,
                    filter: reader.document()?,
                    update: reader.document()?,
                },
            DELETE => Entry::Delete { collection, id: reader.id()? },
            DELETE_MANY => {
                let count = reader.count(12)?;
                let mut ids = Vec::with_capacity(count);
                for _ in 0..count {
                    ids.push(reader.id()?);
                }
                Entry::DeleteMany { collection, ids }
            }
            CREATE_INDEX =>
                Entry::CreateIndex { collection, fields: vec![reader.string()?], unique: false },
            CREATE_INDEX_WITH => {
                let unique = match reader.byte()? {
                    0 => false,
                    1 => true,
                    _ => {
                        return Err(Error::storage("bad index flags"));
                    }
                };
                Entry::CreateIndex { collection, unique, fields: read_fields(&mut reader)? }
            }
            DROP_INDEX => Entry::DropIndex { collection, fields: read_fields(&mut reader)? },
            // the first name in an entry is a user's here, not a collection's
            PUT_USER => {
                let grants = vec![Grant::all(read_role(&mut reader)?)];
                Entry::PutUser { name: collection, user: read_user(&mut reader, grants)? }
            }
            PUT_USER_GRANTS | PUT_USER_SCOPED => {
                let count = reader.count(5)?;
                if count == 0 {
                    return Err(Error::storage("a user has no grants"));
                }
                let mut grants = Vec::with_capacity(count);
                for _ in 0..count {
                    let db = reader.string()?;
                    if db != ALL && databases::check_name(&db).is_err() {
                        return Err(Error::storage("a grant is on a name that is not a database"));
                    }
                    let collection = match op {
                        PUT_USER_SCOPED => Some(reader.string()?).filter(|name| !name.is_empty()),
                        _ => None,
                    };
                    let grant = Grant { db, collection, role: read_role(&mut reader)? };
                    if let Some(collection) = &grant.collection {
                        if check_collection_grant(&grant, collection).is_err() {
                            return Err(Error::storage("a grant on a collection is not allowed"));
                        }
                    }
                    grants.push(grant);
                }
                Entry::PutUser { name: collection, user: read_user(&mut reader, grants)? }
            }
            DROP_USER => Entry::DropUser { name: collection },
            REPLACE => Entry::Replace { collection, doc: reader.document()? },
            DROP => Entry::Drop { collection },
            DROP_DATABASE => Entry::DropDatabase,
            op => {
                return Err(Error::storage(format!("unknown op {}", op)));
            }
        };
        reader.finish()?;
        Ok(entry)
    }
}

fn encode_group(out: &mut Vec<u8>, entries: &[Entry]) {
    out.push(GROUP);
    put_u32(out, entries.len() as u32);
    for entry in entries {
        let at = out.len();
        out.extend_from_slice(&[0u8; 4]);
        entry.encode_into(out);
        let len = (out.len() - at - 4) as u32;
        out[at..at + 4].copy_from_slice(&len.to_le_bytes());
    }
}

fn decode_group(bytes: &[u8]) -> Result<Vec<Entry>, Error> {
    let mut reader = Reader::new(bytes);
    reader.byte()?;
    let count = reader.count(5)?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let len = reader.count(1)?;
        let inner = reader.bytes(len)?;
        if inner.first() == Some(&GROUP) {
            return Err(Error::storage("a group inside a group"));
        }
        entries.push(Entry::decode(inner)?);
    }
    reader.finish()?;
    Ok(entries)
}

fn put_fields(out: &mut Vec<u8>, fields: &[String]) {
    put_u32(out, fields.len() as u32);
    for field in fields {
        put_string(out, field);
    }
}

fn read_fields(reader: &mut Reader) -> Result<Vec<String>, Error> {
    let count = reader.count(4)?;
    (0..count).map(|_| reader.string()).collect()
}

fn read_role(reader: &mut Reader) -> Result<Role, Error> {
    Role::from_byte(reader.byte()?).ok_or_else(|| Error::storage("unknown role"))
}

fn read_user(reader: &mut Reader, grants: Vec<Grant>) -> Result<User, Error> {
    let iterations = reader.u32()?;
    if iterations == 0 {
        return Err(Error::storage("a user has no iterations"));
    }
    let salt_len = reader.count(1)?;
    let salt = reader.bytes(salt_len)?.to_vec();
    let mut stored_key = [0u8; 32];
    stored_key.copy_from_slice(reader.bytes(32)?);
    let mut server_key = [0u8; 32];
    server_key.copy_from_slice(reader.bytes(32)?);
    Ok(User { grants, salt, iterations, stored_key, server_key })
}

#[derive(Clone, Copy)]
pub enum SyncPolicy {
    Always,
    Every(Duration),
    Group,
}

impl SyncPolicy {
    // "group", or milliseconds between fsyncs, where 0 syncs on every write
    pub fn parse(text: &str) -> Option<SyncPolicy> {
        if text == "group" {
            return Some(SyncPolicy::Group);
        }
        match text.parse::<u64>().ok()? {
            0 => Some(SyncPolicy::Always),
            ms => Some(SyncPolicy::Every(Duration::from_millis(ms))),
        }
    }
}

type Syncer = (Sender<()>, JoinHandle<()>);

// a panic while the lock is held poisons it, but what is behind it is a few counters that are never left half changed, so go on
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct State {
    appended: u64,
    // how long the file is after the appended entries, which is where the mark moves to once they are synced
    bytes: u64,
    durable: u64,
    failed: Option<String>,
    stop: bool,
    #[cfg(test)]
    fail_sync: bool,
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    synced: Condvar,
    mark: Arc<Mark>,
}

const WAIT_LIMIT: Duration = Duration::from_secs(30);

// waits for its write to reach disk after the lock is released, so others can join the same sync
#[derive(Clone)]
pub struct Durable(Arc<Shared>);

impl Durable {
    pub fn appended(&self) -> u64 {
        locked(&self.0.state).appended
    }

    // panics while holding the lock, as a thread with a bug would
    #[cfg(test)]
    pub fn poison_for_test(&self) {
        let _guard = self.0.state.lock().unwrap();
        panic!("a bug somewhere");
    }

    pub fn wait(&self, upto: u64) -> Result<(), Error> {
        self.wait_for(upto, WAIT_LIMIT)
    }

    fn wait_for(&self, upto: u64, limit: Duration) -> Result<(), Error> {
        let deadline = Instant::now() + limit;
        let mut state = locked(&self.0.state);
        while state.durable < upto {
            if let Some(e) = &state.failed {
                return Err(Error::storage(e.clone()));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::storage("the log did not sync in time"));
            }
            let (guard, _) = self.0.synced
                .wait_timeout(state, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
        Ok(())
    }
}

// where a log ends and how many times it was rewritten, so a reader can follow the file without a lock
pub struct Mark {
    generation: AtomicU64,
    end: AtomicU64,
}

impl Mark {
    fn new(end: u64) -> Mark {
        Mark { generation: AtomicU64::new(0), end: AtomicU64::new(end) }
    }

    // the generation goes up before the end moves, and the end is read first, so a new end is never seen with an old generation
    pub fn read(&self) -> (u64, u64) {
        self.read_with(|| {})
    }

    // `between` runs after the end is read, which is where a rewrite can come in
    fn read_with(&self, between: impl FnOnce()) -> (u64, u64) {
        let end = self.end.load(Ordering::Acquire);
        between();
        (self.generation.load(Ordering::Acquire), end)
    }
}

// MAGIC, then records: u32 length, its checksum, the entry, the entry's checksum, all little endian
// the length has its own checksum, so a flipped bit there is not taken for a cut-off entry
const MAGIC: &[u8; 8] = b"FERRITE1";

fn record(entry: &Entry) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(128);
    record_into(&mut out, entry)?;
    Ok(out)
}

fn record_into(out: &mut Vec<u8>, entry: &Entry) -> Result<(), Error> {
    frame(out, |out| entry.encode_into(out))
}

fn record_group(entries: &[Entry]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(128 * entries.len());
    frame(&mut out, |out| encode_group(out, entries))?;
    Ok(out)
}

#[cfg(test)]
fn group_payload(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_group(&mut out, entries);
    out
}

fn frame(out: &mut Vec<u8>, encode: impl FnOnce(&mut Vec<u8>)) -> Result<(), Error> {
    let start = out.len();
    out.extend_from_slice(&[0u8; 8]);
    encode(out);
    let Ok(len) = u32::try_from(out.len() - start - 8) else {
        out.truncate(start);
        return Err(Error::limit("an entry is too big for the log"));
    };

    let len = len.to_le_bytes();
    out[start..start + 4].copy_from_slice(&len);
    out[start + 4..start + 8].copy_from_slice(&crc32(&len).to_le_bytes());
    let sum = crc32(&out[start + 8..]);
    out.extend_from_slice(&sum.to_le_bytes());
    Ok(())
}

#[cfg(test)]
pub fn raw_record(payload: &[u8]) -> Vec<u8> {
    let len = (payload.len() as u32).to_le_bytes();
    [&len[..], &crc32(&len).to_le_bytes(), payload, &crc32(payload).to_le_bytes()].concat()
}

// the length of a record at the start of `bytes`, and what the whole record takes
fn record_size(bytes: &[u8]) -> Result<Option<usize>, Error> {
    if bytes.len() < 8 {
        return Ok(None);
    }
    let len = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if crc32(&len) != u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) {
        return Err(Error::storage("a record has a bad length"));
    }
    Ok(Some(u32::from_le_bytes(len) as usize + 12))
}

// whole records of an open log from `from`, about `max` bytes of them, never past `end`, which has to be where a record ends
pub fn read_records_at(file: &mut File, from: u64, end: u64, max: usize) -> Result<Vec<u8>, Error> {
    let cut = |e: io::Error| Error::storage(format!("cannot read the log: {}", e));
    file.seek(SeekFrom::Start(from)).map_err(cut)?;
    let mut bytes = vec![0u8; (end - from).min(max as u64) as usize];
    file.read_exact(&mut bytes).map_err(cut)?;

    let mut used = 0;
    while let Some(size) = record_size(&bytes[used..])? {
        if used + size > bytes.len() {
            // one record bigger than `max`, which is sent whole
            if used == 0 && from + (size as u64) <= end {
                let have = bytes.len();
                bytes.resize(size, 0);
                file.read_exact(&mut bytes[have..]).map_err(cut)?;
                used = size;
            }
            break;
        }
        used += size;
    }
    bytes.truncate(used);
    Ok(bytes)
}

// the checksum of the record that ends at `at`. A log that was rewritten has something else there
pub fn checksum_before(file: &mut File, at: u64) -> io::Result<Option<u32>> {
    if at == MAGIC.len() as u64 {
        return Ok(Some(0));
    }
    if at < (MAGIC.len() as u64) + 12 {
        return Ok(None);
    }
    let mut sum = [0u8; 4];
    file.seek(SeekFrom::Start(at - 4))?;
    match file.read_exact(&mut sum) {
        Ok(()) => Ok(Some(u32::from_le_bytes(sum))),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

// how long a log file is and the checksum of its last record
pub fn position(path: &Path) -> io::Result<(u64, u32)> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let sum = checksum_before(&mut file, len)?.unwrap_or(0);
    Ok((len, sum))
}

// the records a leader sent, each entry list being one record, which is applied together or not at all
pub fn decode_records(bytes: &[u8]) -> Result<Vec<Vec<Entry>>, Error> {
    let mut records = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let size = record_size(&bytes[at..])?.filter(|size| at + size <= bytes.len());
        let Some(size) = size else {
            return Err(Error::storage("a record was cut short"));
        };
        let payload = &bytes[at + 8..at + size - 4];
        let sum = &bytes[at + size - 4..at + size];
        if crc32(payload) != u32::from_le_bytes([sum[0], sum[1], sum[2], sum[3]]) {
            return Err(Error::storage("a record's checksum does not match"));
        }
        records.push(match payload.first() {
            Some(&GROUP) => decode_group(payload)?,
            _ => vec![Entry::decode(payload)?],
        });
        at += size;
    }
    Ok(records)
}

#[cfg(test)]
pub fn count_records(path: &Path) -> usize {
    read_all(&fs::read(path).unwrap()).map_or(0, |(entries, _)| entries.len())
}

// reads one record at a time, so the whole log is never in memory
fn read_records<R: Read>(
    mut input: R,
    total: u64,
    name: &str,
    mut apply: impl FnMut(Entry) -> Result<(), Error>
) -> Result<(usize, u64), Error> {
    let fail = |why: &str| Error::storage(format!("cannot read log {}: {}", name, why));

    let mut head = [0u8; 8];
    if total < 8 || input.read_exact(&mut head).is_err() {
        return Err(fail("it does not look like a ferrite log"));
    }
    if &head != MAGIC {
        return Err(
            fail(
                if head[0] == b'{' {
                    "it is a JSON text log from an older version, delete it to start again"
                } else {
                    "it does not look like a ferrite log"
                }
            )
        );
    }

    let mut count = 0;
    let mut pos = 8u64;
    let mut payload = Vec::new();
    while pos < total {
        let n = count + 1;
        let left = total - pos;
        // less than a header is what a crash in the middle of writing one leaves
        if left < 8 {
            break;
        }

        let mut header = [0u8; 8];
        input.read_exact(&mut header).map_err(|e| fail(&format!("record {}: {}", n, e)))?;
        let len_bytes = [header[0], header[1], header[2], header[3]];
        if crc32(&len_bytes) != u32::from_le_bytes([header[4], header[5], header[6], header[7]]) {
            // a tail of zeros is what a crash leaves when the file grew before the data did
            if header == [0u8; 8] && only_zeros(&mut input, left - 8)? {
                break;
            }
            return Err(fail(&format!("record {} has a bad length", n)));
        }
        let len = u32::from_le_bytes(len_bytes) as usize;
        if left - 8 < (len as u64) + 4 {
            break;
        }

        payload.resize(len, 0);
        input.read_exact(&mut payload).map_err(|e| fail(&format!("record {}: {}", n, e)))?;
        let mut sum = [0u8; 4];
        input.read_exact(&mut sum).map_err(|e| fail(&format!("record {}: {}", n, e)))?;
        if crc32(&payload) != u32::from_le_bytes(sum) {
            if only_zeros(&mut input, left - 12 - (len as u64))? {
                break;
            }
            return Err(fail(&format!("record {}: the checksum does not match", n)));
        }

        let at = |e: Error| fail(&format!("record {}: {}", n, e));
        if payload.first() == Some(&GROUP) {
            for entry in decode_group(&payload).map_err(at)? {
                apply(entry)?;
                count += 1;
            }
        } else {
            apply(Entry::decode(&payload).map_err(at)?)?;
            count += 1;
        }
        pos += 8 + (len as u64) + 4;
    }
    Ok((count, pos))
}

fn only_zeros<R: Read>(input: &mut R, mut n: u64) -> Result<bool, Error> {
    let mut chunk = [0u8; 4096];
    while n > 0 {
        let take = n.min(chunk.len() as u64) as usize;
        input
            .read_exact(&mut chunk[..take])
            .map_err(|e| Error::storage(format!("cannot read log: {}", e)))?;
        if chunk[..take].iter().any(|byte| *byte != 0) {
            return Ok(false);
        }
        n -= take as u64;
    }
    Ok(true)
}

#[cfg(test)]
pub fn read_all(bytes: &[u8]) -> Result<(Vec<Entry>, usize), Error> {
    let mut entries = Vec::new();
    let (_, whole) = read_records(bytes, bytes.len() as u64, "test", |entry| {
        entries.push(entry);
        Ok(())
    })?;
    Ok((entries, whole as usize))
}

const CRC_TABLES: [[u32; 256]; 8] = crc_tables();

const fn crc_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if (c & 1) == 1 { 0xedb88320 ^ (c >> 1) } else { c >> 1 };
            bit += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let before = tables[k - 1][i];
            tables[k][i] = (before >> 8) ^ tables[0][(before & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    tables
}

fn crc32(data: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut crc = !0u32;
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let low = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ crc;
        let high = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        crc =
            t[7][(low & 0xff) as usize] ^
            t[6][((low >> 8) & 0xff) as usize] ^
            t[5][((low >> 16) & 0xff) as usize] ^
            t[4][(low >> 24) as usize] ^
            t[3][(high & 0xff) as usize] ^
            t[2][((high >> 8) & 0xff) as usize] ^
            t[1][((high >> 16) & 0xff) as usize] ^
            t[0][(high >> 24) as usize];
    }
    for byte in chunks.remainder() {
        crc = t[0][((crc ^ (*byte as u32)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

pub struct Log {
    path: PathBuf,
    file: File,
    policy: SyncPolicy,
    dirty: Arc<AtomicBool>,
    sync_failed: Arc<AtomicBool>,
    syncer: Option<Syncer>,
    shared: Option<Arc<Shared>>,
    group_thread: Option<JoinHandle<()>>,
    entries: usize,
    bytes: u64,
    mark: Arc<Mark>,
    // once something has gone wrong with the file, nothing more is written to it
    broken: Option<String>,
    #[cfg(test)]
    fail_after: Option<usize>,
    #[cfg(test)]
    fail_clone: bool,
    #[cfg(test)]
    fail_sync: bool,
}

impl Log {
    pub fn open(
        path: &Path,
        policy: SyncPolicy,
        apply: impl FnMut(Entry) -> Result<(), Error>
    ) -> Result<Log, Error> {
        let name = path.display();
        let existed = path.exists();

        let mut options = OpenOptions::new();
        options.read(true).append(true).create(true);
        // the log holds every document, so only its owner gets to read it
        #[cfg(unix)]
        OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(path)
            .map_err(|e| Error::storage(format!("cannot open {}: {}", name, e)))?;
        lock(&file, path)?;
        let total = file
            .metadata()
            .map_err(|e| Error::storage(format!("cannot read {}: {}", name, e)))?
            .len();

        let (entries, length) = if total < (MAGIC.len() as u64) {
            let mut head = Vec::new();
            file
                .read_to_end(&mut head)
                .map_err(|e| Error::storage(format!("cannot read {}: {}", name, e)))?;
            // a new file, or one that a crash stopped part way through its first 8 bytes
            if !MAGIC.starts_with(&head) {
                return Err(
                    Error::storage(
                        format!("cannot read log {}: it does not look like a ferrite log", name)
                    )
                );
            }
            let started = file
                .set_len(0)
                .and_then(|_| file.write_all(MAGIC))
                .and_then(|_| file.sync_all());
            started.map_err(|e| Error::storage(format!("cannot start {}: {}", name, e)))?;
            if !existed {
                sync_dir(path)?;
            }
            (0, MAGIC.len() as u64)
        } else {
            let input = BufReader::with_capacity(1 << 16, &file);
            let (entries, whole) = read_records(input, total, &name.to_string(), apply)?;
            // nothing is changed in the file until every record has been read and found good
            if whole < total {
                eprintln!(
                    "warning: {}: dropped {} bytes at the end, a write that did not finish",
                    name,
                    total - whole
                );
                file
                    .set_len(whole)
                    .and_then(|_| file.sync_all())
                    .map_err(|e| Error::storage(format!("cannot repair {}: {}", name, e)))?;
            }
            (entries, whole)
        };

        let dirty = Arc::new(AtomicBool::new(false));
        let sync_failed = Arc::new(AtomicBool::new(false));
        let syncer = start_syncer(&file, policy, &dirty, &sync_failed)?;
        let mark = Arc::new(Mark::new(length));
        let shared = matches!(policy, SyncPolicy::Group).then(|| {
            let state = State {
                appended: 0,
                bytes: length,
                durable: 0,
                failed: None,
                stop: false,
                #[cfg(test)]
                fail_sync: false,
            };
            Arc::new(Shared {
                state: Mutex::new(state),
                work: Condvar::new(),
                synced: Condvar::new(),
                mark: mark.clone(),
            })
        });

        let mut log = Log {
            path: path.to_path_buf(),
            file,
            policy,
            dirty,
            sync_failed,
            syncer,
            shared,
            group_thread: None,
            entries,
            bytes: length,
            mark,
            broken: None,
            #[cfg(test)]
            fail_after: None,
            #[cfg(test)]
            fail_clone: false,
            #[cfg(test)]
            fail_sync: false,
        };
        log.start_group()?;
        Ok(log)
    }

    #[cfg(test)]
    pub fn open_all(path: &Path, policy: SyncPolicy) -> Result<(Log, Vec<Entry>), Error> {
        let mut entries = Vec::new();
        let log = Log::open(path, policy, |entry| {
            entries.push(entry);
            Ok(())
        })?;
        Ok((log, entries))
    }

    #[cfg(test)]
    pub fn fail_next_write_after(&mut self, bytes: usize) {
        self.fail_after = Some(bytes);
    }

    // entries in the file, including ones a later entry made pointless
    pub fn len(&self) -> usize {
        self.entries
    }

    pub fn durable(&self) -> Option<Durable> {
        self.shared.clone().map(Durable)
    }

    pub fn mark(&self) -> Arc<Mark> {
        Arc::clone(&self.mark)
    }

    // whole records as the leader has them, so a replica's file stays the same bytes
    pub fn append_raw(&mut self, records: &[u8], entries: usize) -> Result<(), Error> {
        self.healthy()?;
        self.append_record(records, entries)
    }

    // after a failed write or sync the file may lack what memory has, so no writes until a restart
    pub fn healthy(&self) -> Result<(), Error> {
        let wrong = if let Some(message) = &self.broken {
            Some(message.clone())
        } else if self.sync_failed.load(Ordering::Acquire) {
            Some(String::from("cannot sync log"))
        } else {
            self.shared.as_ref().and_then(|shared| locked(&shared.state).failed.clone())
        };

        match wrong {
            Some(message) =>
                Err(
                    Error::storage(
                        format!("the log can't be written any more ({}), restart the server", message)
                    )
                ),
            None => Ok(()),
        }
    }

    pub fn append(&mut self, entry: &Entry) -> Result<(), Error> {
        self.healthy()?;

        let record = record(entry)?;
        self.append_record(&record, 1)
    }

    pub fn append_all(&mut self, entries: &[Entry]) -> Result<(), Error> {
        self.healthy()?;

        let mut records = Vec::new();
        for entry in entries {
            record_into(&mut records, entry)?;
        }
        self.append_record(&records, entries.len())
    }

    pub fn append_group(&mut self, entries: &[Entry]) -> Result<(), Error> {
        self.healthy()?;
        if entries.is_empty() {
            return Ok(());
        }

        let record = record_group(entries)?;
        self.append_record(&record, entries.len())
    }

    fn append_record(&mut self, record: &[u8], entries: usize) -> Result<(), Error> {
        if let Err(e) = self.write_record(record) {
            // part of it may be in the file, and the next entry would be glued on to it
            let _ = self.file.set_len(self.bytes);
            return Err(self.break_log(format!("cannot write log: {}", e)));
        }
        self.bytes += record.len() as u64;
        self.entries += entries;

        // the mark is what followers may read, so it moves only for what the client will be told is written
        match self.policy {
            SyncPolicy::Every(_) if self.syncer.is_some() => {
                self.mark.end.store(self.bytes, Ordering::Release);
                self.dirty.store(true, Ordering::Release);
                Ok(())
            }
            SyncPolicy::Group if self.shared.is_some() => {
                if let Some(shared) = &self.shared {
                    let mut state = locked(&shared.state);
                    state.appended += entries as u64;
                    state.bytes = self.bytes;
                    shared.work.notify_one();
                }
                Ok(())
            }
            _ => {
                #[cfg(test)]
                let synced = if self.fail_sync {
                    Err(io::Error::other("no space left on device"))
                } else {
                    self.file.sync_data()
                };
                #[cfg(not(test))]
                let synced = self.file.sync_data();
                match synced {
                    Ok(()) => {
                        self.mark.end.store(self.bytes, Ordering::Release);
                        Ok(())
                    }
                    Err(e) => Err(self.break_log(format!("cannot sync log: {}", e))),
                }
            }
        }
    }

    fn write_record(&mut self, bytes: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if let Some(limit) = self.fail_after.take() {
            self.file.write_all(&bytes[..limit.min(bytes.len())])?;
            return Err(io::Error::other("no space left on device"));
        }
        self.file.write_all(bytes)
    }

    fn break_log(&mut self, message: String) -> Error {
        self.broken = Some(message.clone());
        Error::storage(message)
    }

    // a crash leaves the old log or the new one, never half of each
    pub fn compact(&mut self, entries: impl Iterator<Item = Entry>) -> Result<(), Error> {
        // a log that has lost writes must not be rewritten from a memory that has them
        self.healthy()?;

        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);

        let permissions = self.file
            .metadata()
            .ok()
            .map(|meta| meta.permissions());
        let (new_file, count, bytes) = match write_new(&tmp, entries, permissions) {
            Ok(written) => written,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };

        // the old syncer holds the old file, which is about to be replaced
        self.stop_syncer();
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            self.syncer = start_syncer(&self.file, self.policy, &self.dirty, &self.sync_failed)?;
            self.start_group()?;
            return Err(Error::storage(format!("cannot replace {}: {}", self.path.display(), e)));
        }

        self.file = new_file;
        self.entries = count;
        self.bytes = bytes;
        self.mark.generation.fetch_add(1, Ordering::AcqRel);
        self.mark.end.store(bytes, Ordering::Release);
        self.dirty.store(false, Ordering::Release);
        self.syncer = start_syncer(&self.file, self.policy, &self.dirty, &self.sync_failed)?;

        if let Some(shared) = &self.shared {
            let mut state = locked(&shared.state);
            state.bytes = bytes;
            if state.failed.is_none() {
                state.durable = state.appended;
            }
            shared.synced.notify_all();
        }
        self.start_group()?;
        sync_dir(&self.path)
    }

    fn start_group(&mut self) -> Result<(), Error> {
        let Some(shared) = &self.shared else {
            return Ok(());
        };

        locked(&shared.state).stop = false;
        #[cfg(test)]
        let cloned = if self.fail_clone {
            Err(io::Error::other("too many open files"))
        } else {
            self.file.try_clone()
        };
        #[cfg(not(test))]
        let cloned = self.file.try_clone();
        let file = match cloned {
            Ok(file) => file,
            Err(e) => {
                // with no thread nothing syncs and writers would wait for ever
                let message = format!("cannot start log sync: {}", e);
                locked(&shared.state).failed = Some(message.clone());
                return Err(Error::storage(message));
            }
        };
        let shared = Arc::clone(shared);
        self.group_thread = Some(thread::spawn(move || group_loop(file, shared)));
        Ok(())
    }

    fn stop_syncer(&mut self) {
        if let Some((stop, handle)) = self.syncer.take() {
            drop(stop);
            let _ = handle.join();
        }

        if let Some(shared) = &self.shared {
            locked(&shared.state).stop = true;
            shared.work.notify_one();
        }
        if let Some(handle) = self.group_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        self.stop_syncer();
    }
}

// takes the old log's permissions before writing, so nothing is readable early
fn write_new(
    path: &Path,
    entries: impl Iterator<Item = Entry>,
    permissions: Option<fs::Permissions>
) -> Result<(File, usize, u64), Error> {
    let name = path.display();
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(path)
        .map_err(|e| Error::storage(format!("cannot create {}: {}", name, e)))?;
    if let Some(permissions) = permissions {
        file
            .set_permissions(permissions)
            .map_err(|e| Error::storage(format!("cannot create {}: {}", name, e)))?;
    }

    let mut out = BufWriter::new(file);
    out.write_all(MAGIC).map_err(|e| Error::storage(format!("cannot write {}: {}", name, e)))?;
    let mut count = 0;
    let mut bytes = MAGIC.len() as u64;
    let mut record = Vec::new();
    for entry in entries {
        record.clear();
        record_into(&mut record, &entry)?;
        out
            .write_all(&record)
            .map_err(|e| Error::storage(format!("cannot write {}: {}", name, e)))?;
        bytes += record.len() as u64;
        count += 1;
    }

    let file = out
        .into_inner()
        .map_err(|e| Error::storage(format!("cannot write {}: {}", name, e.into_error())))?;
    file.sync_all().map_err(|e| Error::storage(format!("cannot sync {}: {}", name, e)))?;

    let appender = OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|e| Error::storage(format!("cannot open {}: {}", name, e)))?;
    // locked before the rename, so the log at the path is never unlocked
    lock(&appender, path)?;
    Ok((appender, count, bytes))
}

fn lock(file: &File, path: &Path) -> Result<(), Error> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(fs::TryLockError::WouldBlock) =>
            Err(
                Error::storage(
                    format!(
                        "{} is in use by another ferrite_db, one log has one server",
                        path.display()
                    )
                )
            ),
        Err(fs::TryLockError::Error(e)) =>
            Err(Error::storage(format!("cannot lock {}: {}", path.display(), e))),
    }
}

// fsync covers the file whoever wrote to it, so a handle of its own is enough
pub fn sync_path(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

pub fn remove(path: &Path) -> Result<(), Error> {
    fs
        ::remove_file(path)
        .map_err(|e| { Error::storage(format!("cannot delete {}: {}", path.display(), e)) })?;
    sync_dir(path)
}

// makes a rename survive a power cut
pub fn sync_dir(path: &Path) -> Result<(), Error> {
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| Error::storage(format!("cannot sync {}: {}", dir.display(), e)))
}

fn start_syncer(
    file: &File,
    policy: SyncPolicy,
    dirty: &Arc<AtomicBool>,
    failed: &Arc<AtomicBool>
) -> Result<Option<Syncer>, Error> {
    let SyncPolicy::Every(interval) = policy else {
        return Ok(None);
    };

    let file = file
        .try_clone()
        .map_err(|e| Error::storage(format!("cannot start log sync: {}", e)))?;
    let (stop, stopped) = mpsc::channel();
    let (dirty, failed) = (Arc::clone(dirty), Arc::clone(failed));
    let handle = thread::spawn(move || sync_loop(file, interval, dirty, failed, stopped));
    Ok(Some((stop, handle)))
}

// One sync covers every write that arrived while the last one was running.
fn group_loop(file: File, shared: Arc<Shared>) {
    let mut state = locked(&shared.state);
    loop {
        while state.appended == state.durable && !state.stop {
            state = shared.work.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if state.appended == state.durable {
            return;
        }

        let (target, bytes) = (state.appended, state.bytes);
        #[cfg(test)]
        let failing = state.fail_sync;
        drop(state);
        #[cfg(test)]
        let result = if failing {
            Err(io::Error::other("no space left on device"))
        } else {
            file.sync_data()
        };
        #[cfg(not(test))]
        let result = file.sync_data();

        state = locked(&shared.state);
        match result {
            Ok(()) => {
                // before `durable`, so whoever waited for this sync finds the followers able to read it
                shared.mark.end.store(bytes, Ordering::Release);
                state.durable = target;
            }
            Err(e) => {
                state.failed = Some(format!("cannot sync log: {}", e));
            }
        }
        shared.synced.notify_all();
        if state.failed.is_some() {
            return;
        }
    }
}

fn sync_loop(
    file: File,
    interval: Duration,
    dirty: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    stopped: Receiver<()>
) {
    loop {
        let done = stopped.recv_timeout(interval) == Err(RecvTimeoutError::Disconnected);
        if dirty.swap(false, Ordering::Acquire) && let Err(e) = file.sync_data() {
            // a failed fsync can't be retried, the data may be gone, so stop taking writes
            eprintln!("cannot sync log: {}", e);
            failed.store(true, Ordering::Release);
        }
        if done {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::document::value::Value;

    fn temp(name: &str) -> PathBuf {
        let path = PathBuf::from(format!("target/ferrite_log_{}_{}.log", name, std::process::id()));
        let _ = fs::remove_file(&path);
        path
    }

    fn insert(n: i64, text: &str) -> Entry {
        let doc = Document::from_pairs(
            vec![("n", Value::Int(n)), ("text", Value::String(text.to_string()))]
        );
        Entry::Insert { collection: String::from("c"), doc }
    }

    fn numbers(entries: &[Entry]) -> Vec<i64> {
        entries
            .iter()
            .map(|entry| {
                match entry {
                    Entry::Insert { doc, .. } =>
                        match doc.fields.get("n") {
                            Some(Value::Int(n)) => *n,
                            _ => -1,
                        }
                    _ => -2,
                }
            })
            .collect()
    }

    fn open(path: &Path) -> Result<(Log, Vec<Entry>), Error> {
        Log::open_all(path, SyncPolicy::Always)
    }

    #[test]
    fn crc32_is_the_standard_one() {
        assert_eq!(crc32(b"123456789"), 0xcbf43926);
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"a"), 0xe8b7be43);
        assert_eq!(crc32(&[0u8; 32]), 0x190a55ad);
    }

    #[test]
    fn crc32_by_eight_gives_what_one_byte_at_a_time_gave() {
        let bytewise = |data: &[u8]| {
            let mut crc = !0u32;
            for byte in data {
                crc = CRC_TABLES[0][((crc ^ (*byte as u32)) & 0xff) as usize] ^ (crc >> 8);
            }
            !crc
        };
        let mut seed = 99u32;
        let data: Vec<u8> = (0..5000)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 16) as u8
            })
            .collect();
        for len in (0..100).chain([255, 256, 257, 1000, 4999, 5000]) {
            assert_eq!(crc32(&data[..len]), bytewise(&data[..len]), "length {}", len);
            assert_eq!(crc32(&data[len..]), bytewise(&data[len..]), "from {}", len);
        }
    }

    #[test]
    fn records_can_be_added_one_after_the_other_to_one_buffer() {
        let mut out = Vec::new();
        record_into(&mut out, &insert(1, "a")).unwrap();
        record_into(&mut out, &insert(2, "b")).unwrap();
        let both = [record(&insert(1, "a")).unwrap(), record(&insert(2, "b")).unwrap()].concat();
        assert_eq!(out, both);
    }

    #[test]
    fn a_record_is_the_length_its_checksum_the_entry_and_its_checksum() {
        let bytes = record(&insert(7, "tab\there")).unwrap();
        let len = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        assert_eq!(bytes.len(), len + 12);
        assert_eq!(bytes[4..8], crc32(&bytes[0..4]).to_le_bytes());
        assert_eq!(bytes[len + 8..], crc32(&bytes[8..len + 8]).to_le_bytes());

        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&bytes);
        let (entries, whole) = read_all(&file).unwrap();
        assert_eq!(numbers(&entries), vec![7]);
        assert_eq!(whole, file.len());
    }

    #[test]
    fn every_kind_of_entry_reads_back() {
        let id = ObjectId::new();
        let doc = |n: i64| Document::from_pairs(vec![("n", Value::Int(n))]);
        let entries = vec![
            insert(1, "x"),
            Entry::Update { collection: String::from("c"), filter: doc(1), update: doc(2) },
            Entry::Delete { collection: String::from("é"), id },
            Entry::DeleteMany { collection: String::from("c"), ids: vec![id, ObjectId::new()] },
            Entry::DeleteMany { collection: String::from("c"), ids: vec![] },
            Entry::CreateIndex {
                collection: String::from("c"),
                fields: vec![String::from("a.b")],
                unique: false,
            },
            Entry::PutUser { name: String::from("alice"), user: a_user(Role::ReadWrite) },
            Entry::DropUser { name: String::from("alice") },
            Entry::Replace { collection: String::from("c"), doc: doc(3) },
            Entry::Drop { collection: String::from("c") },
            Entry::DropDatabase
        ];
        let mut file = MAGIC.to_vec();
        for entry in &entries {
            file.extend_from_slice(&record(entry).unwrap());
        }

        let (back, whole) = read_all(&file).unwrap();
        assert_eq!(whole, file.len());
        for (a, b) in back.iter().zip(&entries) {
            assert_eq!(record(a).unwrap().len(), record(b).unwrap().len());
        }
        assert!(
            matches!(&back[2], Entry::Delete { collection, id: found } if collection == "é" && *found == id)
        );
        assert!(
            matches!(&back[3], Entry::DeleteMany { ids, .. } if ids.len() == 2 && ids[0] == id)
        );
        assert!(matches!(&back[4], Entry::DeleteMany { ids, .. } if ids.is_empty()));
        assert!(
            matches!(&back[5], Entry::CreateIndex { fields, unique: false, .. } if fields == &["a.b"])
        );
        assert!(
            matches!(&back[6], Entry::PutUser { name, user } if name == "alice" && *user == a_user(Role::ReadWrite))
        );
        assert!(matches!(&back[7], Entry::DropUser { name } if name == "alice"));
        assert!(
            matches!(&back[8], Entry::Replace { collection, doc } if collection == "c" && doc.fields.len() == 1)
        );
        assert!(matches!(&back[9], Entry::Drop { collection } if collection == "c"));
        assert!(matches!(&back[10], Entry::DropDatabase));
    }

    #[test]
    fn the_tags_of_old_entries_did_not_change_when_new_ones_came() {
        let id = ObjectId::new();
        let doc = Document::new();
        let c = || String::from("c");
        let tags = [
            (Entry::Insert { collection: c(), doc: doc.clone() }, 1),
            (Entry::Update { collection: c(), filter: doc.clone(), update: doc.clone() }, 2),
            (Entry::Delete { collection: c(), id }, 3),
            (Entry::DeleteMany { collection: c(), ids: vec![id] }, 4),
            (Entry::CreateIndex { collection: c(), fields: vec![c()], unique: false }, 5),
            (Entry::PutUser { name: c(), user: a_user(Role::Read) }, 22),
            (Entry::DropUser { name: c() }, 7),
            (Entry::Replace { collection: c(), doc }, 8),
            (Entry::Drop { collection: c() }, 9),
            (Entry::DropDatabase, 10),
        ];
        for (entry, tag) in tags {
            assert_eq!(entry.encode()[0], tag);
        }
    }

    #[test]
    fn many_entries_in_one_append_read_back_like_single_ones() {
        let path = temp("append_all");
        let (mut log, _) = open(&path).unwrap();
        log.append(&insert(1, "a")).unwrap();
        log.append_all(&[insert(2, "b"), insert(3, "c")]).unwrap();
        log.append_all(&[]).unwrap();
        log.append(&insert(4, "d")).unwrap();
        assert_eq!(log.len(), 4);
        drop(log);

        let (log, entries) = open(&path).unwrap();
        assert_eq!(numbers(&entries), vec![1, 2, 3, 4]);
        assert_eq!(log.len(), 4);
        fs::remove_file(&path).unwrap();
    }

    fn names(fields: &[&str]) -> Vec<String> {
        fields
            .iter()
            .map(|field| field.to_string())
            .collect()
    }

    #[test]
    fn a_create_index_entry_from_before_unique_and_compound_still_reads() {
        let mut old = vec![5];
        put_string(&mut old, "users");
        put_string(&mut old, "address.zip");
        let entry = Entry::decode(&old).unwrap();
        assert!(
            matches!(&entry, Entry::CreateIndex { collection, fields, unique: false }
                if collection == "users" && fields == &["address.zip"])
        );
        assert_eq!(entry.encode(), old);

        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&raw_record(&old));
        let (entries, whole) = read_all(&file).unwrap();
        assert_eq!(whole, file.len());
        assert!(
            matches!(&entries[0], Entry::CreateIndex { fields, unique: false, .. } if fields.len() == 1)
        );
    }

    #[test]
    fn unique_compound_and_dropped_indexes_read_back() {
        let create = |fields: &[&str], unique: bool| Entry::CreateIndex {
            collection: String::from("c"),
            fields: names(fields),
            unique,
        };
        let entries = [
            create(&["a"], true),
            create(&["a", "b.c"], false),
            create(&["a", "b", "c"], true),
            Entry::DropIndex { collection: String::from("c"), fields: names(&["a"]) },
            Entry::DropIndex { collection: String::from("c"), fields: names(&["a", "b"]) },
        ];
        for entry in &entries {
            let back = Entry::decode(&entry.encode()).unwrap();
            assert_eq!(back.encode(), entry.encode());
        }
        let back = Entry::decode(&entries[2].encode()).unwrap();
        assert!(
            matches!(&back, Entry::CreateIndex { fields, unique: true, .. } if fields == &["a", "b", "c"])
        );
        let back = Entry::decode(&entries[4].encode()).unwrap();
        assert!(matches!(&back, Entry::DropIndex { fields, .. } if fields == &["a", "b"]));

        let mut bad = entries[0].encode();
        bad[6] = 2;
        assert!(Entry::decode(&bad).is_err());
        let mut short = entries[1].encode();
        short.truncate(short.len() - 2);
        assert!(Entry::decode(&short).is_err());
    }

    fn a_user(role: Role) -> User {
        User {
            grants: vec![Grant::all(role)],
            salt: vec![1, 2, 3, 4, 5, 6, 7, 8],
            iterations: 15000,
            stored_key: [9; 32],
            server_key: [10; 32],
        }
    }

    #[test]
    fn a_user_with_a_role_that_does_not_exist_is_refused() {
        let mut bytes = (Entry::PutUser {
            name: String::from("a"),
            user: a_user(Role::Read),
        }).encode();
        // the op, the name (4 + 1), the count (4), the database (4 + 1), then the role
        assert_eq!(bytes[15], 0);
        bytes[15] = 3;
        assert!(Entry::decode(&bytes).is_err());

        // no iterations
        let mut bytes = (Entry::PutUser {
            name: String::from("a"),
            user: a_user(Role::Read),
        }).encode();
        bytes[16..20].copy_from_slice(&[0, 0, 0, 0]);
        assert!(Entry::decode(&bytes).is_err());
    }

    // what the binary of 0.3.0 wrote for a user: the name, one role, then the keys
    fn old_user_entry(role: u8) -> Vec<u8> {
        let mut bytes = vec![6];
        put_string(&mut bytes, "alice");
        bytes.push(role);
        put_u32(&mut bytes, 15000);
        put_u32(&mut bytes, 8);
        bytes.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        bytes.extend_from_slice(&[9; 32]);
        bytes.extend_from_slice(&[10; 32]);
        bytes
    }

    #[test]
    fn a_user_with_one_role_from_before_grants_reads_as_a_grant_on_every_database() {
        for role in [Role::Read, Role::ReadWrite, Role::Admin] {
            let entry = Entry::decode(&old_user_entry(role.byte())).unwrap();
            let Entry::PutUser { name, user } = entry else { panic!("not a user") };
            assert_eq!(name, "alice");
            assert_eq!(user, a_user(role));
            assert_eq!(user.grants, vec![Grant::all(role)]);
        }
        assert!(Entry::decode(&old_user_entry(3)).is_err());
    }

    #[test]
    fn a_user_is_written_with_its_grants_and_reads_back_with_them() {
        let mut user = a_user(Role::Read);
        user.grants = vec![
            Grant { db: String::from("shop"), collection: None, role: Role::ReadWrite },
            Grant { db: String::from("logs"), collection: None, role: Role::Read },
            Grant::all(Role::Read)
        ];
        let bytes = (Entry::PutUser { name: String::from("alice"), user: user.clone() }).encode();
        assert_eq!(bytes[0], 22);
        let Entry::PutUser { user: back, .. } = Entry::decode(&bytes).unwrap() else {
            panic!("not a user")
        };
        assert_eq!(back, user);
    }

    #[test]
    fn a_user_with_no_grants_or_a_grant_on_a_name_that_is_not_a_database_is_refused() {
        let mut user = a_user(Role::Read);
        user.grants = Vec::new();
        let bytes = (Entry::PutUser { name: String::from("a"), user: user.clone() }).encode();
        assert!(Entry::decode(&bytes).is_err());
        for bad in ["", "a b", "admin"] {
            user.grants = vec![
                Grant { db: bad.to_string(), collection: None, role: Role::Read }
            ];
            let bytes = (Entry::PutUser { name: String::from("a"), user: user.clone() }).encode();
            assert!(Entry::decode(&bytes).is_err(), "{:?}", bad);
        }
    }

    fn scoped(db: &str, collection: &str, role: Role) -> Grant {
        Grant { db: db.to_string(), collection: Some(collection.to_string()), role }
    }

    #[test]
    fn a_user_with_a_collection_grant_is_written_in_a_new_form_and_reads_back_with_it() {
        let mut user = a_user(Role::Read);
        user.grants = vec![
            Grant { db: String::from("shop"), collection: None, role: Role::Read },
            scoped("shop", "orders", Role::ReadWrite),
            scoped("logs", "app", Role::Read)
        ];
        let bytes = (Entry::PutUser { name: String::from("alice"), user: user.clone() }).encode();
        assert_eq!(bytes[0], 23);
        let Entry::PutUser { name, user: back } = Entry::decode(&bytes).unwrap() else {
            panic!("not a user")
        };
        assert_eq!(name, "alice");
        assert_eq!(back, user);

        // without one, the form is the one older versions read
        user.grants = vec![Grant::all(Role::Read)];
        let bytes = (Entry::PutUser { name: String::from("alice"), user }).encode();
        assert_eq!(bytes[0], 22);
    }

    #[test]
    fn a_collection_grant_that_cannot_exist_is_refused_when_read() {
        let mut user = a_user(Role::Read);
        for bad in [
            scoped("*", "orders", Role::Read),
            scoped("shop", "orders", Role::Admin),
            scoped("a b", "orders", Role::Read),
        ] {
            user.grants = vec![bad.clone()];
            let bytes = (Entry::PutUser { name: String::from("a"), user: user.clone() }).encode();
            assert!(Entry::decode(&bytes).is_err(), "{:?}", bad);
        }
    }

    #[test]
    fn every_flipped_bit_in_a_log_is_caught() {
        let path = temp("bit_flips");
        let whole = sample_log(&path);
        fs::remove_file(&path).unwrap();

        assert_eq!(read_all(&whole).unwrap().0.len(), 6);
        let last = whole.len() - record(&insert(5, "last é日😀")).unwrap().len();
        for i in 0..whole.len() {
            for bit in 0..8 {
                let mut bad = whole.clone();
                bad[i] ^= 1 << bit;
                if i >= last + 8 {
                    let (entries, kept) = read_all(&bad).unwrap();
                    assert_eq!((entries.len(), kept), (5, last), "byte {} bit {}", i, bit);
                } else {
                    assert!(read_all(&bad).is_err(), "byte {} bit {}", i, bit);
                }
            }
        }
    }

    #[test]
    fn a_wrong_checksum_is_refused_and_a_log_from_before_is_named() {
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&record(&insert(1, "x")).unwrap());
        let first_end = file.len();
        file.extend_from_slice(&record(&insert(2, "y")).unwrap());
        file[first_end - 1] ^= 1;
        assert!(read_all(&file).err().unwrap().message().contains("record 1"));

        let old = br#"{"collection":"c","doc":{"n":1},"op":"insert"}	0badf00d
"#;
        let error = read_all(old).err().unwrap();
        assert!(error.message().contains("older version"), "{}", error);
        assert!(read_all(b"FERRITE2").is_err());
        assert!(read_all(b"").is_err());
    }

    #[test]
    fn a_log_made_before_binary_does_not_open_and_is_left_alone() {
        let path = temp("old_format");
        let old = br#"{"collection":"c","doc":{"n":1},"op":"insert"}	0badf00d
"#;
        fs::write(&path, old).unwrap();
        let error = open(&path).err().unwrap();
        assert!(error.message().contains("older version"), "{}", error);
        assert_eq!(fs::read(&path).unwrap(), old);
        fs::remove_file(&path).unwrap();
    }

    fn sample_log(path: &Path) -> Vec<u8> {
        let (mut log, _) = open(path).unwrap();
        for (n, text) in ["plain", "é", "日本語", "😀 emoji", "tab\tand \"quotes\"", "last é日😀"]
            .iter()
            .enumerate() {
            log.append(&insert(n as i64, text)).unwrap();
        }
        drop(log);
        fs::read(path).unwrap()
    }

    #[test]
    fn a_new_log_is_just_the_magic() {
        let path = temp("new");
        let (log, entries) = open(&path).unwrap();
        assert!(entries.is_empty());
        drop(log);
        assert_eq!(fs::read(&path).unwrap(), MAGIC);
        drop(open(&path).unwrap());
        assert_eq!(fs::read(&path).unwrap(), MAGIC);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_crash_at_any_byte_leaves_a_log_that_opens_and_takes_writes() {
        let path = temp("every_offset");
        let whole = sample_log(&path);
        let mut ends = Vec::new();
        let mut end = MAGIC.len();
        for (n, text) in ["plain", "é", "日本語", "😀 emoji", "tab\tand \"quotes\"", "last é日😀"]
            .iter()
            .enumerate() {
            end += record(&insert(n as i64, text))
                .unwrap()
                .len();
            ends.push(end);
        }
        assert_eq!(end, whole.len());

        for cut in 0..=whole.len() {
            fs::write(&path, &whole[..cut]).unwrap();
            let expected = ends
                .iter()
                .filter(|end| **end <= cut)
                .count();

            let (mut log, entries) = match open(&path) {
                Ok(opened) => opened,
                Err(e) => panic!("cut at {} of {}: {}", cut, whole.len(), e),
            };
            assert_eq!(
                numbers(&entries),
                (0..expected as i64).collect::<Vec<_>>(),
                "cut at {}",
                cut
            );

            // and the next entry does not end up glued to what a crash left
            log.append(&insert(99, "after")).unwrap();
            drop(log);
            let (_, again) = open(&path).unwrap();
            assert_eq!(again.len(), expected + 1, "cut at {}", cut);
            assert_eq!(numbers(&again).last(), Some(&99), "cut at {}", cut);
        }
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_last_record_that_is_whole_but_wrong_is_cut_like_a_short_one() {
        let path = temp("whole_but_wrong");
        let whole = sample_log(&path);
        let last = whole.len() - record(&insert(5, "last é日😀")).unwrap().len();

        let mut bad_sum = whole.clone();
        *bad_sum.last_mut().unwrap() ^= 1;
        let mut bad_payload = whole.clone();
        bad_payload[last + 10] ^= 1;
        let mut zeros_after = whole[..last].to_vec();
        zeros_after.extend_from_slice(&[0; 300]);
        let mut zeros_inside = whole.clone();
        zeros_inside.extend_from_slice(&[0; 300]);
        zeros_inside[last + 12..last + 20].fill(0);

        for damaged in [bad_sum, bad_payload, zeros_after, zeros_inside] {
            fs::write(&path, &damaged).unwrap();
            let (mut log, entries) = open(&path).unwrap();
            assert_eq!(numbers(&entries), vec![0, 1, 2, 3, 4]);
            assert_eq!(fs::read(&path).unwrap(), &whole[..last]);
            log.append(&insert(99, "after")).unwrap();
            drop(log);
            assert_eq!(numbers(&open(&path).unwrap().1), vec![0, 1, 2, 3, 4, 99]);
        }

        // but a bad record with good ones after it is damage, not a cut
        let mut middle = whole.clone();
        middle[MAGIC.len() + 10] ^= 1;
        fs::write(&path, &middle).unwrap();
        assert!(open(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), middle);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_log_that_is_open_cannot_be_opened_again_not_even_after_compaction() {
        let path = temp("locked");
        let (mut log, _) = open(&path).unwrap();
        let error = open(&path).err().unwrap();
        assert!(error.message().contains("in use"), "{}", error);

        log.compact(vec![insert(1, "one")].into_iter()).unwrap();
        assert!(open(&path).is_err());
        log.append(&insert(2, "two")).unwrap();

        drop(log);
        assert_eq!(numbers(&open(&path).unwrap().1), vec![1, 2]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_group_sync_thread_that_cannot_start_shuts_the_log_and_ends_the_waiting() {
        let path = temp("group_start");
        let (mut log, _) = Log::open_all(&path, SyncPolicy::Group).unwrap();
        let durable = log.durable().unwrap();
        log.append(&insert(1, "one")).unwrap();
        durable.wait(1).unwrap();

        log.fail_clone = true;
        assert!(log.compact(vec![insert(1, "one")].into_iter()).is_err());
        assert!(log.healthy().is_err());
        assert!(log.append(&insert(2, "two")).is_err());
        assert!(durable.wait(2).is_err());
        drop(log);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn waiting_for_a_sync_that_never_comes_gives_up() {
        let state = State {
            appended: 3,
            bytes: 8,
            durable: 1,
            failed: None,
            stop: false,
            fail_sync: false,
        };
        let durable = Durable(
            Arc::new(Shared {
                state: Mutex::new(state),
                work: Condvar::new(),
                synced: Condvar::new(),
                mark: Arc::new(Mark::new(8)),
            })
        );
        assert!(durable.wait_for(1, Duration::from_millis(20)).is_ok());
        let error = durable.wait_for(3, Duration::from_millis(50)).unwrap_err();
        assert!(error.message().contains("did not sync"), "{}", error);
    }

    #[test]
    fn a_file_that_is_not_a_log_is_refused_and_left_alone() {
        let path = temp("not_a_log");
        for content in [
            "my notes, not a log".as_bytes().to_vec(),
            b"first line\nsecond line\n".to_vec(),
            b"abc".to_vec(),
            vec![0xff, 0xfe, 0xfd],
            b"{\"a\":1}\n".to_vec(),
            b"FERRITE2 and more".to_vec(),
        ] {
            fs::write(&path, &content).unwrap();
            assert!(open(&path).is_err(), "{:?}", String::from_utf8_lossy(&content));
            assert_eq!(fs::read(&path).unwrap(), content, "the file was changed");
        }
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_refused_log_is_not_repaired_first() {
        let path = temp("refused_untouched");
        let whole = sample_log(&path);

        let mut damaged = whole.clone();
        damaged[20] ^= 0x01;
        damaged.extend_from_slice(&[9, 0, 0, 0, 1]);
        fs::write(&path, &damaged).unwrap();
        let error = open(&path).err().unwrap();
        assert!(error.message().contains("record"), "{}", error);
        assert_eq!(fs::read(&path).unwrap(), damaged);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_bad_length_in_the_middle_is_not_taken_for_a_torn_end() {
        let path = temp("bad_length");
        let whole = sample_log(&path);
        let mut damaged = whole.clone();
        damaged[MAGIC.len() + 3] = 0x7f;
        fs::write(&path, &damaged).unwrap();
        assert!(open(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), damaged, "good records were cut off");
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_write_that_fails_half_way_is_taken_back_and_nothing_more_is_written() {
        let path = temp("half_write");
        let (mut log, _) = open(&path).unwrap();
        log.append(&insert(1, "one")).unwrap();
        let good_length = fs::metadata(&path).unwrap().len();

        log.fail_next_write_after(25);
        let error = log.append(&insert(2, "two")).unwrap_err();
        assert!(matches!(error, Error::Storage(_)));
        assert!(error.message().contains("cannot write log"), "{}", error);
        assert_eq!(fs::metadata(&path).unwrap().len(), good_length);

        // the disk has room again, but memory has parted from the log, so it stays shut
        assert!(log.healthy().is_err());
        let error = log.append(&insert(3, "three")).unwrap_err();
        assert!(error.message().contains("restart"), "{}", error);
        assert_eq!(fs::metadata(&path).unwrap().len(), good_length);
        assert!(log.compact(std::iter::empty()).is_err());
        drop(log);

        let (_, entries) = open(&path).unwrap();
        assert_eq!(numbers(&entries), vec![1]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_write_that_fails_before_anything_is_written_is_handled_too() {
        let path = temp("no_write");
        let (mut log, _) = open(&path).unwrap();
        log.append(&insert(1, "one")).unwrap();
        log.fail_next_write_after(0);
        assert!(log.append(&insert(2, "two")).is_err());
        assert!(log.healthy().is_err());
        drop(log);
        assert_eq!(numbers(&open(&path).unwrap().1), vec![1]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_failed_sync_on_the_timer_shuts_the_log() {
        let path = temp("timer_sync");
        let (mut log, _) = Log::open_all(
            &path,
            SyncPolicy::Every(Duration::from_millis(5))
        ).unwrap();
        log.append(&insert(1, "one")).unwrap();
        assert!(log.healthy().is_ok());

        log.sync_failed.store(true, Ordering::Release);
        assert!(log.healthy().is_err());
        assert!(log.append(&insert(2, "two")).is_err());
        assert!(log.compact(std::iter::empty()).is_err());
        drop(log);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn followers_are_not_given_a_write_whose_sync_failed() {
        let path = temp("mark_sync");
        let (mut log, _) = open(&path).unwrap();
        log.append(&insert(1, "one")).unwrap();
        let (_, synced) = log.mark().read();
        assert_eq!(synced, fs::metadata(&path).unwrap().len());

        log.fail_sync = true;
        assert!(log.append(&insert(2, "two")).is_err());
        assert_eq!(log.mark().read().1, synced);
        assert!(log.healthy().is_err());
        drop(log);
        fs::remove_file(&path).unwrap();

        let path = temp("mark_group_sync");
        let (mut log, _) = Log::open_all(&path, SyncPolicy::Group).unwrap();
        let durable = log.durable().unwrap();
        log.append(&insert(1, "one")).unwrap();
        durable.wait(1).unwrap();
        let (_, synced) = log.mark().read();
        assert_eq!(synced, fs::metadata(&path).unwrap().len());

        durable.0.state.lock().unwrap().fail_sync = true;
        log.append(&insert(2, "two")).unwrap();
        assert!(durable.wait(2).is_err());
        assert_eq!(log.mark().read().1, synced);
        assert!(fs::metadata(&path).unwrap().len() > synced);
        drop(log);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_rewrite_between_reading_the_end_and_the_generation_is_never_a_new_end_with_the_old_generation() {
        let mark = Mark::new(100);
        let (generation, end) = mark.read_with(|| {
            mark.generation.fetch_add(1, Ordering::AcqRel);
            mark.end.store(30, Ordering::Release);
        });
        assert!(generation == 1 || end == 100, "generation {} with end {}", generation, end);
        assert_eq!(mark.read(), (1, 30));
    }

    #[test]
    fn a_failed_sync_for_group_commit_shuts_the_log() {
        let path = temp("group_sync");
        let (mut log, _) = Log::open_all(&path, SyncPolicy::Group).unwrap();
        log.durable().unwrap().0.state.lock().unwrap().failed = Some(
            String::from("cannot sync log: test")
        );
        assert!(log.healthy().is_err());
        assert!(log.append(&insert(1, "one")).is_err());
        drop(log);
        fs::remove_file(&path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_log_is_private_to_its_owner_and_compaction_keeps_the_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp("permissions");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let (mut log, _) = open(&path).unwrap();
        log.append(&insert(1, "one")).unwrap();
        assert_eq!(mode(&path) & 0o077, 0, "{:o}", mode(&path));

        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        log.compact(vec![insert(1, "one")].into_iter()).unwrap();
        assert_eq!(mode(&path), 0o640);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        log.compact(vec![insert(1, "one")].into_iter()).unwrap();
        assert_eq!(mode(&path), 0o600);
        log.append(&insert(2, "two")).unwrap();
        drop(log);
        assert_eq!(numbers(&open(&path).unwrap().1), vec![1, 2]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn compaction_keeps_the_length_so_that_a_later_failed_write_is_undone_right() {
        let path = temp("length_after_compact");
        let (mut log, _) = open(&path).unwrap();
        for n in 0..5 {
            log.append(&insert(n, "x")).unwrap();
        }
        log.compact(vec![insert(0, "x"), insert(1, "x")].into_iter()).unwrap();
        let length = fs::metadata(&path).unwrap().len();

        log.fail_next_write_after(10);
        assert!(log.append(&insert(9, "y")).is_err());
        assert_eq!(fs::metadata(&path).unwrap().len(), length);
        drop(log);
        assert_eq!(numbers(&open(&path).unwrap().1), vec![0, 1]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_group_is_one_record_that_reads_back_as_its_entries() {
        let path = temp("group");
        let (mut log, _) = open(&path).unwrap();
        log.append(&insert(1, "a")).unwrap();
        log.append_group(&[insert(2, "b"), insert(3, "c")]).unwrap();
        log.append_group(&[]).unwrap();
        log.append(&insert(4, "d")).unwrap();
        assert_eq!(log.len(), 4);
        drop(log);

        let size = fs::metadata(&path).unwrap().len() as usize;
        let group = record_group(&[insert(2, "b"), insert(3, "c")]).unwrap();
        let single = record(&insert(1, "a")).unwrap().len() * 2;
        assert_eq!(size, MAGIC.len() + single + group.len());

        let (log, entries) = open(&path).unwrap();
        assert_eq!(numbers(&entries), vec![1, 2, 3, 4]);
        assert_eq!(log.len(), 4);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_group_has_its_own_tag_and_old_tags_are_still_read() {
        assert_eq!(group_payload(&[insert(1, "a")])[0], 30);
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&record(&insert(1, "a")).unwrap());
        file.extend_from_slice(&record_group(&[insert(2, "b")]).unwrap());
        file.extend_from_slice(&record(&insert(3, "c")).unwrap());
        let (entries, whole) = read_all(&file).unwrap();
        assert_eq!(numbers(&entries), vec![1, 2, 3]);
        assert_eq!(whole, file.len());
    }

    #[test]
    fn a_group_cut_at_any_byte_is_all_or_nothing() {
        let path = temp("group_cut");
        let first = record(&insert(0, "before")).unwrap();
        let group = record_group(&[insert(1, "a"), insert(2, "é日"), insert(3, "c")]).unwrap();
        let mut whole = MAGIC.to_vec();
        whole.extend_from_slice(&first);
        whole.extend_from_slice(&group);
        let start = MAGIC.len() + first.len();

        for cut in start..=whole.len() {
            fs::write(&path, &whole[..cut]).unwrap();
            let (mut log, entries) = open(&path).unwrap();
            let expected = if cut == whole.len() { vec![0, 1, 2, 3] } else { vec![0] };
            assert_eq!(numbers(&entries), expected, "cut at {} of {}", cut, whole.len());

            log.append(&insert(99, "after")).unwrap();
            drop(log);
            let (_, again) = open(&path).unwrap();
            assert_eq!(numbers(&again).last(), Some(&99), "cut at {}", cut);
            assert_eq!(again.len(), expected.len() + 1, "cut at {}", cut);
        }
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn every_flipped_bit_in_a_group_is_caught() {
        let group = record_group(&[insert(1, "a"), insert(2, "b")]).unwrap();
        let mut whole = MAGIC.to_vec();
        whole.extend_from_slice(&record(&insert(0, "before")).unwrap());
        let start = whole.len();
        whole.extend_from_slice(&group);

        for i in start..whole.len() {
            for bit in 0..8 {
                let mut bad = whole.clone();
                bad[i] ^= 1 << bit;
                // a flipped bit in the last record is either refused or, as a torn end, drops all of it
                if let Ok((entries, kept)) = read_all(&bad) {
                    let found = (numbers(&entries), kept);
                    assert_eq!(found, (vec![0], start), "byte {} bit {}", i, bit);
                }
            }
        }
    }

    #[test]
    fn a_group_inside_a_group_or_with_too_many_entries_is_refused() {
        let inner = group_payload(&[insert(1, "a")]);
        let mut nested = vec![GROUP];
        put_u32(&mut nested, 1);
        put_u32(&mut nested, inner.len() as u32);
        nested.extend_from_slice(&inner);
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&raw_record(&nested));
        assert!(read_all(&file).is_err());

        let mut lying = vec![GROUP];
        put_u32(&mut lying, 1_000_000);
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&raw_record(&lying));
        assert!(read_all(&file).is_err());
    }

    #[test]
    fn records_are_read_back_whole_from_any_record_boundary() {
        let path = temp("read_at");
        let (mut log, _) = open(&path).unwrap();
        log.append(&insert(1, "a")).unwrap();
        log.append_group(&[insert(2, "b"), insert(3, "c")]).unwrap();
        log.append(&insert(4, "d")).unwrap();
        let (generation, end) = log.mark().read();
        assert_eq!((generation, end), (0, fs::metadata(&path).unwrap().len()));

        let mut file = File::open(&path).unwrap();
        let all = read_records_at(&mut file, 8, end, 1 << 20).unwrap();
        assert_eq!(all, fs::read(&path).unwrap()[8..]);
        let records = decode_records(&all).unwrap();
        assert_eq!(records.iter().map(Vec::len).collect::<Vec<_>>(), vec![1, 2, 1]);

        // a small limit still gives whole records, at least one, and walking on from there gets all of it
        let mut pos = 8;
        let mut joined = Vec::new();
        while pos < end {
            let part = read_records_at(&mut file, pos, end, 10).unwrap();
            assert!(!part.is_empty());
            assert!(decode_records(&part).is_ok());
            pos += part.len() as u64;
            joined.extend(part);
        }
        assert_eq!(joined, all);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_record_cut_short_or_changed_is_not_decoded() {
        let bytes = record_group(&[insert(1, "a"), insert(2, "b")]).unwrap();
        for cut in 1..bytes.len() {
            assert!(decode_records(&bytes[..cut]).is_err(), "cut at {}", cut);
        }
        for bit in 0..bytes.len() * 8 {
            let mut flipped = bytes.clone();
            flipped[bit / 8] ^= 1 << (bit % 8);
            assert!(decode_records(&flipped).is_err(), "bit {}", bit);
        }
        assert!(decode_records(&[]).unwrap().is_empty());
    }

    #[test]
    fn the_checksum_before_a_position_tells_a_rewritten_log_from_the_same_one() {
        let path = temp("checksum_before");
        let (mut log, _) = open(&path).unwrap();
        for n in 0..5 {
            log.append(&insert(n, "same")).unwrap();
        }
        let (end, sum) = position(&path).unwrap();
        assert_ne!(sum, 0);
        let mut file = File::open(&path).unwrap();
        assert_eq!(checksum_before(&mut file, end).unwrap(), Some(sum));
        assert_eq!(checksum_before(&mut file, 8).unwrap(), Some(0));
        assert_eq!(checksum_before(&mut file, end + 100).unwrap(), None);
        assert_eq!(checksum_before(&mut file, 9).unwrap(), None);

        let before = log.mark().read();
        log.compact((0..3).map(|n| insert(n, "fewer"))).unwrap();
        let after = log.mark().read();
        assert_eq!(after.0, before.0 + 1);
        assert!(after.1 < end);
        let mut file = File::open(&path).unwrap();
        assert_eq!(checksum_before(&mut file, end).unwrap(), None);
        let (len, _) = position(&path).unwrap();
        assert_eq!(len, after.1);
        drop(log);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn raw_records_are_appended_as_they_are() {
        let (from, to) = (temp("raw_from"), temp("raw_to"));
        let (mut leader, _) = open(&from).unwrap();
        leader.append(&insert(1, "a")).unwrap();
        leader.append_group(&[insert(2, "b"), insert(3, "c")]).unwrap();
        let (_, end) = leader.mark().read();
        let bytes = read_records_at(&mut File::open(&from).unwrap(), 8, end, 1 << 20).unwrap();

        let (mut replica, _) = open(&to).unwrap();
        replica.append_raw(&bytes, 3).unwrap();
        assert_eq!(replica.len(), 3);
        assert_eq!(replica.mark().read().1, end);
        drop((leader, replica));
        assert_eq!(fs::read(&from).unwrap(), fs::read(&to).unwrap());
        let (_, entries) = open(&to).unwrap();
        assert_eq!(numbers(&entries), vec![1, 2, 3]);
        fs::remove_file(&from).unwrap();
        fs::remove_file(&to).unwrap();
    }

    #[test]
    fn sync_text_is_group_or_milliseconds() {
        assert!(matches!(SyncPolicy::parse("group"), Some(SyncPolicy::Group)));
        assert!(matches!(SyncPolicy::parse("0"), Some(SyncPolicy::Always)));
        assert!(matches!(SyncPolicy::parse("250"), Some(SyncPolicy::Every(d)) if d == Duration::from_millis(250)));
        assert!(SyncPolicy::parse("").is_none());
        assert!(SyncPolicy::parse("fast").is_none());
        assert!(SyncPolicy::parse("-5").is_none());
    }
}
