use std::fs::{ self, File, OpenOptions };
use std::io::{ self, BufReader, BufWriter, Read, Write };
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{ Path, PathBuf };
use std::sync::{ Arc, Condvar, Mutex, MutexGuard };
use std::sync::atomic::{ AtomicBool, Ordering };
use std::sync::mpsc::{ self, Receiver, RecvTimeoutError, Sender };
use std::thread::{ self, JoinHandle };
use std::time::Duration;

use crate::error::Error;
use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::users::{ Role, User };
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
        field: String,
    },
    DeleteMany {
        collection: String,
        ids: Vec<ObjectId>,
    },
    // sets a user, new or changed
    PutUser {
        name: String,
        user: User,
    },
    DropUser {
        name: String,
    },
}

const INSERT: u8 = 1;
const UPDATE: u8 = 2;
const DELETE: u8 = 3;
const DELETE_MANY: u8 = 4;
const CREATE_INDEX: u8 = 5;
const PUT_USER: u8 = 6;
const DROP_USER: u8 = 7;

impl Entry {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Entry::Insert { collection, doc } => {
                out.push(INSERT);
                put_string(&mut out, collection);
                put_document(&mut out, doc);
            }
            Entry::Update { collection, filter, update } => {
                out.push(UPDATE);
                put_string(&mut out, collection);
                put_document(&mut out, filter);
                put_document(&mut out, update);
            }
            Entry::Delete { collection, id } => {
                out.push(DELETE);
                put_string(&mut out, collection);
                put_id(&mut out, id);
            }
            Entry::DeleteMany { collection, ids } => {
                out.push(DELETE_MANY);
                put_string(&mut out, collection);
                put_u32(&mut out, ids.len() as u32);
                for id in ids {
                    put_id(&mut out, id);
                }
            }
            Entry::CreateIndex { collection, field } => {
                out.push(CREATE_INDEX);
                put_string(&mut out, collection);
                put_string(&mut out, field);
            }
            Entry::PutUser { name, user } => {
                out.push(PUT_USER);
                put_string(&mut out, name);
                out.push(user.role.byte());
                put_u32(&mut out, user.iterations);
                put_u32(&mut out, user.salt.len() as u32);
                out.extend_from_slice(&user.salt);
                out.extend_from_slice(&user.stored_key);
                out.extend_from_slice(&user.server_key);
            }
            Entry::DropUser { name } => {
                out.push(DROP_USER);
                put_string(&mut out, name);
            }
        }
        out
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
            CREATE_INDEX => Entry::CreateIndex { collection, field: reader.string()? },
            // the first name in an entry is a user's here, not a collection's
            PUT_USER => Entry::PutUser { name: collection, user: read_user(&mut reader)? },
            DROP_USER => Entry::DropUser { name: collection },
            op => {
                return Err(Error::storage(format!("unknown op {}", op)));
            }
        };
        reader.finish()?;
        Ok(entry)
    }
}

fn read_user(reader: &mut Reader) -> Result<User, Error> {
    let role = Role::from_byte(reader.byte()?).ok_or_else(|| Error::storage("unknown role"))?;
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
    Ok(User { role, salt, iterations, stored_key, server_key })
}

#[derive(Clone, Copy)]
pub enum SyncPolicy {
    Always,
    Every(Duration),
    Group,
}

type Syncer = (Sender<()>, JoinHandle<()>);

// A thread that panics while it holds the lock poisons it, and `unwrap` would then
// panic in every thread that comes after. What is behind the lock is a few counters
// that are never left half changed, so it is safe to go on with them.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct State {
    appended: u64,
    durable: u64,
    failed: Option<String>,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    // wakes the sync thread
    work: Condvar,
    // wakes the writers waiting on it
    synced: Condvar,
}

// Lets a connection wait until its write is on disk, after letting go of the
// database lock so that other writers can add to the same sync.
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
        let mut state = locked(&self.0.state);
        while state.durable < upto {
            if let Some(e) = &state.failed {
                return Err(Error::storage(e.clone()));
            }
            state = self.0.synced.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        Ok(())
    }
}

// The file starts with MAGIC and goes on with records. A record is the length of the
// entry, the checksum of that length, the entry, and the checksum of the entry, all
// numbers as u32 little endian. The length has a checksum of its own so that a
// flipped bit in it is told apart from an entry that a crash cut short: only a
// length that checks out can say that the rest of the file is missing.
const MAGIC: &[u8; 8] = b"FERRITE1";

fn record(entry: &Entry) -> Result<Vec<u8>, Error> {
    let payload = entry.encode();
    let Ok(len) = u32::try_from(payload.len()) else {
        return Err(Error::limit("an entry is too big for the log"));
    };

    let mut out = Vec::with_capacity(payload.len() + 12);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&crc32(&len.to_le_bytes()).to_le_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&crc32(&payload).to_le_bytes());
    Ok(out)
}

