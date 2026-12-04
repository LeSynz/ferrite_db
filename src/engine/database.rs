use std::cell::Cell;
use std::collections::{ HashMap, HashSet };
use std::path::Path;
use std::sync::atomic::{ AtomicBool, AtomicU64, AtomicUsize, Ordering };
use std::sync::{
    Arc,
    Mutex,
    MutexGuard,
    RwLock,
    RwLockReadGuard,
    RwLockWriteGuard,
    TryLockError,
};

use super::collection::Collection;
use super::feed::{ Event, Feed };
use super::memory;
use crate::error::Error;
use crate::document::document::{ Document, bad_field_name };
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::query::aggregate::{ Change, Merge };
use crate::query::filter::validate;
use crate::query::find::FindOptions;
use crate::query::update::{
    apply_validated,
    now as now_ms,
    stamp_time,
    uses_filter,
    validate_update,
};
use crate::query::upsert::{ for_insert, seed };
use crate::storage::log::{ self, Durable, Entry, Log, Mark, SyncPolicy };

const COMPACT_MIN: usize = 10_000;

const LOG_IDS_MAX: usize = 64;

const INDEX_FIELDS_MAX: usize = 32;

const LOCK_TRIES: usize = 1000;

thread_local! {
    static POSITION: Cell<Option<u64>> = const { Cell::new(None) };
}

// a poisoned collection can be read but is not written to, a panic may have left it half changed
fn reading<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn poisoned(name: &str) -> Error {
    Error::storage(
        format!("collection {} was left half changed by a panic, restart the server", name)
    )
}

fn logging(log: &Mutex<Log>) -> MutexGuard<'_, Log> {
    log.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn logging_any<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
struct Recorded {
    entries: Vec<Entry>,
    events: Vec<Event>,
}

enum Held<'a> {
    Missing,
    Read(RwLockReadGuard<'a, Collection>),
    Write(RwLockWriteGuard<'a, Collection>),
}

impl Held<'_> {
    fn version(&self) -> u64 {
        match self {
            Held::Missing => 0,
            Held::Read(collection) => collection.version(),
            Held::Write(collection) => collection.version(),
        }
    }
}

// `&self` methods take their collection's lock, `&mut self` is the whole database. The log's lock is taken last, so no lock order can deadlock
pub struct Database {
    collections: HashMap<String, RwLock<Collection>>,
    log: Option<Mutex<Log>>,
    compact_min: usize,
    // after a compaction that failed, not again until the log is this long
    compact_retry_at: AtomicUsize,
    // set by `memory::watch` when the process is at its memory limit
    full: Arc<AtomicBool>,
    durable: Option<Durable>,
    live: AtomicUsize,
    logged: AtomicUsize,
    replayed: usize,
    closed: bool,
    feed: Arc<Feed>,
    clock: AtomicU64,
    // on a transaction's working copy, which has no log: what would be logged is kept here
    recorded: Option<Mutex<Recorded>>,
}

impl Database {
    pub fn new() -> Self {
        Database {
            collections: HashMap::new(),
            log: None,
            compact_min: COMPACT_MIN,
            compact_retry_at: AtomicUsize::new(0),
            full: Arc::new(AtomicBool::new(false)),
            durable: None,
            live: AtomicUsize::new(0),
            logged: AtomicUsize::new(0),
            replayed: 0,
            closed: false,
            feed: Arc::new(Feed::new("")),
            clock: AtomicU64::new(0),
            recorded: None,
        }
    }

    pub fn working(name: &str, full: Arc<AtomicBool>) -> Self {
        let mut db = Database::new();
        db.feed = Arc::new(Feed::recording_all(name));
        db.full = full;
        db.recorded = Some(Mutex::new(Recorded::default()));
        db
    }

