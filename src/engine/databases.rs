use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{ Path, PathBuf };
use std::sync::atomic::AtomicBool;
use std::sync::{ Arc, RwLock, RwLockReadGuard, RwLockWriteGuard };
use std::time::Instant;

use super::database::Database;
use crate::error::Error;
use crate::storage::log::{ self, Durable, Mark, SyncPolicy };

const MAX_NAME: usize = 64;

// each one has a log file and, depending on the sync policy, a thread
const MAX_DATABASES: usize = 256;

// the file of the users is _users.log, so that name can't be a database as well
const RESERVED: [&str; 3] = ["admin", "local", "_users"];

pub const USERS_LOG: &str = "_users.log";

// what the users log is called next to the databases, where no database can have the name
pub const USERS_LOG_NAME: &str = "_users";

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

pub fn check_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.len() > MAX_NAME || !name.chars().all(name_char) {
        return Err(
            Error::invalid(format!("a database name is 1 to {} letters, digits, _ or -", MAX_NAME))
        );
    }
    if RESERVED.iter().any(|reserved| reserved.eq_ignore_ascii_case(name)) {
        return Err(Error::invalid(format!("{} can't be used as a database name", name)));
    }
    Ok(())
}

// held by a request while it works, so a drop can't pull the database away from under it
pub struct Handle {
    pub db: RwLock<Database>,
    pub durable: Option<Durable>,
    // lets a replication stream follow the log without taking a lock
    pub mark: Option<Arc<Mark>>,
}

impl Handle {
    pub fn empty() -> Handle {
        Handle { db: RwLock::new(Database::new()), durable: None, mark: None }
    }
}

// the map lock is released before a request works on its database
pub struct Databases {
    dir: Option<PathBuf>,
    policy: SyncPolicy,
    // a replica keeps the leader's log as it is, so it never compacts
    replica: bool,
    full: Arc<AtomicBool>,
    map: RwLock<HashMap<String, Arc<Handle>>>,
}