// a record around bytes that are not necessarily an entry
#[cfg(test)]
pub fn raw_record(payload: &[u8]) -> Vec<u8> {
    let len = (payload.len() as u32).to_le_bytes();
    [&len[..], &crc32(&len).to_le_bytes(), payload, &crc32(payload).to_le_bytes()].concat()
}

// how many entries a log file has right now
#[cfg(test)]
pub fn count_records(path: &Path) -> usize {
    read_all(&fs::read(path).unwrap()).map_or(0, |(entries, _)| entries.len())
}

// Reads the records after the magic one at a time and gives each entry to `apply`, so
// the log is never all in memory at once. Says how many entries there were and how
// much of the file was whole records, which is less than all of it when a crash cut
// the last one off.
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
            return Err(fail(&format!("record {}: the checksum does not match", n)));
        }

        let entry = Entry::decode(&payload).map_err(|e| fail(&format!("record {}: {}", n, e)))?;
        apply(entry)?;
        count += 1;
        pos += 8 + (len as u64) + 4;
    }
    Ok((count, pos))
}

// the same, for bytes that are already in memory
#[cfg(test)]
pub fn read_all(bytes: &[u8]) -> Result<(Vec<Entry>, usize), Error> {
    let mut entries = Vec::new();
    let (_, whole) = read_records(bytes, bytes.len() as u64, "test", |entry| {
        entries.push(entry);
        Ok(())
    })?;
    Ok((entries, whole as usize))
}