    fn writing<'a>(
        &self,
        lock: &'a RwLock<Collection>,
        name: &str
    ) -> Result<RwLockWriteGuard<'a, Collection>, Error> {
        let mut target = lock.write().map_err(|_| poisoned(name))?;
        target.stamp(self.clock.fetch_add(1, Ordering::Relaxed) + 1);
        Ok(target)
    }

    pub fn open(path: &Path, policy: SyncPolicy) -> Result<Database, Error> {
        Database::open_with(path, policy, COMPACT_MIN)
    }

    // a replica never compacts, its log has to stay the bytes the leader has
    pub fn open_replica(path: &Path, policy: SyncPolicy) -> Result<Database, Error> {
        Database::open_with(path, policy, usize::MAX)
    }

    fn open_with(path: &Path, policy: SyncPolicy, compact_min: usize) -> Result<Database, Error> {
        let mut db = Database::new();
        db.compact_min = compact_min;
        let mut applied = 0;
        let log = Log::open(path, policy, |entry| {
            applied += 1;
            db.apply(entry).map_err(|e| {
                Error::storage(format!("entry {} of the log could not be applied: {}", applied, e))
            })
        })?;
        db.durable = log.durable();
        db.logged.store(log.len(), Ordering::Relaxed);
        db.replayed = log.len();
        db.log = Some(Mutex::new(log));
        db.count_live();
        db.compact_if_wanted();
        Ok(db)
    }

    fn collection(&mut self, name: &str) -> &mut Collection {
        self.collections
            .entry(name.to_string())
            .or_insert_with(|| RwLock::new(Collection::new()))
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn apply(&mut self, entry: Entry) -> Result<(), Error> {
        match entry {
            Entry::Insert { collection, doc } => {
                self.collection(&collection).replay_insert(doc)?;
            }
            Entry::Update { collection, filter, update } => {
                self.collection(&collection).replay_update(&filter, &update, None)?;
            }
            Entry::CreateIndex { collection, fields, unique } => {
                self.collection(&collection).replay_create_index(&fields, unique)?;
            }
            Entry::DropIndex { collection, fields } => {
                self.collection(&collection).drop_index(&fields);
            }
            Entry::Delete { collection, id } => {
                self.collection(&collection).delete(&id);
            }
            Entry::DeleteMany { collection, ids } => {
                let collection = self.collection(&collection);
                for id in &ids {
                    collection.delete(id);
                }
            }
            // logs from before there were databases hold the users, who live in the users log now
            Entry::PutUser { .. } | Entry::DropUser { .. } => {}
            Entry::Replace { collection, doc } => {
                let id = doc.id_field("_id")?;
                self.collection(&collection).replay_replace(&id, doc)?;
            }
            Entry::Drop { collection } => {
                self.collections.remove(&collection);
            }
            Entry::DropDatabase => {
                self.collections = HashMap::new();
            }
        }
        Ok(())
    }

    fn count_live(&mut self) {
        let mut live = 0;
        for cell in self.collections.values_mut() {
            let c = cell.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner());
            live += c.len() + c.index_count();
            // a replayed collection must not look new
            c.stamp(self.clock.fetch_add(1, Ordering::Relaxed) + 1);
        }
        self.live.store(live, Ordering::Relaxed);
    }

    pub fn recovered(&self) -> (usize, usize) {
        let documents = self.collections.values().map(|cell| reading(cell).len()).sum();
        (self.replayed, documents)
    }

    pub fn durable(&self) -> Option<Durable> {
        self.durable.clone()
    }

    pub fn mark(&self) -> Option<Arc<Mark>> {
        self.log.as_ref().map(|log| logging(log).mark())
    }

    // log records from a leader: applied one record at a time, then appended as they came
    pub fn apply_raw(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let records = log::decode_records(bytes)?;
        let count = records.iter().map(Vec::len).sum();
        let mut events = Vec::new();
        for record in records {
            for entry in record {
                if let Err(e) = self.apply_replicated(entry, &mut events) {
                    // what was applied before the failure is in memory, so watchers get it
                    self.feed.publish(events);
                    return Err(e);
                }
            }
        }
        self.feed.publish(events);
        match &self.log {
            Some(log) => logging(log).append_raw(bytes, count),
            None => Ok(()),
        }
    }

    // an update has no event of its own in the log, so it is built from the documents it changed
    fn apply_replicated(&mut self, entry: Entry, events: &mut Vec<Event>) -> Result<(), Error> {
        if !self.feed.recording() {
            return self.apply(entry);
        }
        let Entry::Update { collection, filter, update } = &entry else {
            let built = self.events_for(std::slice::from_ref(&entry));
            self.apply(entry)?;
            events.extend(built);
            return Ok(());
        };
        let feed = self.feed.clone();
        let mut left = feed.body_budget();
        let target = self.collection(collection);
        let ids = target.replay_update(filter, update, None)?;
        for id in ids {
            if let Some(doc) = target.get(&id) {
                let id = Some(Value::ObjectId(id));
                events.push(feed.event_with_body("update", Some(collection), id, doc, &mut left));
            }
        }
        Ok(())
    }

    pub fn take_position() -> Option<u64> {
        POSITION.take()
    }

    fn begin(&self) -> Result<(), Error> {
        POSITION.set(None);
        if self.closed {
            return Err(Error::invalid("the database was dropped"));
        }
        match &self.log {
            Some(log) => logging(log).healthy(),
            None => Ok(()),
        }
    }

    pub fn full_flag(&self) -> Arc<AtomicBool> {
        self.full.clone()
    }

    pub fn feed(&self) -> Arc<Feed> {
        self.feed.clone()
    }

    pub fn set_name(&mut self, name: &str) {
        self.feed = Arc::new(Feed::new(name));
    }

    pub fn share_full_flag(&mut self, full: Arc<AtomicBool>) {
        self.full = full;
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn close(&mut self) -> usize {
        if self.feed.recording() {
            self.feed.publish(vec![self.feed.event("dropDatabase", None, None, None)]);
        }
        self.feed.close(Error::invalid("the database was dropped"));
        let count = self.collection_names().len();
        self.collections = HashMap::new();
        self.live.store(0, Ordering::Relaxed);
        self.log = None;
        self.durable = None;
        self.closed = true;
        count
    }

    // deletes skip this check, they are how a full database gets smaller
    fn has_room(&self) -> Result<(), Error> {
        if self.full.load(Ordering::Relaxed) {
            memory::refused();
            return Err(Error::limit("the server is at its memory limit, delete something first"));
        }
        Ok(())
    }

    // failed changes are not logged, and holding the collection lock keeps the log in order
    fn log(&self, entry: Entry) -> Result<(), Error> {
        self.log_with(entry, |entry| self.events_for(std::slice::from_ref(entry)))
    }

    // `events` runs once the entry is in the log, with the log still locked, so events come in log order and a watcher that starts meanwhile misses none
    fn log_with(
        &self,
        entry: Entry,
        events: impl FnOnce(&Entry) -> Vec<Event>
    ) -> Result<(), Error> {
        if let Some(recorded) = &self.recorded {
            let mut recorded = logging_any(recorded);
            recorded.events.extend(events(&entry));
            recorded.entries.push(entry);
            return Ok(());
        }
        let Some(log) = &self.log else {
            self.feed.publish_with(|| events(&entry));
            return Ok(());
        };
        let mut log = logging(log);
        log.append(&entry)?;
        self.logged.store(log.len(), Ordering::Relaxed);
        // with the log still locked, so nothing else has been appended since
        POSITION.set(self.durable.as_ref().map(Durable::appended));
        self.feed.publish_with(|| events(&entry));
        Ok(())
    }

    fn log_all(&self, entries: Vec<Entry>) -> Result<(), Error> {
        if let Some(recorded) = &self.recorded {
            let mut recorded = logging_any(recorded);
            recorded.events.extend(self.events_for(&entries));
            recorded.entries.extend(entries);
            return Ok(());
        }
        let Some(log) = &self.log else {
            self.feed.publish_with(|| self.events_for(&entries));
            return Ok(());
        };
        let mut log = logging(log);
        log.append_all(&entries)?;
        self.logged.store(log.len(), Ordering::Relaxed);
        POSITION.set(self.durable.as_ref().map(Durable::appended));
        self.feed.publish_with(|| self.events_for(&entries));
        Ok(())
    }

    fn log_group(&self, entries: Vec<Entry>) -> Result<(), Error> {
        if self.recorded.is_some() {
            return self.log_all(entries);
        }
        self.append_group(&entries, || self.events_for(&entries))
    }

    fn append_group(
        &self,
        entries: &[Entry],
        events: impl FnOnce() -> Vec<Event>
    ) -> Result<(), Error> {
        let Some(log) = &self.log else {
            self.feed.publish_with(events);
            return Ok(());
        };
        let mut log = logging(log);
        log.append_group(entries)?;
        self.logged.store(log.len(), Ordering::Relaxed);
        POSITION.set(self.durable.as_ref().map(Durable::appended));
        self.feed.publish_with(events);
        Ok(())
    }

    // an update is logged as a filter, so `log_update` makes its own
    fn events_for(&self, entries: &[Entry]) -> Vec<Event> {
        let feed = &self.feed;
        let mut left = feed.body_budget();
        let mut events = Vec::with_capacity(entries.len());
        for entry in entries {
            match entry {
                Entry::Insert { collection, doc } => {
                    let id = doc.fields.get("_id").cloned();
                    events.push(feed.event_with_body("insert", Some(collection), id, doc, &mut left));
                }
                Entry::Replace { collection, doc } => {
                    let id = doc.fields.get("_id").cloned();
                    events.push(feed.event_with_body("replace", Some(collection), id, doc, &mut left));
                }
                Entry::Delete { collection, id } => {
                    events.push(
                        feed.event("delete", Some(collection), Some(Value::ObjectId(*id)), None)
                    );
                }
                Entry::DeleteMany { collection, ids } => {
                    for id in ids {
                        let id = Some(Value::ObjectId(*id));
                        events.push(feed.event("delete", Some(collection), id, None));
                    }
                }
                Entry::Drop { collection } => {
                    events.push(feed.event("drop", Some(collection), None, None));
                }
                Entry::CreateIndex { collection, fields, unique } => {
                    let mut event = feed.event("createIndex", Some(collection), None, None);
                    event.doc.fields.insert("fields", name_list(fields));
                    event.doc.fields.insert("unique", Value::Bool(*unique));
                    events.push(event);
                }
                Entry::DropIndex { collection, fields } => {
                    let mut event = feed.event("dropIndex", Some(collection), None, None);
                    event.doc.fields.insert("fields", name_list(fields));
                    events.push(event);
                }
                Entry::Update { .. } |
                Entry::PutUser { .. } |
                Entry::DropUser { .. } |
                Entry::DropDatabase => {}
            }
        }
        events
    }

    pub fn wants_compaction(&self) -> bool {
        let Some(log) = &self.log else {
            return false;
        };
        let len = self.logged.load(Ordering::Relaxed);
        if len < self.compact_min.max(self.compact_retry_at.load(Ordering::Relaxed)) {
            return false;
        }
        let needed = self.live.load(Ordering::Relaxed);
        len >= 2 * needed && logging(log).healthy().is_ok()
    }

    // the change already succeeded, so a failed compaction is only reported
    pub fn compact_if_wanted(&mut self) {
        if !self.wants_compaction() {
            return;
        }
        let len = self.logged.load(Ordering::Relaxed);
        if let Err(e) = self.compact() {
            eprintln!("cannot compact log: {}", e);
            // not on the very next write, each try rewrites everything under the write lock
            self.compact_retry_at.store(len + self.compact_min, Ordering::Relaxed);
        }
    }

    // rewrites the log as one entry per document and index, holding up everything while it runs
    pub fn compact(&mut self) -> Result<(), Error> {
        let Some(log) = &mut self.log else {
            return Err(Error::invalid("database has no log"));
        };
        let log = log.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner());
        // a collection that may be half changed must not become the only copy
        if self.collections.values().any(|c| c.is_poisoned()) {
            return Err(
                Error::storage("a collection was left half changed by a panic, not compacting")
            );
        }

        let entries = self.collections.iter_mut().flat_map(|(name, c)| {
            let c: &Collection = c.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner());
            let inserts = c
                .docs()
                .map(move |doc| Entry::Insert { collection: name.clone(), doc: doc.clone() });
            let indexes = c
                .index_specs()
                .into_iter()
                .map(move |(fields, unique)| Entry::CreateIndex {
                    collection: name.clone(),
                    fields,
                    unique,
                });
            inserts.chain(indexes)
        });
        log.compact(entries)?;
        self.logged.store(log.len(), Ordering::Relaxed);
        self.compact_retry_at.store(0, Ordering::Relaxed);
        Ok(())
    }

    pub fn has_collection(&self, name: &str) -> bool {
        self.collections.contains_key(name)
    }

    // made only here, so a lookup never sees the map change under it
    pub fn ensure_collection(&mut self, name: &str) {
        self.collection(name);
    }

    pub fn snapshot(&self, name: &str, max_docs: usize) -> Result<(u64, Collection), Error> {
        let Some(cell) = self.collections.get(name) else {
            return Ok((0, Collection::new()));
        };
        let copy = reading(cell);
        if copy.len() > max_docs {
            return Err(
                Error::limit(
                    format!("a transaction can't use a collection of over {} documents", max_docs)
                )
            );
        }
        Ok((copy.version(), copy.clone()))
    }

    pub fn put_collection(&mut self, name: &str, collection: Collection) {
        self.collections.insert(name.to_string(), RwLock::new(collection));
    }

    fn take_collection(&mut self, name: &str) -> Option<Collection> {
        let cell = self.collections.remove(name)?;
        Some(cell.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    pub fn written(&self) -> Vec<String> {
        let Some(recorded) = &self.recorded else {
            return Vec::new();
        };
        let mut names: Vec<String> = logging_any(recorded).entries
            .iter()
            .filter_map(|entry| entry.collection().map(str::to_string))
            .collect();
        names.sort();
        names.dedup();
        names
    }

    // never waits for a lock while holding another, so a commit can't deadlock with another commit or a read
    fn lock_for_commit(
        &self,
        names: &[&String],
        written: &HashSet<&str>
    ) -> Result<Vec<Held<'_>>, Error> {
        'again: for _ in 0..LOCK_TRIES {
            let mut held = Vec::with_capacity(names.len());
            for name in names {
                let Some(cell) = self.collections.get(name.as_str()) else {
                    held.push(Held::Missing);
                    continue;
                };
                if written.contains(name.as_str()) {
                    match cell.try_write() {
                        Ok(guard) => held.push(Held::Write(guard)),
                        Err(TryLockError::Poisoned(_)) => {
                            return Err(poisoned(name));
                        }
                        Err(TryLockError::WouldBlock) => {
                            drop(held);
                            drop(cell.write());
                            continue 'again;
                        }
                    }
                } else {
                    match cell.try_read() {
                        Ok(guard) => held.push(Held::Read(guard)),
                        Err(TryLockError::Poisoned(inner)) => {
                            held.push(Held::Read(inner.into_inner()));
                        }
                        Err(TryLockError::WouldBlock) => {
                            drop(held);
                            drop(cell.read());
                            continue 'again;
                        }
                    }
                }
            }
            return Ok(held);
        }
        Err(Error::conflict("the collections were too busy to commit, try again"))
    }

    // a written collection has to exist already, only a caller with the whole database can make one
    pub fn commit_in(
        &self,
        work: &mut Database,
        seen: &HashMap<String, u64>
    ) -> Result<usize, Error> {
        self.begin()?;
        let Some(recorded) = work.recorded.take() else {
            return Err(Error::invalid("not a transaction"));
        };
        let Recorded { entries, events } = recorded
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.full.load(Ordering::Relaxed) && entries.iter().any(Entry::adds) {
            memory::refused();
            return Err(Error::limit("the server is at its memory limit, delete something first"));
        }

        let written: HashSet<&str> = entries.iter().filter_map(Entry::collection).collect();
        let mut names: Vec<&String> = seen.keys().collect();
        names.sort();
        let mut held = self.lock_for_commit(&names, &written)?;
        for (name, held) in names.iter().zip(&held) {
            let gone = matches!(held, Held::Missing) && written.contains(name.as_str());
            if gone || held.version() != seen[*name] {
                return Err(
                    Error::conflict("another write changed what the transaction used, retry it")
                );
            }
        }

        if !entries.is_empty() {
            self.append_group(&entries, || events)?;
        }
        for (name, held) in names.iter().zip(held.iter_mut()) {
            if let Held::Write(target) = held {
                let Some(mut fresh) = work.take_collection(name) else {
                    continue;
                };
                self.live.fetch_sub(target.len() + target.index_count(), Ordering::Relaxed);
                self.live.fetch_add(fresh.len() + fresh.index_count(), Ordering::Relaxed);
                fresh.stamp(self.clock.fetch_add(1, Ordering::Relaxed) + 1);
                **target = fresh;
            }
        }
        Ok(entries.len())
    }

    fn cell(&self, name: &str) -> Result<&RwLock<Collection>, Error> {
        self.collections
            .get(name)
            .ok_or_else(|| Error::storage(format!("collection {} was not made first", name)))
    }

    pub fn insert_in(&self, collection: &str, mut doc: Document) -> Result<ObjectId, Error> {
        self.begin()?;
        self.has_room()?;
        doc.check_names()?;
        // replay needs the same _id
        doc.ensure_id();
        let mut target = self.writing(self.cell(collection)?, collection)?;
        self.insert_locked(&mut target, collection, doc)
    }

    fn insert_locked(
        &self,
        target: &mut Collection,
        collection: &str,
        doc: Document
    ) -> Result<ObjectId, Error> {
        let id = target.insert(doc.clone())?;
        self.live.fetch_add(1, Ordering::Relaxed);
        self.log(Entry::Insert { collection: collection.to_string(), doc })?;
        Ok(id)
    }

    pub fn update_in(
        &self,
        collection: &str,
        filter: &Document,
        update: &Document,
        limit: Option<usize>
    ) -> Result<usize, Error> {
        self.begin()?;
        self.has_room()?;
        // time is fixed before logging, so a replay stamps the same value
        let stamped = stamp_time(update, now_ms())?;
        let update = stamped.as_ref().unwrap_or(update);
        // a missing collection is not made, but a bad request still fails
        let Some(cell) = self.collections.get(collection) else {
            validate(filter)?;
            validate_update(update)?;
            return Ok(0);
        };
        let mut target = self.writing(cell, collection)?;
        let ids = target.update(filter, update, limit)?;
        self.log_update(&target, collection, filter, update, limit, &ids)?;
        Ok(ids.len())
    }

    fn log_update(
        &self,
        target: &Collection,
        collection: &str,
        filter: &Document,
        update: &Document,
        limit: Option<usize>,
        ids: &[ObjectId]
    ) -> Result<(), Error> {
        if ids.is_empty() {
            return Ok(());
        }
        let filter = if limit.is_some() || ids.len() <= LOG_IDS_MAX {
            logged_filter(ids, filter, uses_filter(update))
        } else {
            filter.clone()
        };
        let entry = Entry::Update {
            collection: collection.to_string(),
            filter,
            update: update.clone(),
        };
        // the document after the change, which only the locked collection has
        self.log_with(entry, |_| {
            let mut left = self.feed.body_budget();
            let mut events = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(doc) = target.get(id) {
                    let id = Some(Value::ObjectId(*id));
                    events.push(
                        self.feed.event_with_body("update", Some(collection), id, doc, &mut left)
                    );
                }
            }
            events
        })
    }

    pub fn upsert_in(
        &self,
        collection: &str,
        filter: &Document,
        update: &Document,
        limit: Option<usize>
    ) -> Result<(usize, Option<ObjectId>), Error> {
        self.begin()?;
        self.has_room()?;
        let stamped = stamp_time(update, now_ms())?;
        let update = stamped.as_ref().unwrap_or(update);
        let mut target = self.writing(self.cell(collection)?, collection)?;
        let ids = target.update(filter, update, limit)?;
        if !ids.is_empty() {
            self.log_update(&target, collection, filter, update, limit, &ids)?;
            return Ok((ids.len(), None));
        }

        let id = self.insert_seeded(&mut target, collection, filter, update)?;
        Ok((1, Some(id)))
    }

    fn insert_seeded(
        &self,
        target: &mut Collection,
        collection: &str,
        filter: &Document,
        update: &Document
    ) -> Result<ObjectId, Error> {
        let mut doc = seed(filter)?;
        let for_new = for_insert(update);
        apply_validated(&mut doc, for_new.as_ref().unwrap_or(update), filter)?;
        doc.check_names()?;
        doc.ensure_id();
        self.insert_locked(target, collection, doc)
    }

    pub fn delete_in(&self, collection: &str, id: &ObjectId) -> Result<bool, Error> {
        self.begin()?;
        let Some(cell) = self.collections.get(collection) else {
            return Ok(false);
        };
        let mut target = self.writing(cell, collection)?;
        if target.delete(id).is_none() {
            return Ok(false);
        }
        self.live.fetch_sub(1, Ordering::Relaxed);
        self.log(Entry::Delete { collection: collection.to_string(), id: *id })?;
        Ok(true)
    }

    pub fn delete_many_in(
        &self,
        collection: &str,
        filter: &Document,
        limit: Option<usize>
    ) -> Result<usize, Error> {
        self.begin()?;
        let Some(cell) = self.collections.get(collection) else {
            validate(filter)?;
            return Ok(0);
        };
        let mut target = self.writing(cell, collection)?;
        let ids = target.delete_many(filter, limit)?;
        let count = ids.len();
        if count > 0 {
            self.live.fetch_sub(count, Ordering::Relaxed);
            self.log(Entry::DeleteMany { collection: collection.to_string(), ids })?;
        }
        Ok(count)
    }

    pub fn create_index_in(
        &self,
        collection: &str,
        fields: &[String],
        unique: bool
    ) -> Result<bool, Error> {
        self.begin()?;
        self.has_room()?;
        check_index_fields(fields)?;
        let mut target = self.writing(self.cell(collection)?, collection)?;
        if !target.create_index(fields, unique)? {
            return Ok(false);
        }
        self.live.fetch_add(1, Ordering::Relaxed);
        self.log(Entry::CreateIndex {
            collection: collection.to_string(),
            fields: fields.to_vec(),
            unique,
        })?;
        Ok(true)
    }

    pub fn insert_many_in(
        &self,
        collection: &str,
        mut docs: Vec<Document>
    ) -> Result<Vec<ObjectId>, Error> {
        self.begin()?;
        self.has_room()?;
        for doc in &mut docs {
            doc.check_names()?;
            doc.ensure_id();
        }
        let mut target = self.writing(self.cell(collection)?, collection)?;
        let mut ids = Vec::with_capacity(docs.len());
        for doc in &docs {
            match target.insert(doc.clone()) {
                Ok(id) => ids.push(id),
                Err(e) => {
                    for id in &ids {
                        target.delete(id);
                    }
                    return Err(e);
                }
            }
        }
        self.live.fetch_add(ids.len(), Ordering::Relaxed);
        let entries: Vec<Entry> = docs
            .into_iter()
            .map(|doc| Entry::Insert { collection: collection.to_string(), doc })
            .collect();
        self.log_group(entries)?;
        Ok(ids)
    }

    // $out: the collection holds exactly `docs` afterwards and keeps its indexes. Built on the side first, so a clash on a unique index leaves it as it was
    pub fn replace_all_in(
        &self,
        collection: &str,
        mut docs: Vec<Document>
    ) -> Result<usize, Error> {
        self.begin()?;
        self.has_room()?;
        for doc in &mut docs {
            doc.ensure_id();
        }
        let mut target = self.writing(self.cell(collection)?, collection)?;
        if target.len() == 0 && docs.is_empty() {
            return Ok(0);
        }
        let specs = target.index_specs();
        let mut fresh = Collection::new();
        for (fields, unique) in &specs {
            fresh.create_index(fields, *unique)?;
        }
        for doc in &docs {
            fresh.insert(doc.clone())?;
        }
        let mut entries = vec![Entry::Drop { collection: collection.to_string() }];
        for (fields, unique) in specs {
            entries.push(Entry::CreateIndex { collection: collection.to_string(), fields, unique });
        }
        let written = docs.len();
        entries.extend(
            docs.into_iter().map(|doc| Entry::Insert { collection: collection.to_string(), doc })
        );
        // one record, so a crash leaves the old collection or the new one, and a refusal changes nothing
        self.log_group(entries)?;
        self.live.fetch_sub(target.len(), Ordering::Relaxed);
        self.live.fetch_add(written, Ordering::Relaxed);
        // a transaction that saw the old one has to see a change
        fresh.stamp(target.version());
        *target = fresh;
        Ok(written)
    }

    // $merge: all of `docs` are applied or none, and what changed is logged as inserts and replaces
    pub fn merge_in(
        &self,
        collection: &str,
        docs: Vec<Document>,
        how: &Merge
    ) -> Result<usize, Error> {
        self.begin()?;
        self.has_room()?;
        let mut target = self.writing(self.cell(collection)?, collection)?;
        let changes = how.apply(&mut target, docs)?;
        let mut inserted = 0;
        let mut entries = Vec::with_capacity(changes.len());
        for change in changes {
            let collection = collection.to_string();
            entries.push(match change {
                Change::Inserted(doc) => {
                    inserted += 1;
                    Entry::Insert { collection, doc }
                }
                Change::Replaced(doc) => Entry::Replace { collection, doc },
            });
        }
        if entries.is_empty() {
            return Ok(0);
        }
        self.live.fetch_add(inserted, Ordering::Relaxed);
        let count = entries.len();
        self.log_group(entries)?;
        Ok(count)
    }

    // the document before the change, or after it with `after`
    pub fn find_one_and_update_in(
        &self,
        collection: &str,
        filter: &Document,
        update: &Document,
        options: &FindOptions,
        upsert: bool,
        after: bool
    ) -> Result<Option<Document>, Error> {
        self.begin()?;
        self.has_room()?;
        let stamped = stamp_time(update, now_ms())?;
        let update = stamped.as_ref().unwrap_or(update);
        let Some(cell) = self.collections.get(collection) else {
            validate(filter)?;
            validate_update(update)?;
            return Ok(None);
        };
        let mut target = self.writing(cell, collection)?;
        let Some(id) = target.first(filter, options)? else {
            validate_update(update)?;
            if !upsert {
                return Ok(None);
            }
            let id = self.insert_seeded(&mut target, collection, filter, update)?;
            return Ok(if after { target.get(&id).cloned() } else { None });
        };

        let before = target.get(&id).cloned();
        let only = logged_filter(&[id], filter, uses_filter(update));
        target.update(&only, update, Some(1))?;
        self.log_update(&target, collection, filter, update, Some(1), &[id])?;
        Ok(if after { target.get(&id).cloned() } else { before })
    }

    pub fn find_one_and_delete_in(
        &self,
        collection: &str,
        filter: &Document,
        options: &FindOptions
    ) -> Result<Option<Document>, Error> {
        self.begin()?;
        let Some(cell) = self.collections.get(collection) else {
            validate(filter)?;
            return Ok(None);
        };
        let mut target = self.writing(cell, collection)?;
        let Some(id) = target.first(filter, options)? else {
            return Ok(None);
        };
        let doc = target.delete(&id);
        self.live.fetch_sub(1, Ordering::Relaxed);
        self.log(Entry::Delete { collection: collection.to_string(), id })?;
        Ok(doc)
    }

    pub fn replace_in(
        &self,
        collection: &str,
        filter: &Document,
        mut doc: Document,
        options: &FindOptions,
        upsert: bool
    ) -> Result<(usize, Option<ObjectId>), Error> {
        self.begin()?;
        self.has_room()?;
        doc.check_names()?;
        let Some(cell) = self.collections.get(collection) else {
            validate(filter)?;
            return Ok((0, None));
        };
        let mut target = self.writing(cell, collection)?;
        let Some(id) = target.first(filter, options)? else {
            if !upsert {
                return Ok((0, None));
            }
            if !doc.fields.contains_key("_id") {
                if let Some(id) = seed(filter)?.fields.get("_id") {
                    doc.fields.insert("_id", id.clone());
                }
            }
            doc.ensure_id();
            let id = self.insert_locked(&mut target, collection, doc)?;
            return Ok((1, Some(id)));
        };

        match doc.fields.get("_id") {
            None => {
                doc.fields.insert("_id", Value::ObjectId(id));
            }
            Some(Value::ObjectId(own)) if *own == id => {}
            Some(_) => {
                return Err(Error::invalid("_id of the replacement is not the _id it replaces"));
            }
        }
        target.replace(&id, doc.clone())?;
        self.log(Entry::Replace { collection: collection.to_string(), doc })?;
        Ok((1, None))
    }

    pub fn distinct(
        &self,
        collection: &str,
        field: &str,
        filter: &Document
    ) -> Result<Vec<Value>, Error> {
        match self.collections.get(collection) {
            Some(c) => reading(c).distinct(field, filter),
            None => validate(filter).map(|_| Vec::new()),
        }
    }

    // a collection with nothing in it is not one, a restart would not bring it back
    pub fn collection_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.collections
            .iter()
            .filter(|(_, c)| !reading(c).holds_nothing())
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort();
        names
    }

    pub fn drop_collection(&mut self, name: &str) -> Result<bool, Error> {
        self.begin()?;
        let Some(cell) = self.collections.remove(name) else {
            return Ok(false);
        };
        let dropped = cell.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner());
        if dropped.holds_nothing() {
            return Ok(false);
        }
        self.live.fetch_sub(dropped.len() + dropped.index_count(), Ordering::Relaxed);
        self.log(Entry::Drop { collection: name.to_string() })?;
        Ok(true)
    }

    pub fn drop_index_in(&self, collection: &str, fields: &[String]) -> Result<bool, Error> {
        self.begin()?;
        check_index_fields(fields)?;
        let Some(cell) = self.collections.get(collection) else {
            return Ok(false);
        };
        let mut target = self.writing(cell, collection)?;
        if !target.drop_index(fields) {
            return Ok(false);
        }
        self.live.fetch_sub(1, Ordering::Relaxed);
        self.log(Entry::DropIndex { collection: collection.to_string(), fields: fields.to_vec() })?;
        Ok(true)
    }

    pub fn list_indexes(&self, collection: &str) -> Vec<(Vec<String>, bool)> {
        match self.collections.get(collection) {
            Some(c) => reading(c).index_specs(),
            None => Vec::new(),
        }
    }

    pub fn count(&self, collection: &str, filter: &Document) -> Result<usize, Error> {
        match self.collections.get(collection) {
            Some(c) => reading(c).count(filter),
            None => validate(filter).map(|_| 0),
        }
    }

    // `f` runs under the collection's read lock, so no copy of the document is made
    pub fn get_with<R>(
        &self,
        collection: &str,
        id: &ObjectId,
        f: impl FnOnce(Option<&Document>) -> R
    ) -> R {
        match self.collections.get(collection) {
            Some(c) => f(reading(c).get(id)),
            None => f(None),
        }
    }

    pub fn find_with<R>(
        &self,
        collection: &str,
        filter: &Document,
        options: &FindOptions,
        f: impl FnOnce(Vec<&Document>) -> R
    ) -> Result<R, Error> {
        match self.collections.get(collection) {
            Some(c) => Ok(f(reading(c).find(filter, options)?)),
            None => validate(filter).map(|_| f(Vec::new())),
        }
    }

    // `f` runs with the collection's read lock held, and gets None if there is no such collection
    pub fn collection_with<R>(&self, name: &str, f: impl FnOnce(Option<&Collection>) -> R) -> R {
        match self.collections.get(name) {
            Some(c) => f(Some(&reading(c))),
            None => f(None),
        }
    }

    #[cfg(test)]
    pub fn get(&self, collection: &str, id: &ObjectId) -> Option<Document> {
        self.get_with(collection, id, |doc| doc.cloned())
    }

    #[cfg(test)]
    pub fn find(
        &self,
        collection: &str,
        filter: &Document,
        options: &FindOptions
    ) -> Result<Vec<Document>, Error> {
        self.find_with(collection, filter, options, |docs| docs.into_iter().cloned().collect())
    }

    #[cfg(test)]
    pub fn log_len(&self) -> usize {
        self.log.as_ref().map_or(0, |log| logging(log).len())
    }

    #[cfg(test)]
    fn log_mut(&mut self) -> &mut Log {
        let log = self.log.as_mut().expect("a log");
        log.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn retry_at(&self) -> usize {
        self.compact_retry_at.load(Ordering::Relaxed)
    }

    // for tests, which own the whole database: they make collections and compact as they go
    #[cfg(test)]
    pub fn insert(&mut self, collection: &str, doc: Document) -> Result<ObjectId, Error> {
        self.ensure_collection(collection);
        let result = self.insert_in(collection, doc);
        self.compact_if_wanted();
        result
    }

    #[cfg(test)]
    pub fn update(
        &mut self,
        collection: &str,
        filter: &Document,
        update: &Document,
        limit: Option<usize>
    ) -> Result<usize, Error> {
        let result = self.update_in(collection, filter, update, limit);
        self.compact_if_wanted();
        result
    }

    #[cfg(test)]
    pub fn upsert(
        &mut self,
        collection: &str,
        filter: &Document,
        update: &Document
    ) -> Result<(usize, Option<ObjectId>), Error> {
        self.ensure_collection(collection);
        let result = self.upsert_in(collection, filter, update, None);
        self.compact_if_wanted();
        result
    }

    #[cfg(test)]
    pub fn delete(&mut self, collection: &str, id: &ObjectId) -> Result<bool, Error> {
        let result = self.delete_in(collection, id);
        self.compact_if_wanted();
        result
    }

    #[cfg(test)]
    pub fn delete_many(
        &mut self,
        collection: &str,
        filter: &Document,
        limit: Option<usize>
    ) -> Result<usize, Error> {
        let result = self.delete_many_in(collection, filter, limit);
        self.compact_if_wanted();
        result
    }

    #[cfg(test)]
    pub fn create_index(&mut self, collection: &str, field: &str) -> Result<bool, Error> {
        self.ensure_collection(collection);
        let result = self.create_index_in(collection, &[field.to_string()], false);
        self.compact_if_wanted();
        result
    }
}