fn reading<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn writing<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Databases {
    pub fn open(dir: &Path, policy: SyncPolicy) -> Result<Databases, Error> {
        Databases::open_as(dir, policy, false)
    }

    pub fn open_replica(dir: &Path, policy: SyncPolicy) -> Result<Databases, Error> {
        Databases::open_as(dir, policy, true)
    }

    fn open_as(dir: &Path, policy: SyncPolicy, replica: bool) -> Result<Databases, Error> {
        fs
            ::create_dir_all(dir)
            .map_err(|e| {
                Error::storage(format!("cannot make the data directory {}: {}", dir.display(), e))
            })?;
        let listing = fs
            ::read_dir(dir)
            .map_err(|e| {
                Error::storage(format!("cannot read the data directory {}: {}", dir.display(), e))
            })?;

        let databases = Databases {
            dir: Some(dir.to_path_buf()),
            policy,
            replica,
            full: Arc::new(AtomicBool::new(false)),
            map: RwLock::new(HashMap::new()),
        };
        let mut found = Vec::new();
        for item in listing {
            let path = item
                .map_err(|e| Error::storage(format!("cannot read {}: {}", dir.display(), e)))?
                .path();
            if path.extension().is_some_and(|ext| ext == "log") {
                found.push(path);
            }
        }
        found.sort();

        for path in found {
            let name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("");
            if check_name(name).is_err() {
                continue;
            }
            let name = name.to_string();
            let started = Instant::now();
            let handle = databases.load(&name, &path)?;
            let (replayed, documents) = reading(&handle.db).recovered();
            println!(
                "recovered {}: {} log entries replayed, {} documents, {} ms",
                name,
                replayed,
                documents,
                started.elapsed().as_millis()
            );
            writing(&databases.map).insert(name, handle);
        }
        Ok(databases)
    }

    #[cfg(test)]
    pub fn memory() -> Databases {
        Databases {
            dir: None,
            policy: SyncPolicy::Always,
            replica: false,
            full: Arc::new(AtomicBool::new(false)),
            map: RwLock::new(HashMap::new()),
        }
    }

    fn load(&self, name: &str, path: &Path) -> Result<Arc<Handle>, Error> {
        let mut db = if self.replica {
            Database::open_replica(path, self.policy)?
        } else {
            Database::open(path, self.policy)?
        };
        db.set_name(name);
        db.share_full_flag(self.full.clone());
        let (durable, mark) = (db.durable(), db.mark());
        Ok(Arc::new(Handle { db: RwLock::new(db), durable, mark }))
    }

    pub fn full_flag(&self) -> Arc<AtomicBool> {
        self.full.clone()
    }

    pub fn get(&self, name: &str) -> Option<Arc<Handle>> {
        reading(&self.map).get(name).cloned()
    }

    pub fn get_or_create(&self, name: &str) -> Result<Arc<Handle>, Error> {
        if let Some(handle) = self.get(name) {
            return Ok(handle);
        }
        check_name(name)?;
        let mut map = writing(&self.map);
        if let Some(handle) = map.get(name) {
            return Ok(handle.clone());
        }
        if map.len() >= MAX_DATABASES {
            return Err(Error::limit(format!("there can be at most {} databases", MAX_DATABASES)));
        }
        let handle = match &self.dir {
            Some(dir) => self.load(name, &dir.join(format!("{}.log", name)))?,
            None => {
                let mut db = Database::new();
                db.set_name(name);
                db.share_full_flag(self.full.clone());
                Arc::new(Handle { db: RwLock::new(db), durable: None, mark: None })
            }
        };
        map.insert(name.to_string(), handle.clone());
        Ok(handle)
    }

    // None for a server with no data directory, which has no logs
    pub fn log_path(&self, name: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        Some(
            if name == USERS_LOG_NAME {
                dir.join(USERS_LOG)
            } else {
                dir.join(format!("{}.log", name))
            }
        )
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = reading(&self.map).keys().cloned().collect();
        names.sort();
        names
    }

    // the map stays locked until the file is gone, so the name can't be made again from the old log
    pub fn drop_database(&self, name: &str) -> Result<usize, Error> {
        let mut map = writing(&self.map);
        let Some(handle) = map.get(name).cloned() else {
            return Ok(0);
        };
        let mut db = writing(&handle.db);
        if let Some(dir) = &self.dir {
            log::remove(&dir.join(format!("{}.log", name)))?;
        }
        let count = db.close();
        map.remove(name);
        Ok(count)
    }

    pub fn sync_all(&self) -> Vec<(PathBuf, io::Error)> {
        let Some(dir) = &self.dir else {
            return Vec::new();
        };
        let mut failed = Vec::new();
        for name in reading(&self.map).keys() {
            let path = dir.join(format!("{}.log", name));
            if let Err(e) = log::sync_path(&path) {
                if e.kind() != io::ErrorKind::NotFound {
                    failed.push((path, e));
                }
            }
        }
        failed
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::document::document::Document;
    use crate::document::value::Value;
    use crate::query::find::FindOptions;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(format!("target/ferrite_dbs_{}_{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn doc(n: i64) -> Document {
        Document::from_pairs(vec![("n", Value::Int(n))])
    }

    fn insert(databases: &Databases, name: &str, collection: &str, n: i64) {
        let handle = databases.get_or_create(name).unwrap();
        let mut db = handle.db.write().unwrap();
        db.insert(collection, doc(n)).unwrap();
    }

    fn numbers(databases: &Databases, name: &str, collection: &str) -> Vec<i64> {
        let Some(handle) = databases.get(name) else {
            return Vec::new();
        };
        let db = handle.db.read().unwrap();
        let mut found: Vec<i64> = db
            .find(collection, &Document::new(), &FindOptions::default())
            .unwrap()
            .iter()
            .map(|doc| {
                match doc.get_path("n") {
                    Some(Value::Int(n)) => *n,
                    _ => panic!("no n"),
                }
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_name_is_1_to_64_of_letters_digits_underscore_and_dash() {
        for good in ["a", "shop", "Shop_2-b", "default", "_x", "-", &"a".repeat(64)] {
            assert!(check_name(good).is_ok(), "{:?}", good);
        }
        for bad in ["", "a b", "a.b", "a/b", "..", "a\0", "é", "a,b", &"a".repeat(65)] {
            let error = check_name(bad).unwrap_err();
            assert_eq!(error.code(), "invalid", "{:?}", bad);
        }
    }

    #[test]
    fn admin_local_and_the_name_of_the_users_file_are_reserved() {
        for reserved in ["admin", "local", "_users", "Admin", "LOCAL", "_USERS"] {
            let error = check_name(reserved).unwrap_err();
            assert_eq!(error.code(), "invalid", "{}", reserved);
            assert!(error.message().contains("can't be used"), "{}", error);
        }
        assert!(check_name("administrator").is_ok());
        assert!(check_name("local2").is_ok());
        assert!(Databases::memory().get_or_create("admin").is_err());
    }

    #[test]
    fn a_database_is_made_by_the_first_write_and_a_lookup_does_not_make_one() {
        let dir = temp_dir("first_use");
        let databases = Databases::open(&dir, SyncPolicy::Always).unwrap();
        assert!(databases.get("shop").is_none());
        assert!(databases.names().is_empty());
        assert!(!dir.join("shop.log").exists());

        databases.get_or_create("shop").unwrap();
        assert!(databases.get("shop").is_some());
        assert_eq!(databases.names(), vec!["shop"]);
        assert!(dir.join("shop.log").exists());
        assert!(
            Arc::ptr_eq(&databases.get_or_create("shop").unwrap(), &databases.get("shop").unwrap())
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_databases_with_the_same_collection_name_stay_apart() {
        let databases = Databases::memory();
        insert(&databases, "one", "people", 1);
        insert(&databases, "one", "people", 2);
        insert(&databases, "two", "people", 10);

        assert_eq!(numbers(&databases, "one", "people"), vec![1, 2]);
        assert_eq!(numbers(&databases, "two", "people"), vec![10]);
        assert_eq!(databases.names(), vec!["one", "two"]);
    }

    #[test]
    fn every_database_comes_back_after_a_restart_from_its_own_log() {
        let dir = temp_dir("restart");
        {
            let databases = Databases::open(&dir, SyncPolicy::Always).unwrap();
            insert(&databases, "one", "people", 1);
            insert(&databases, "one", "people", 2);
            insert(&databases, "two", "people", 10);
            insert(&databases, "two", "other", 20);
        }
        assert!(dir.join("one.log").exists() && dir.join("two.log").exists());

        let databases = Databases::open(&dir, SyncPolicy::Always).unwrap();
        assert_eq!(databases.names(), vec!["one", "two"]);
        assert_eq!(numbers(&databases, "one", "people"), vec![1, 2]);
        assert_eq!(numbers(&databases, "two", "people"), vec![10]);
        assert_eq!(numbers(&databases, "two", "other"), vec![20]);
        assert!(numbers(&databases, "one", "other").is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dropping_a_database_deletes_its_file_and_leaves_the_others() {
        let dir = temp_dir("drop");
        {
            let databases = Databases::open(&dir, SyncPolicy::Always).unwrap();
            insert(&databases, "one", "a", 1);
            insert(&databases, "one", "b", 2);
            insert(&databases, "two", "a", 3);
            let held = databases.get("one").unwrap();

            assert_eq!(databases.drop_database("one").unwrap(), 2);
            assert!(!dir.join("one.log").exists());
            assert!(dir.join("two.log").exists());
            assert_eq!(databases.names(), vec!["two"]);
            assert!(databases.get("one").is_none());
            assert_eq!(databases.drop_database("one").unwrap(), 0);
            assert_eq!(databases.drop_database("never").unwrap(), 0);

            assert!(held.db.read().unwrap().is_closed());
            assert!(held.db.write().unwrap().insert_in("a", doc(5)).is_err());

            insert(&databases, "one", "a", 4);
            assert_eq!(numbers(&databases, "one", "a"), vec![4]);
        }

        let databases = Databases::open(&dir, SyncPolicy::Always).unwrap();
        assert_eq!(databases.names(), vec!["one", "two"]);
        assert_eq!(numbers(&databases, "one", "a"), vec![4]);
        assert!(numbers(&databases, "one", "b").is_empty());
        assert_eq!(numbers(&databases, "two", "a"), vec![3]);
        databases.drop_database("one").unwrap();
        databases.drop_database("two").unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_that_are_not_databases_are_left_alone() {
        let dir = temp_dir("strays");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("notes.txt"), "x").unwrap();
        fs::write(dir.join("a.b.log"), "x").unwrap();
        fs::write(dir.join("admin.log"), "x").unwrap();
        fs::write(dir.join("shop.log.migrating"), "x").unwrap();
        let databases = Databases::open(&dir, SyncPolicy::Always).unwrap();
        assert!(databases.names().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_log_that_is_damaged_stops_the_server_from_starting() {
        let dir = temp_dir("damaged");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("shop.log"), "this is not a log at all").unwrap();
        let error = Databases::open(&dir, SyncPolicy::Always).err().unwrap();
        assert_eq!(error.code(), "storage");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_memory_flag_is_one_for_all_of_them() {
        let databases = Databases::memory();
        let one = databases.get_or_create("one").unwrap();
        let two = databases.get_or_create("two").unwrap();
        databases.full_flag().store(true, Ordering::Relaxed);
        for handle in [one, two] {
            let db = handle.db.read().unwrap();
            assert!(db.full_flag().load(Ordering::Relaxed));
            assert_eq!(db.insert_in("c", doc(1)).unwrap_err().code(), "limit");
        }
    }

    #[test]
    fn there_is_a_most_number_of_databases() {
        let databases = Databases::memory();
        for n in 0..MAX_DATABASES {
            databases.get_or_create(&format!("d{}", n)).unwrap();
        }
        assert_eq!(databases.get_or_create("one_too_many").err().unwrap().code(), "limit");
        assert!(databases.get_or_create("d0").is_ok());
        assert_eq!(databases.drop_database("d0").unwrap(), 0);
        assert!(databases.get_or_create("one_too_many").is_ok());
    }

    #[test]
    fn sync_all_reaches_every_log() {
        let dir = temp_dir("sync_all");
        let databases = Databases::open(&dir, SyncPolicy::Always).unwrap();
        insert(&databases, "one", "a", 1);
        insert(&databases, "two", "a", 1);
        assert!(databases.sync_all().is_empty());
        fs::remove_file(dir.join("two.log")).unwrap();
        assert!(databases.sync_all().is_empty());
        assert!(Databases::memory().sync_all().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_servers_cannot_share_a_data_directory() {
        let dir = temp_dir("shared");
        let first = Databases::open(&dir, SyncPolicy::Always).unwrap();
        insert(&first, "shop", "a", 1);
        let error = Databases::open(&dir, SyncPolicy::Always).err().unwrap();
        assert!(error.message().contains("in use"), "{}", error);
        fs::remove_dir_all(&dir).unwrap();
    }
}
