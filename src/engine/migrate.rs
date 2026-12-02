use std::collections::HashMap;
use std::fs;
use std::path::{ Path, PathBuf };

use super::database::Database;
use super::databases::USERS_LOG;
use crate::error::Error;
use crate::storage::log::{ self, Entry, Log, SyncPolicy };
use crate::users::User;

const DATABASE: &str = "default";

fn failed(what: &str, path: &Path, e: std::io::Error) -> Error {
    Error::storage(format!("cannot {} {}: {}", what, path.display(), e))
}

fn has_logs(dir: &Path) -> Result<bool, Error> {
    let Ok(listing) = fs::read_dir(dir) else {
        return Ok(false);
    };
    for item in listing {
        let path = item.map_err(|e| failed("read", dir, e))?.path();
        if path.extension().is_some_and(|ext| ext == "log") {
            return Ok(true);
        }
    }
    Ok(false)
}

// A server from before there were databases had one log, users in it. If the data directory has no log yet, a copy
// becomes the database `default` and the users move to the users log. The original is renamed to `<name>.old`
pub fn from_single_log(old: &Path, dir: &Path) -> Result<bool, Error> {
    if !old.is_file() || has_logs(dir)? {
        return Ok(false);
    }
    fs::create_dir_all(dir).map_err(|e| failed("make", dir, e))?;

    // not named .log until they are whole, so a crash half way leaves nothing that looks like a database
    let database = dir.join(format!("{}.log.migrating", DATABASE));
    let users = dir.join(format!("{}.migrating", USERS_LOG));
    for path in [&database, &users] {
        if path.exists() {
            fs::remove_file(path).map_err(|e| failed("delete", path, e))?;
        }
    }
    fs::copy(old, &database).map_err(|e| failed("copy to", &database, e))?;

    let mut found: HashMap<String, User> = HashMap::new();
    Log::open(&database, SyncPolicy::Always, |entry| {
        match entry {
            Entry::PutUser { name, user } => {
                found.insert(name, user);
            }
            Entry::DropUser { name } => {
                found.remove(&name);
            }
            _ => {}
        }
        Ok(())
    })?;
    let mut out = Log::open(&users, SyncPolicy::Always, |_| Ok(()))?;
    for (name, user) in found {
        out.append(&(Entry::PutUser { name, user }))?;
    }
    drop(out);

    // compacting writes the database again without the users
    let mut db = Database::open(&database, SyncPolicy::Always)?;
    db.compact()?;
    drop(db);

    let target = dir.join(format!("{}.log", DATABASE));
    fs::rename(&database, &target).map_err(|e| failed("rename", &database, e))?;
    let target_users = dir.join(USERS_LOG);
    fs::rename(&users, &target_users).map_err(|e| failed("rename", &users, e))?;
    log::sync_dir(&target)?;

    let mut kept = old.as_os_str().to_owned();
    kept.push(".old");
    let kept = PathBuf::from(kept);
    fs::rename(old, &kept).map_err(|e| failed("rename", old, e))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::document::Document;
    use crate::document::value::Value;
    use crate::engine::databases::Databases;
    use crate::query::find::FindOptions;
    use crate::users::{ Grant, Role };
    use crate::users::scram;
    use crate::users::store::UserStore;

    // written by the binary of 0.3.0, before there were databases: users alice (admin, "alice password") and bob
    // (made read, changed to readWrite), a user that was dropped, 4 people with an index on age, 1 thing
    const OLD: &[u8] = include_bytes!("fixtures/single_database.bin");

    fn temp_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(format!("target/ferrite_migrate_{}_{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put_old_log(dir: &Path) -> PathBuf {
        let old = dir.join("ferrite.log");
        fs::write(&old, OLD).unwrap();
        old
    }

    #[test]
    fn a_log_from_the_old_binary_becomes_the_database_default() {
        let dir = temp_dir("old_binary");
        let old = put_old_log(&dir);
        let data = dir.join("data");

        assert!(from_single_log(&old, &data).unwrap());
        assert!(!old.exists());
        assert_eq!(fs::read(dir.join("ferrite.log.old")).unwrap(), OLD);
        assert!(data.join("default.log").exists() && data.join(USERS_LOG).exists());
        assert!(!data.join("default.log.migrating").exists());
        assert!(!data.join("_users.log.migrating").exists());

        let users = UserStore::open(&data.join(USERS_LOG)).unwrap();
        let all_admin = [Grant::all(Role::Admin)];
        let all_write = [Grant::all(Role::ReadWrite)];
        assert_eq!(users.users(), vec![("alice", &all_admin[..]), ("bob", &all_write[..])]);
        assert!(users.auth_required());
        let alice = users.user("alice").unwrap();
        assert_eq!(
            scram::derive("alice password", &alice.salt, alice.iterations).0,
            alice.stored_key
        );

        let databases = Databases::open(&data, SyncPolicy::Always).unwrap();
        assert_eq!(databases.names(), vec!["default"]);
        let handle = databases.get("default").unwrap();
        let db = handle.db.read().unwrap();
        assert_eq!(db.collection_names(), vec!["people", "things"]);
        let people = db.find("people", &Document::new(), &FindOptions::default()).unwrap();
        let mut ages: Vec<i64> = people
            .iter()
            .map(|doc| {
                match doc.get_path("age") {
                    Some(Value::Int(age)) => *age,
                    _ => panic!("no age"),
                }
            })
            .collect();
        ages.sort();
        assert_eq!(ages, vec![21, 22, 23, 99]);
        assert_eq!(db.list_indexes("people"), vec![(vec![String::from("age")], false)]);
        assert_eq!(db.count("things", &Document::new()).unwrap(), 1);
        drop(db);
        drop(handle);
        drop(databases);

        let (_, entries) = Log::open_all(&data.join("default.log"), SyncPolicy::Always).unwrap();
        assert!(
            entries
                .iter()
                .all(|entry| !matches!(entry, Entry::PutUser { .. } | Entry::DropUser { .. }))
        );

        // the second start has nothing to move
        assert!(!from_single_log(&old, &data).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nothing_is_moved_when_the_data_directory_has_a_log_or_there_is_no_old_log() {
        let dir = temp_dir("nothing");
        let old = put_old_log(&dir);
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("shop.log"), "x").unwrap();
        assert!(!from_single_log(&old, &data).unwrap());
        assert_eq!(fs::read(&old).unwrap(), OLD);
        assert!(!data.join("default.log").exists());

        let empty = dir.join("empty");
        assert!(!from_single_log(&dir.join("nothing.log"), &empty).unwrap());
        assert!(!empty.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn leftovers_of_an_attempt_that_stopped_do_not_get_in_the_way() {
        let dir = temp_dir("leftovers");
        let old = put_old_log(&dir);
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("default.log.migrating"), "half a file").unwrap();
        fs::write(data.join("_users.log.migrating"), "another half").unwrap();

        assert!(from_single_log(&old, &data).unwrap());
        let databases = Databases::open(&data, SyncPolicy::Always).unwrap();
        assert_eq!(databases.names(), vec!["default"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_old_log_that_cannot_be_read_is_left_as_it_was() {
        let dir = temp_dir("unreadable");
        let old = dir.join("ferrite.log");
        fs::write(&old, "this is not a ferrite log, not even from long ago").unwrap();
        let data = dir.join("data");

        assert!(from_single_log(&old, &data).is_err());
        assert!(old.exists() && !dir.join("ferrite.log.old").exists());
        assert!(!data.join("default.log").exists() && !data.join(USERS_LOG).exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
