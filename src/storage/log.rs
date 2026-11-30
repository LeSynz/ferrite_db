use std::fs::{ self, File, OpenOptions };
use std::io::{ BufWriter, Read, Write };
use std::path::{ Path, PathBuf };
use std::sync::{ Arc, Condvar, Mutex };
use std::sync::atomic::{ AtomicBool, Ordering };
use std::sync::mpsc::{ self, Receiver, RecvTimeoutError, Sender };
use std::thread::{ self, JoinHandle };
use std::time::Duration;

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

    fn from_line(line: &str) -> Result<Entry, String> {
        let Value::Document(entry) = from_json(line)? else {
            return Err(String::from("entry is not a document"));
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
                    return Err(String::from("deleteMany needs a list of ids"));
                };
                let ids = items.iter().map(|item| {
                    match item {
                        Value::ObjectId(id) => Ok(*id),
                        _ => Err(String::from("deleteMany ids must be ids")),
                    }
                });
                Ok(Entry::DeleteMany { collection, ids: ids.collect::<Result<_, _>>()? })
            }
            "createIndex" =>
                Ok(Entry::CreateIndex { collection, field: entry.text_field("field")? }),
            op => Err(format!("unknown op {}", op)),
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
        self.0.state.lock().unwrap().appended
    }

    pub fn wait(&self, upto: u64) -> Result<(), String> {
        let mut state = self.0.state.lock().unwrap();
        while state.durable < upto {
            if let Some(e) = &state.failed {
                return Err(e.clone());
            }
            state = self.0.synced.wait(state).unwrap();
        }
        Ok(())
    }
}

pub struct Log {
    path: PathBuf,
    file: File,
    policy: SyncPolicy,
    dirty: Arc<AtomicBool>,
    syncer: Option<Syncer>,
    shared: Option<Arc<Shared>>,
    group_thread: Option<JoinHandle<()>>,
    entries: usize,
}

impl Log {
    pub fn open(path: &Path, policy: SyncPolicy) -> Result<(Log, Vec<Entry>), String> {
        let name = path.display();
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)
            .map_err(|e| format!("cannot open {}: {}", name, e))?;

        let mut text = String::new();
        file.read_to_string(&mut text).map_err(|e| format!("cannot read {}: {}", name, e))?;

        // a crash can leave a partial last line, drop it
        let complete = text.rfind('\n').map_or(0, |i| i + 1);
        if complete < text.len() {
            file.set_len(complete as u64).map_err(|e| format!("cannot repair {}: {}", name, e))?;
        }

        let mut entries = Vec::new();
        for (i, line) in text[..complete].lines().enumerate() {
            let entry = Entry::from_line(line).map_err(|e|
                format!("corrupt log {} on line {}: {}", name, i + 1, e)
            )?;
            entries.push(entry);
        }

