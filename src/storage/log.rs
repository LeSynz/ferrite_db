use std::fs::{ self, File, OpenOptions };
use std::io::{ self, BufWriter, Read, Write };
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
use crate::document::json::{ from_json, to_json };
use crate::document::object_id::ObjectId;
use crate::document::value::Value;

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
}

impl Entry {
    fn to_line(&self) -> String {
        let text = |s: &str| Value::String(s.to_string());

        let entry = match self {
            Entry::Insert { collection, doc } =>
                Document::from_pairs(
                    vec![
                        ("op", text("insert")),
                        ("collection", text(collection)),
                        ("doc", Value::Document(doc.clone()))
                    ]
                ),
            Entry::Update { collection, filter, update } =>
                Document::from_pairs(
                    vec![
                        ("op", text("update")),
                        ("collection", text(collection)),
                        ("filter", Value::Document(filter.clone())),
                        ("update", Value::Document(update.clone()))
                    ]
                ),
            Entry::Delete { collection, id } =>
                Document::from_pairs(
                    vec![
                        ("op", text("delete")),
                        ("collection", text(collection)),
                        ("id", Value::ObjectId(*id))
                    ]
                ),
            Entry::DeleteMany { collection, ids } =>
                Document::from_pairs(
                    vec![
                        ("op", text("deleteMany")),
                        ("collection", text(collection)),
                        (
                            "ids",
                            Value::Array(
                                ids
                                    .iter()
                                    .map(|id| Value::ObjectId(*id))
                                    .collect()
                            ),
                        )
                    ]
                ),
            Entry::CreateIndex { collection, field } =>
                Document::from_pairs(
                    vec![
                        ("op", text("createIndex")),
                        ("collection", text(collection)),
                        ("field", text(field))
                    ]
                ),
        };
        to_json(&Value::Document(entry))
    }

    fn from_line(line: &str) -> Result<Entry, Error> {
        let Value::Document(entry) = from_json(line)? else {
            return Err(Error::storage("entry is not a document"));
        };

        let collection = entry.text_field("collection")?;
        match entry.text_field("op")?.as_str() {
            "insert" => Ok(Entry::Insert { collection, doc: entry.doc_field("doc")? }),
            "update" =>
                Ok(Entry::Update {
                    collection,
                    filter: entry.doc_field("filter")?,
                    update: entry.doc_field("update")?,
                }),
            "delete" => Ok(Entry::Delete { collection, id: entry.id_field("id")? }),
            "deleteMany" => {
                let Some(Value::Array(items)) = entry.fields.get("ids") else {
                    return Err(Error::storage("deleteMany needs a list of ids"));
                };
                let ids = items.iter().map(|item| {
                    match item {
                        Value::ObjectId(id) => Ok(*id),
                        _ => Err(Error::storage("deleteMany ids must be ids")),
                    }
                });
                Ok(Entry::DeleteMany { collection, ids: ids.collect::<Result<_, _>>()? })
            }
            "createIndex" =>
                Ok(Entry::CreateIndex { collection, field: entry.text_field("field")? }),
            op => Err(Error::storage(format!("unknown op {}", op))),
        }
    }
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

// Every line is the entry, a tab, and the CRC-32 of the entry as 8 hex digits. JSON
// writes a tab inside a string as \t, so the last tab on a line is always this one.
// A flipped bit, or a half-written line, no longer passes for data.
fn record(entry: &Entry) -> String {
    let json = entry.to_line();
    format!("{}\t{:08x}\n", json, crc32(json.as_bytes()))
}

fn parse_record(line: &str) -> Result<Entry, Error> {
    let Some((json, sum)) = line.rsplit_once('\t') else {
        return Err(Error::storage("there is no checksum"));
    };
    // lower case only: a bit flipped in a digit that is a letter must not still pass
    if sum.len() != 8 || !sum.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(Error::storage("the checksum is not 8 lower case hex digits"));
    }
    let expected = u32::from_str_radix(sum, 16).map_err(|_| Error::storage("bad checksum"))?;
    if crc32(json.as_bytes()) != expected {
        return Err(Error::storage("the checksum does not match"));
    }
    Entry::from_line(json)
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
    pub fn open(path: &Path, policy: SyncPolicy) -> Result<(Log, Vec<Entry>), Error> {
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
        if !existed {
            sync_dir(path)?;
        }

        let mut bytes = Vec::new();
        file
            .read_to_end(&mut bytes)
            .map_err(|e| Error::storage(format!("cannot read {}: {}", name, e)))?;

        // A line that ends in a newline was written whole. What comes after the last
        // newline may be the start of an entry that a crash cut off.
        let complete = bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        let text = std::str::from_utf8(&bytes[..complete]).map_err(|e| {
            let line =
                bytes[..e.valid_up_to()]
                    .iter()
                    .filter(|b| **b == b'\n')
                    .count() + 1;
            Error::storage(format!("corrupt log {} on line {}: it is not text", name, line))
        })?;

        let mut entries = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let entry = parse_record(line).map_err(|e|
                Error::storage(format!("corrupt log {} on line {}: {}", name, i + 1, e))
            )?;
            entries.push(entry);
        }