const CRC_TABLE: [u32; 256] = crc_table();

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if (c & 1) == 1 { 0xedb88320 ^ (c >> 1) } else { c >> 1 };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in data {
        crc = CRC_TABLE[((crc ^ (*byte as u32)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

pub struct Log {
    path: PathBuf,
    file: File,
    policy: SyncPolicy,
    dirty: Arc<AtomicBool>,
    // set by the sync thread of `Every` when a sync fails
    sync_failed: Arc<AtomicBool>,
    syncer: Option<Syncer>,
    shared: Option<Arc<Shared>>,
    group_thread: Option<JoinHandle<()>>,
    entries: usize,
    // how long the file is, as far as complete entries go
    bytes: u64,
    // once something has gone wrong with the file, nothing more is written to it
    broken: Option<String>,
    // makes the next write stop after this many bytes, like a disk that fills up
    #[cfg(test)]
    fail_after: Option<usize>,
}

impl Log {
    // Gives every entry in the file to `apply`, in order, and then returns the log.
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
                file
                    .set_len(whole)
                    .map_err(|e| Error::storage(format!("cannot repair {}: {}", name, e)))?;
            }
            (entries, whole)
        };

        let dirty = Arc::new(AtomicBool::new(false));
        let sync_failed = Arc::new(AtomicBool::new(false));
        let syncer = start_syncer(&file, policy, &dirty, &sync_failed)?;
        let shared = matches!(policy, SyncPolicy::Group).then(|| {
            let state = State { appended: 0, durable: 0, failed: None, stop: false };
            Arc::new(Shared {
                state: Mutex::new(state),
                work: Condvar::new(),
                synced: Condvar::new(),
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
            broken: None,
            #[cfg(test)]
            fail_after: None,
        };
        log.start_group()?;
        Ok(log)
    }

    // `open` for tests, which want the entries in a list
    #[cfg(test)]
    pub fn open_all(path: &Path, policy: SyncPolicy) -> Result<(Log, Vec<Entry>), Error> {
        let mut entries = Vec::new();
        let log = Log::open(path, policy, |entry| {
            entries.push(entry);
            Ok(())
        })?;
        Ok((log, entries))
    }

    // the next write puts down this many bytes and then fails, like a full disk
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

    // After a write or a sync has failed, the data on disk may be missing something
    // that memory has, so the log takes no more writes until a restart reads what is
    // really there. (The change that was being logged is in memory already.)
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
        if let Err(e) = self.write_record(&record) {
            // part of it may be in the file, and the next entry would be glued on to it
            let _ = self.file.set_len(self.bytes);
            return Err(self.break_log(format!("cannot write log: {}", e)));
        }
        self.bytes += record.len() as u64;
        self.entries += 1;

        match self.policy {
            SyncPolicy::Every(_) if self.syncer.is_some() => {
                self.dirty.store(true, Ordering::Release);
                Ok(())
            }
            SyncPolicy::Group if self.shared.is_some() => {
                if let Some(shared) = &self.shared {
                    locked(&shared.state).appended += 1;
                    shared.work.notify_one();
                }
                Ok(())
            }
            _ => {
                match self.file.sync_data() {
                    Ok(()) => Ok(()),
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

    // Replaces the log with `entries`. The new file is written and synced on
    // the side, then renamed over the old one, so a crash leaves either the
    // old log or the new one, never half of each.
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
        self.dirty.store(false, Ordering::Release);
        self.syncer = start_syncer(&self.file, self.policy, &self.dirty, &self.sync_failed)?;

        // everything is in the new file, which is already synced
        if let Some(shared) = &self.shared {
            let mut state = locked(&shared.state);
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
        let file = self.file
            .try_clone()
            .map_err(|e| Error::storage(format!("cannot start log sync: {}", e)))?;
        let shared = Arc::clone(shared);
        self.group_thread = Some(thread::spawn(move || group_loop(file, shared)));
        Ok(())
    }

    fn stop_syncer(&mut self) {
        // closing the channel makes the sync thread do a last sync and exit
        if let Some((stop, handle)) = self.syncer.take() {
            drop(stop);
            let _ = handle.join();
        }

        // the same for the group sync thread, after it syncs what is left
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

// Writes a whole new log, syncs it, and returns a handle to append to it, how many
// entries it has and how long it is. It gets the permissions of the log it replaces
// before anything is written to it, so nothing is ever readable that was not before.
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
    for entry in entries {
        let record = record(&entry)?;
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
    Ok((appender, count, bytes))
}

// makes a rename survive a power cut
fn sync_dir(path: &Path) -> Result<(), Error> {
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

        let target = state.appended;
        drop(state);
        let result = file.sync_data();

        state = locked(&shared.state);
        match result {
            Ok(()) => {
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
        if dirty.swap(false, Ordering::Acquire) {
            if let Err(e) = file.sync_data() {
                // what was in the file may be gone from the disk now, and a second sync
                // would not bring it back, so the log stops taking writes
                eprintln!("cannot sync log: {}", e);
                failed.store(true, Ordering::Release);
            }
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
            Entry::CreateIndex { collection: String::from("c"), field: String::from("a.b") },
            Entry::PutUser { name: String::from("alice"), user: a_user(Role::ReadWrite) },
            Entry::DropUser { name: String::from("alice") }
        ];
        let mut file = MAGIC.to_vec();
        for entry in &entries {
            file.extend_from_slice(&record(entry).unwrap());
        }

        let (back, whole) = read_all(&file).unwrap();
        assert_eq!(whole, file.len());
        // fields may come back in another order, but not changed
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
        assert!(matches!(&back[5], Entry::CreateIndex { field, .. } if field == "a.b"));
        assert!(
            matches!(&back[6], Entry::PutUser { name, user } if name == "alice" && *user == a_user(Role::ReadWrite))
        );
        assert!(matches!(&back[7], Entry::DropUser { name } if name == "alice"));
    }

    fn a_user(role: Role) -> User {
        User {
            role,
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
        // the op, the name (4 + 1), then the role
        assert_eq!(bytes[6], 0);
        bytes[6] = 3;
        assert!(Entry::decode(&bytes).is_err());

        // no iterations
        let mut bytes = (Entry::PutUser {
            name: String::from("a"),
            user: a_user(Role::Read),
        }).encode();
        bytes[7..11].copy_from_slice(&[0, 0, 0, 0]);
        assert!(Entry::decode(&bytes).is_err());
    }

    #[test]
    fn every_flipped_bit_in_a_log_is_caught() {
        let path = temp("bit_flips");
        let whole = sample_log(&path);
        fs::remove_file(&path).unwrap();

        assert_eq!(read_all(&whole).unwrap().0.len(), 6);
        for i in 0..whole.len() {
            for bit in 0..8 {
                let mut bad = whole.clone();
                bad[i] ^= 1 << bit;
                assert!(read_all(&bad).is_err(), "byte {} bit {}", i, bit);
            }
        }
    }

    #[test]
    fn a_wrong_checksum_is_refused_and_a_log_from_before_is_named() {
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&record(&insert(1, "x")).unwrap());
        let last = file.len() - 1;
        file[last] ^= 1;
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

    // a log with text that is more than one byte a character, as bytes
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
        // and opening it again changes nothing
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

        // a bad record in the middle, and then a torn end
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
        // the length of the first record, made to reach past the end of the file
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
        // the part that was written is gone again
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

        // what the sync thread does when fsync fails
        log.sync_failed.store(true, Ordering::Release);
        assert!(log.healthy().is_err());
        assert!(log.append(&insert(2, "two")).is_err());
        assert!(log.compact(std::iter::empty()).is_err());
        drop(log);
        fs::remove_file(&path).unwrap();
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
        // and what is appended after goes to the new file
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
}