        let dirty = Arc::new(AtomicBool::new(false));
        let syncer = start_syncer(&file, policy, &dirty)?;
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
            syncer,
            shared,
            group_thread: None,
            entries: entries.len(),
        };
        log.start_group()?;
        Ok((log, entries))
    }

    // entries in the file, including ones a later entry made pointless
    pub fn len(&self) -> usize {
        self.entries
    }

    pub fn durable(&self) -> Option<Durable> {
        self.shared.clone().map(Durable)
    }

    pub fn append(&mut self, entry: &Entry) -> Result<(), String> {
        if let Some(shared) = &self.shared {
            if let Some(e) = &shared.state.lock().unwrap().failed {
                return Err(e.clone());
            }
        }

        let mut line = entry.to_line();
        line.push('\n');

        self.file.write_all(line.as_bytes()).map_err(|e| format!("cannot write log: {}", e))?;
        self.entries += 1;

        match self.policy {
            SyncPolicy::Every(_) if self.syncer.is_some() => {
                self.dirty.store(true, Ordering::Release);
                Ok(())
            }
            SyncPolicy::Group if self.shared.is_some() => {
                if let Some(shared) = &self.shared {
                    shared.state.lock().unwrap().appended += 1;
                    shared.work.notify_one();
                }
                Ok(())
            }
            _ => self.file.sync_data().map_err(|e| format!("cannot sync log: {}", e)),
        }
    }

    // Replaces the log with `entries`. The new file is written and synced on
    // the side, then renamed over the old one, so a crash leaves either the
    // old log or the new one, never half of each.
    pub fn compact(&mut self, entries: impl Iterator<Item = Entry>) -> Result<(), String> {
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);

        let (new_file, count) = match write_new(&tmp, entries) {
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
            self.syncer = start_syncer(&self.file, self.policy, &self.dirty)?;
            self.start_group()?;
            return Err(format!("cannot replace {}: {}", self.path.display(), e));
        }

        self.file = new_file;
        self.entries = count;
        self.dirty.store(false, Ordering::Release);
        self.syncer = start_syncer(&self.file, self.policy, &self.dirty)?;

        // everything is in the new file, which is already synced
        if let Some(shared) = &self.shared {
            let mut state = shared.state.lock().unwrap();
            if state.failed.is_none() {
                state.durable = state.appended;
            }
            shared.synced.notify_all();
        }
        self.start_group()?;
        sync_dir(&self.path)
    }

    fn start_group(&mut self) -> Result<(), String> {
        let Some(shared) = &self.shared else {
            return Ok(());
        };

        shared.state.lock().unwrap().stop = false;
        let file = self.file.try_clone().map_err(|e| format!("cannot start log sync: {}", e))?;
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
            shared.state.lock().unwrap().stop = true;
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

// Writes a whole new log, syncs it, and returns a handle to append to it.
fn write_new(path: &Path, entries: impl Iterator<Item = Entry>) -> Result<(File, usize), String> {
    let name = path.display();
    let file = File::create(path).map_err(|e| format!("cannot create {}: {}", name, e))?;

    let mut out = BufWriter::new(file);
    let mut count = 0;
    for entry in entries {
        let mut line = entry.to_line();
        line.push('\n');
        out.write_all(line.as_bytes()).map_err(|e| format!("cannot write {}: {}", name, e))?;
        count += 1;
    }

    let file = out.into_inner().map_err(|e| format!("cannot write {}: {}", name, e.into_error()))?;
    file.sync_all().map_err(|e| format!("cannot sync {}: {}", name, e))?;

    let appender = OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|e| format!("cannot open {}: {}", name, e))?;
    Ok((appender, count))
}

// makes a rename survive a power cut
fn sync_dir(path: &Path) -> Result<(), String> {
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| format!("cannot sync {}: {}", dir.display(), e))
}

fn start_syncer(
    file: &File,
    policy: SyncPolicy,
    dirty: &Arc<AtomicBool>
) -> Result<Option<Syncer>, String> {
    let SyncPolicy::Every(interval) = policy else {
        return Ok(None);
    };

    let file = file.try_clone().map_err(|e| format!("cannot start log sync: {}", e))?;
    let (stop, stopped) = mpsc::channel();
    let dirty = Arc::clone(dirty);
    let handle = thread::spawn(move || sync_loop(file, interval, dirty, stopped));
    Ok(Some((stop, handle)))
}

// One sync covers every write that arrived while the last one was running.
fn group_loop(file: File, shared: Arc<Shared>) {
    let mut state = shared.state.lock().unwrap();
    loop {
        while state.appended == state.durable && !state.stop {
            state = shared.work.wait(state).unwrap();
        }
        if state.appended == state.durable {
            return;
        }

        let target = state.appended;
        drop(state);
        let result = file.sync_data();

        state = shared.state.lock().unwrap();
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

fn sync_loop(file: File, interval: Duration, dirty: Arc<AtomicBool>, stopped: Receiver<()>) {
    loop {
        let done = stopped.recv_timeout(interval) == Err(RecvTimeoutError::Disconnected);
        if dirty.swap(false, Ordering::Acquire) {
            if let Err(e) = file.sync_data() {
                eprintln!("cannot sync log: {}", e);
            }
        }
        if done {
            return;
        }
    }
}