fn name_list(names: &[String]) -> Value {
    Value::Array(
        names
            .iter()
            .map(|name| Value::String(name.clone()))
            .collect()
    )
}

fn check_index_fields(fields: &[String]) -> Result<(), Error> {
    if fields.is_empty() || fields.len() > INDEX_FIELDS_MAX {
        return Err(Error::invalid(format!("an index has 1 to {} fields", INDEX_FIELDS_MAX)));
    }
    for (at, field) in fields.iter().enumerate() {
        if field.split('.').any(bad_field_name) {
            return Err(Error::invalid("bad index field"));
        }
        if fields[..at].contains(field) {
            return Err(Error::invalid("an index names a field twice"));
        }
    }
    Ok(())
}

// a limited update is logged by id, since a limit can't be replayed; `$` keeps the filter too
fn logged_filter(ids: &[ObjectId], filter: &Document, with_filter: bool) -> Document {
    let mut logged = ids_filter(ids);
    if !with_filter {
        return logged;
    }
    if filter.fields.contains_key("_id") {
        return Document::from_pairs(
            vec![(
                "$and",
                Value::Array(vec![Value::Document(logged), Value::Document(filter.clone())]),
            )]
        );
    }
    for (name, condition) in &filter.fields {
        logged.fields.insert(name, condition.clone());
    }
    logged
}

// {"_id": {"$in": [ids]}}
fn ids_filter(ids: &[ObjectId]) -> Document {
    let ids = Value::Array(
        ids
            .iter()
            .map(|id| Value::ObjectId(*id))
            .collect()
    );
    let any = Document::from_pairs(vec![("$in", ids)]);
    Document::from_pairs(vec![("_id", Value::Document(any))])
}

#[cfg(test)]
#[path = "database_tests.rs"]
mod tests;