        // Nothing is changed in the file until every line has been read and found good.
        let tail = &bytes[complete..];
        let mut length = complete as u64;
        if !tail.is_empty() {
            let whole = std::str
                ::from_utf8(tail)
                .ok()
                .and_then(|text| parse_record(text).ok());
            match whole {
                // all of it is there, only the newline is missing
                Some(entry) => {
                    file
                        .write_all(b"\n")
                        .map_err(|e| Error::storage(format!("cannot repair {}: {}", name, e)))?;
                    entries.push(entry);
                    length += (tail.len() as u64) + 1;
                }
                // a crash in the middle of an entry
                None if tail[0] == b'{' => {
                    file
                        .set_len(complete as u64)
                        .map_err(|e| Error::storage(format!("cannot repair {}: {}", name, e)))?;
                }
                // not the start of an entry, so most likely not a log at all
                None => {
                    return Err(
                        Error::storage(
                            format!("{} does not look like a ferrite log, it ends in something that is not an entry", name)
                        )
                    );
                }
            }
        }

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
            entries: entries.len(),
            bytes: length,
            broken: None,
            #[cfg(test)]
            fail_after: None,
        };
        log.start_group()?;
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

        let record = record(entry);
        if let Err(e) = self.write_record(record.as_bytes()) {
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
    let mut count = 0;
    let mut bytes = 0u64;
    for entry in entries {
        let line = record(&entry);
        out
            .write_all(line.as_bytes())
            .map_err(|e| Error::storage(format!("cannot write {}: {}", name, e)))?;
        bytes += line.len() as u64;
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
        Log::open(path, SyncPolicy::Always)
    }

    #[test]
    fn crc32_is_the_standard_one() {
        assert_eq!(crc32(b"123456789"), 0xcbf43926);
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"a"), 0xe8b7be43);
        assert_eq!(crc32(&[0u8; 32]), 0x190a55ad);
    }

    #[test]
    fn a_record_ends_in_its_checksum_and_reads_back() {
        let line = record(&insert(7, "tab\there"));
        assert!(line.ends_with('\n'));
        let body = line.trim_end_matches('\n');
        let (json, sum) = body.rsplit_once('\t').unwrap();
        assert_eq!(sum.len(), 8);
        assert_eq!(sum, format!("{:08x}", crc32(json.as_bytes())));
        assert_eq!(numbers(&[parse_record(body).unwrap()]), vec![7]);
    }

    #[test]
    fn every_flipped_bit_in_a_record_is_caught() {
        let line = record(&insert(1, "héllo 日本 😀 \"quoted\" and a tab\t"));
        let body = line.trim_end_matches('\n').as_bytes().to_vec();
        for i in 0..body.len() {
            for bit in 0..8 {
                let mut bad = body.clone();
                bad[i] ^= 1 << bit;
                // a flip can make bytes that are not text, which is as caught as anything
                let caught = match std::str::from_utf8(&bad) {
                    Ok(text) => parse_record(text).is_err(),
                    Err(_) => true,
                };
                assert!(caught, "byte {} bit {}", i, bit);
            }
        }
    }

    #[test]
    fn lines_with_no_or_a_wrong_checksum_are_refused() {
        let json = insert(1, "x").to_line();
        for line in [
            json.clone(),
            format!("{}\t", json),
            format!("{}\t0000", json),
            format!("{}\t{:08x}", json, crc32(json.as_bytes()) ^ 1),
            format!("{}\t+{:07x}", json, crc32(json.as_bytes()) & 0x0fffffff),
            format!("{}\t{:08X}x", json, crc32(json.as_bytes())),
            String::from("\t"),
            String::new(),
        ] {
            assert!(parse_record(&line).is_err(), "{:?}", line);
        }
        assert!(parse_record(&format!("{}\t{:08x}", json, crc32(json.as_bytes()))).is_ok());
        // and a changed case is a change
        assert!(parse_record(&format!("{}\t{:08X}", json, crc32(json.as_bytes()))).is_err());
    }

    #[test]
    fn a_log_made_before_checksums_does_not_open() {
        let path = temp("old_format");
        fs::write(&path, format!("{}\n", insert(1, "x").to_line())).unwrap();
        let error = open(&path).err().unwrap();
        assert!(
            error.message().contains("line 1") && error.message().contains("checksum"),
            "{}",
            error
        );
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
    fn a_crash_at_any_byte_leaves_a_log_that_opens_and_takes_writes() {
        let path = temp("every_offset");
        let whole = sample_log(&path);
        let ends: Vec<usize> = whole
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'\n')
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(ends.len(), 6);

        for cut in 0..=whole.len() {
            fs::write(&path, &whole[..cut]).unwrap();
            let complete = ends
                .iter()
                .filter(|end| **end <= cut)
                .count();

            let (mut log, entries) = match open(&path) {
                Ok(opened) => opened,
                Err(e) => panic!("cut at {} of {}: {}", cut, whole.len(), e),
            };
            // exactly the entries that were written whole, and the one that lost only its newline
            let lost_newline = ends.iter().any(|end| *end == cut + 1);
            let expected = complete + usize::from(lost_newline);
            assert_eq!(entries.len(), expected, "cut at {}", cut);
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
    fn a_whole_last_entry_that_only_lacks_its_newline_is_kept() {
        let path = temp("no_newline");
        let whole = sample_log(&path);
        fs::write(&path, &whole[..whole.len() - 1]).unwrap();

        let (log, entries) = open(&path).unwrap();
        assert_eq!(entries.len(), 6);
        drop(log);
        assert_eq!(fs::read(&path).unwrap(), whole);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_file_that_is_not_a_log_is_refused_and_left_alone() {
        let path = temp("not_a_log");
        for content in [
            "my notes, not a log".as_bytes().to_vec(),
            b"first line\nsecond line\n".to_vec(),
            b"first line\nsecond line".to_vec(),
            vec![0xff, 0xfe, 0xfd],
            b"{\"a\":1}\n".to_vec(),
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

        // a bad line in the middle, and then a torn end
        let mut damaged = whole.clone();
        damaged[10] ^= 0x01;
        damaged.extend_from_slice(b"{\"torn");
        fs::write(&path, &damaged).unwrap();
        assert!(open(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), damaged);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn text_that_is_cut_inside_a_character_in_the_middle_is_corruption_with_a_line_number() {
        let path = temp("cut_char_inside");
        let whole = sample_log(&path);
        // the first line holds nothing but ASCII, the é is in the second
        let second_start =
            whole
                .iter()
                .position(|b| *b == b'\n')
                .unwrap() + 1;
        let e_at =
            whole[second_start..]
                .windows(2)
                .position(|w| w == "é".as_bytes())
                .unwrap() + second_start;
        let mut damaged = whole.clone();
        damaged.remove(e_at + 1);
        fs::write(&path, &damaged).unwrap();

        let error = open(&path).err().unwrap();
        assert!(error.message().contains("line 2"), "{}", error);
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
        let (mut log, _) = Log::open(&path, SyncPolicy::Every(Duration::from_millis(5))).unwrap();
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
        let (mut log, _) = Log::open(&path, SyncPolicy::Group).unwrap();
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
