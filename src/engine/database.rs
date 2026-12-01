use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{ AtomicBool, AtomicUsize, Ordering };
use std::sync::{ Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard };

use super::collection::Collection;
use crate::error::Error;
use crate::document::document::{ Document, bad_field_name };
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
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
use crate::storage::log::{ Durable, Entry, Log, SyncPolicy };
use crate::users::{ check_name, Role, User };

// the log is rewritten once it holds this many entries and twice as many as it needs
const COMPACT_MIN: usize = 10_000;

// A thread that panics with one of these held poisons it. What is behind them is not
// left half changed by that in any way that matters more than the panic did, so the
// others go on, as with the lock around the whole database.
fn reading<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn writing<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn logging(log: &Mutex<Log>) -> MutexGuard<'_, Log> {
    log.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// Everything a change to one collection needs is behind that collection's own lock, so a
// scan of one collection doesn't hold up another. A `&self` method (`insert_in` and the
// others ending in `_in`, `find_with`, `count`) takes the lock of the collection it is
// about, and many threads can be in them at once. What changes the set of collections,
// the users or the whole log (`ensure_collection`, the user methods, `compact`) takes
// `&mut self`, which for the server is the lock around the whole database. The log has
// one lock of its own, and is the last one taken, so there is no order that deadlocks.
// The methods without `_in` that take `&mut self` do both, for a caller with the whole
// database to itself, and are what the tests use.
pub struct Database {
    collections: HashMap<String, RwLock<Collection>>,
    users: HashMap<String, User>,
    log: Option<Mutex<Log>>,
    compact_min: usize,
    // after a compaction that failed, not again until the log is this long
    compact_retry_at: AtomicUsize,
    // set by `memory::watch` when the process is at its memory limit
    full: Arc<AtomicBool>,
}

impl Database {
    pub fn new() -> Self {
        Database {
            collections: HashMap::new(),
            users: HashMap::new(),
            log: None,
            compact_min: COMPACT_MIN,
            compact_retry_at: AtomicUsize::new(0),
            full: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn open(path: &Path, policy: SyncPolicy) -> Result<Database, Error> {
        let mut db = Database::new();
        let mut applied = 0;
        let log = Log::open(path, policy, |entry| {
            applied += 1;
            db.apply(entry).map_err(|e| {
                Error::storage(format!("entry {} of the log could not be applied: {}", applied, e))
            })
        })?;
        db.log = Some(Mutex::new(log));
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
                self.collection(&collection).insert(doc)?;
            }
            Entry::Update { collection, filter, update } => {
                self.collection(&collection).update(&filter, &update, None)?;
            }
            Entry::CreateIndex { collection, field } => {
                self.collection(&collection).create_index(&field);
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
            Entry::PutUser { name, user } => {
                self.users.insert(name, user);
            }
            Entry::DropUser { name } => {
                self.users.remove(&name);
            }
        }
        Ok(())
    }

    pub fn durable(&self) -> Option<Durable> {
        self.log.as_ref().and_then(|log| logging(log).durable())
    }

    // A log that has stopped taking writes means no more changes, not changes that live
    // in memory only. What is in memory is still there to read until a restart.
    fn writable(&self) -> Result<(), Error> {
        match &self.log {
            Some(log) => logging(log).healthy(),
            None => Ok(()),
        }
    }

    pub fn full_flag(&self) -> Arc<AtomicBool> {
        self.full.clone()
    }

    // For what makes the database bigger. Deletes are still let through, they are the way out.
    fn has_room(&self) -> Result<(), Error> {
        if self.full.load(Ordering::Relaxed) {
            return Err(Error::limit("the server is at its memory limit, delete something first"));
        }
        Ok(())
    }

    // apply first, log after, so failed changes never reach the log. Called with the lock
    // of the collection held, so the entries of one collection are in the order it was
    // changed in, which is all that a replay needs.
    fn log(&self, entry: Entry) -> Result<(), Error> {
        match &self.log {
            Some(log) => logging(log).append(&entry),
            None => Ok(()),
        }
    }

    // Whether the log is long enough, and mostly entries that a later one made pointless,
    // to be rewritten. Most calls end at the first check.
    pub fn wants_compaction(&self) -> bool {
        let Some(log) = &self.log else {
            return false;
        };
        let (len, healthy) = {
            let log = logging(log);
            (log.len(), log.healthy().is_ok())
        };
        if !healthy || len < self.compact_min.max(self.compact_retry_at.load(Ordering::Relaxed)) {
            return false;
        }

        let needed: usize =
            self.collections
                .values()
                .map(|c| {
                    let c = reading(c);
                    c.len() + c.index_fields().count()
                })
                .sum::<usize>() + self.users.len();
        len >= 2 * needed
    }

    // The change that got us here already succeeded, so a failure is only reported.
    pub fn compact_if_wanted(&mut self) {
        if !self.wants_compaction() {
            return;
        }
        let len = self.log.as_ref().map_or(0, |log| logging(log).len());
        if let Err(e) = self.compact() {
            eprintln!("cannot compact log: {}", e);
            // not on the very next write, each try rewrites everything under the write lock
            self.compact_retry_at.store(len + self.compact_min, Ordering::Relaxed);
        }
    }

    // Rewrites the log as one entry per document and index. Holds up everything
    // while it runs, for as long as it takes to write every document.
    pub fn compact(&mut self) -> Result<(), Error> {
        let Some(log) = &mut self.log else {
            return Err(Error::invalid("database has no log"));
        };
        let log = log.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner());

        let entries = self.collections.iter_mut().flat_map(|(name, c)| {
            let c: &Collection = c.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner());
            let inserts = c
                .docs()
                .map(move |doc| Entry::Insert { collection: name.clone(), doc: doc.clone() });
            let indexes = c.index_fields().map(move |field| Entry::CreateIndex {
                collection: name.clone(),
                field: field.to_string(),
            });
            inserts.chain(indexes)
        });
        let users = self.users.iter().map(|(name, user)| Entry::PutUser {
            name: name.clone(),
            user: user.clone(),
        });
        log.compact(entries.chain(users))
    }

    pub fn has_users(&self) -> bool {
        !self.users.is_empty()
    }

    pub fn user(&self, name: &str) -> Option<&User> {
        self.users.get(name)
    }

    // by name
    pub fn users(&self) -> Vec<(&str, Role)> {
        let mut users: Vec<_> = self.users
            .iter()
            .map(|(name, user)| (name.as_str(), user.role))
            .collect();
        users.sort();
        users
    }

    pub fn create_user(&mut self, name: &str, user: User) -> Result<(), Error> {
        self.writable()?;
        check_name(name)?;
        if self.users.contains_key(name) {
            return Err(Error::duplicate(format!("user {} exists already", name)));
        }
        self.users.insert(name.to_string(), user.clone());
        self.log(Entry::PutUser { name: name.to_string(), user })
    }

    // `keys` has the new password in it, as a user that has some role. Only its keys are
    // taken, the role is what `role` says, or what the user had.
    pub fn update_user(
        &mut self,
        name: &str,
        keys: Option<User>,
        role: Option<Role>
    ) -> Result<(), Error> {
        self.writable()?;
        let Some(current) = self.users.get(name) else {
            return Err(Error::invalid(format!("there is no user {}", name)));
        };
        let mut user = keys.unwrap_or_else(|| current.clone());
        user.role = role.unwrap_or(current.role);
        self.users.insert(name.to_string(), user.clone());
        self.log(Entry::PutUser { name: name.to_string(), user })
    }

    pub fn drop_user(&mut self, name: &str) -> Result<(), Error> {
        self.writable()?;
        if self.users.remove(name).is_none() {
            return Err(Error::invalid(format!("there is no user {}", name)));
        }
        self.log(Entry::DropUser { name: name.to_string() })
    }

    pub fn has_collection(&self, name: &str) -> bool {
        self.collections.contains_key(name)
    }

    // Collections are made on first use, and only here, so the others can look one up without
    // anything else being able to change the map under them.
    pub fn ensure_collection(&mut self, name: &str) {
        self.collection(name);
    }

    fn cell(&self, name: &str) -> Result<&RwLock<Collection>, Error> {
        self.collections
            .get(name)
            .ok_or_else(|| Error::storage(format!("collection {} was not made first", name)))
    }

    pub fn insert_in(&self, collection: &str, mut doc: Document) -> Result<ObjectId, Error> {
        self.writable()?;
        self.has_room()?;
        doc.check_names()?;
        // replay needs the same _id
        doc.ensure_id();
        let mut target = writing(self.cell(collection)?);
        let id = target.insert(doc.clone())?;
        self.log(Entry::Insert { collection: collection.to_string(), doc })?;
        Ok(id)
    }

    // Changes every match, or the first `limit` of them. Returns how many.
    pub fn update_in(
        &self,
        collection: &str,
        filter: &Document,
        update: &Document,
        limit: Option<usize>
    ) -> Result<usize, Error> {
        self.writable()?;
        self.has_room()?;
        // the time is decided here, so that the log has it and a replay gets the same
        let stamped = stamp_time(update, now_ms())?;
        let update = stamped.as_ref().unwrap_or(update);
        // a collection that is not there is not made for this, but a bad request is still one
        let Some(cell) = self.collections.get(collection) else {
            validate(filter)?;
            validate_update(update)?;
            return Ok(0);
        };
        let mut target = writing(cell);
        let ids = target.update(filter, update, limit)?;
        if !ids.is_empty() {
            // which documents a limit picks is not repeatable, so a replay gets the ids
            let filter = if limit.is_some() {
                logged_filter(&ids, filter, uses_filter(update))
            } else {
                filter.clone()
            };
            self.log(Entry::Update {
                collection: collection.to_string(),
                filter,
                update: update.clone(),
            })?;
        }
        Ok(ids.len())
    }

    // The document an update makes when nothing matched, from the equalities in the filter
    // and then the update, with $setOnInsert. It is inserted, and that is what is logged,
    // so a replay needs neither the filter nor the update.
    pub fn upsert_in(
        &self,
        collection: &str,
        filter: &Document,
        update: &Document
    ) -> Result<ObjectId, Error> {
        self.writable()?;
        validate(filter)?;
        validate_update(update)?;
        let mut doc = seed(filter)?;
        let for_new = for_insert(update);
        apply_validated(&mut doc, for_new.as_ref().unwrap_or(update), filter)?;
        self.insert_in(collection, doc)
    }

    pub fn delete_in(&self, collection: &str, id: &ObjectId) -> Result<bool, Error> {
        self.writable()?;
        let Some(cell) = self.collections.get(collection) else {
            return Ok(false);
        };
        let mut target = writing(cell);
        if target.delete(id).is_none() {
            return Ok(false);
        }
        self.log(Entry::Delete { collection: collection.to_string(), id: *id })?;
        Ok(true)
    }

    // Removes every match, or the first `limit` of them. Returns how many.
    pub fn delete_many_in(
        &self,
        collection: &str,
        filter: &Document,
        limit: Option<usize>
    ) -> Result<usize, Error> {
        self.writable()?;
        let Some(cell) = self.collections.get(collection) else {
            validate(filter)?;
            return Ok(0);
        };
        let mut target = writing(cell);
        let ids = target.delete_many(filter, limit)?;
        let count = ids.len();
        if count > 0 {
            self.log(Entry::DeleteMany { collection: collection.to_string(), ids })?;
        }
        Ok(count)
    }

    pub fn create_index_in(&self, collection: &str, field: &str) -> Result<bool, Error> {
        self.writable()?;
        self.has_room()?;
        if field.split('.').any(bad_field_name) {
            return Err(Error::invalid("bad index field"));
        }
        let mut target = writing(self.cell(collection)?);
        if !target.create_index(field) {
            return Ok(false);
        }
        self.log(Entry::CreateIndex {
            collection: collection.to_string(),
            field: field.to_string(),
        })?;
        Ok(true)
    }

    pub fn count(&self, collection: &str, filter: &Document) -> Result<usize, Error> {
        match self.collections.get(collection) {
            Some(c) => reading(c).count(filter),
            None => validate(filter).map(|_| 0),
        }
    }

    // `f` is given the document while the collection is locked, and what it gives back is
    // what is kept, so a reply is built without copying the whole document first.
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
    fn log_len(&self) -> usize {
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

    // What follows is for a caller that has the whole database to itself, which is the
    // tests. It makes the collection if it needs one, and compacts if the log wants it.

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
    ) -> Result<ObjectId, Error> {
        self.ensure_collection(collection);
        let result = self.upsert_in(collection, filter, update);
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
        let result = self.create_index_in(collection, field);
        self.compact_if_wanted();
        result
    }
}

// What is logged for an update with a limit: the ids, since which documents a limit picks
// is not repeatable. With the positional $ the filter is needed as well, for it says which
// element is meant, so it is kept next to the ids.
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
