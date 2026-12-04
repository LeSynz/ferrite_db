use std::collections::HashMap;
use std::path::{ Path, PathBuf };
use std::sync::Arc;
use std::sync::atomic::{ AtomicU64, Ordering };

use super::{ check_name, Grant, User };
use crate::error::Error;
use crate::storage::log::{ self, Entry, Log, Mark, SyncPolicy };

const COMPACT_MIN: usize = 1000;

// every user of the server, in a log of their own. Changes are rare and each is synced before it is answered
pub struct UserStore {
    users: HashMap<String, User>,
    log: Option<Log>,
    path: Option<PathBuf>,
    compact_min: usize,
    // once there has been a user there is a login for good, even if the users are gone
    auth_seen: bool,
    generation: Arc<AtomicU64>,
}

impl UserStore {
    pub fn new() -> UserStore {
        UserStore {
            users: HashMap::new(),
            log: None,
            path: None,
            compact_min: COMPACT_MIN,
            auth_seen: false,
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn open(path: &Path) -> Result<UserStore, Error> {
        let mut store = UserStore::new();
        let mut applied = 0;
        let log = Log::open(path, SyncPolicy::Always, |entry| {
            applied += 1;
            store
                .apply(entry)
                .map_err(|e| {
                    Error::storage(
                        format!("entry {} of the users log could not be applied: {}", applied, e)
                    )
                })
        })?;
        store.log = Some(log);
        store.path = Some(path.to_path_buf());
        Ok(store)
    }

    pub fn mark(&self) -> Option<Arc<Mark>> {
        self.log.as_ref().map(Log::mark)
    }

    // log records from a leader, applied and then appended as they came. Users are not changed by hand on a replica
    pub fn apply_raw(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let records = log::decode_records(bytes)?;
        let count = records.iter().map(Vec::len).sum();
        for entry in records.into_iter().flatten() {
            self.apply(entry)?;
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
        match &mut self.log {
            Some(log) => log.append_raw(bytes, count),
            None => Ok(()),
        }
    }

    // an empty users log again, for when the leader rewrote its own
    pub fn reset(&mut self) -> Result<(), Error> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        self.log = None;
        log::remove(&path)?;
        self.log = Some(Log::open(&path, SyncPolicy::Always, |_| Ok(()))?);
        self.users.clear();
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn apply(&mut self, entry: Entry) -> Result<(), Error> {
        match entry {
            Entry::PutUser { name, user } => {
                self.users.insert(name, user);
                self.auth_seen = true;
            }
            Entry::DropUser { name } => {
                self.users.remove(&name);
            }
            _ => {
                return Err(Error::storage("a users log has an entry that is not about a user"));
            }
        }
        Ok(())
    }

    pub fn auth_required(&self) -> bool {
        self.auth_seen
    }

    pub fn user_generation(&self) -> Arc<AtomicU64> {
        self.generation.clone()
    }

    pub fn user(&self, name: &str) -> Option<&User> {
        self.users.get(name)
    }

    pub fn users(&self) -> Vec<(&str, &[Grant])> {
        let mut users: Vec<_> = self.users
            .iter()
            .map(|(name, user)| (name.as_str(), user.grants.as_slice()))
            .collect();
        users.sort_by_key(|(name, _)| *name);
        users
    }

    fn admins(&self) -> usize {
        self.users
            .values()
            .filter(|user| user.is_server_admin())
            .count()
    }

    fn healthy(&self) -> Result<(), Error> {
        match &self.log {
            Some(log) => log.healthy(),
            None => Ok(()),
        }
    }

    fn changed(&mut self, entry: Entry) -> Result<(), Error> {
        self.generation.fetch_add(1, Ordering::Relaxed);
        let Some(log) = &mut self.log else {
            return Ok(());
        };
        log.append(&entry)?;
        if log.len() >= self.compact_min && log.len() >= 2 * self.users.len() {
            self.compact();
        }
        Ok(())
    }

    // the change that got us here already succeeded, so a failure is only reported
    fn compact(&mut self) {
        let Some(log) = &mut self.log else {
            return;
        };
        let entries = self.users.iter().map(|(name, user)| Entry::PutUser {
            name: name.clone(),
            user: user.clone(),
        });
        if let Err(e) = log.compact(entries) {
            eprintln!("cannot compact the users log: {}", e);
        }
    }

    // `user` is built before this is called, with `User::new`, which is slow on purpose
    pub fn create_user(&mut self, name: &str, user: User) -> Result<(), Error> {
        self.healthy()?;
        check_name(name)?;
        if self.users.contains_key(name) {
            return Err(Error::duplicate(format!("user {} exists already", name)));
        }
        if self.users.is_empty() && !user.is_server_admin() {
            return Err(
                Error::invalid(
                    "the first user has to be an admin on *, or there is nobody to make the others"
                )
            );
        }
        self.users.insert(name.to_string(), user.clone());
        self.auth_seen = true;
        self.changed(Entry::PutUser { name: name.to_string(), user })
    }

    // only the keys of `keys` are taken; the grants are `grants`, or what the user had
    pub fn update_user(
        &mut self,
        name: &str,
        keys: Option<User>,
        grants: Option<Vec<Grant>>
    ) -> Result<(), Error> {
        self.healthy()?;
        let Some(current) = self.users.get(name) else {
            return Err(Error::invalid(format!("there is no user {}", name)));
        };
        let mut user = keys.unwrap_or_else(|| current.clone());
        user.grants = grants.unwrap_or_else(|| current.grants.clone());
        if current.is_server_admin() && !user.is_server_admin() && self.admins() == 1 {
            return Err(Error::invalid("the last admin can't lose its admin grant on *"));
        }
        self.users.insert(name.to_string(), user.clone());
        self.changed(Entry::PutUser { name: name.to_string(), user })
    }

    pub fn drop_user(&mut self, name: &str) -> Result<(), Error> {
        self.healthy()?;
        let Some(current) = self.users.get(name) else {
            return Err(Error::invalid(format!("there is no user {}", name)));
        };
        if self.users.len() == 1 || (current.is_server_admin() && self.admins() == 1) {
            return Err(Error::invalid("the last admin can't be dropped"));
        }
        self.users.remove(name);
        self.changed(Entry::DropUser { name: name.to_string() })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::users::{ scram, Role };

    fn temp_log(name: &str) -> PathBuf {
        let path = PathBuf::from(
            format!("target/ferrite_users_{}_{}.log", std::process::id(), name)
        );
        let _ = fs::remove_file(&path);
        path
    }

    fn user(role: Role) -> User {
        User::new("a long enough password", role).unwrap()
    }

    fn shop_grant(role: Role) -> Grant {
        Grant { db: String::from("shop"), collection: None, role }
    }

    fn star(role: Role) -> Option<Vec<Grant>> {
        Some(vec![Grant::all(role)])
    }

    fn roles(users: &UserStore) -> Vec<(&str, Role)> {
        users
            .users()
            .into_iter()
            .map(|(name, grants)| (name, grants[0].role))
            .collect()
    }

    #[test]
    fn users_are_made_changed_and_dropped() {
        let mut users = UserStore::new();
        assert!(!users.auth_required());
        users.create_user("alice", user(Role::Admin)).unwrap();
        users.create_user("bob", user(Role::Read)).unwrap();
        assert!(users.auth_required());
        assert_eq!(roles(&users), vec![("alice", Role::Admin), ("bob", Role::Read)]);

        let error = users.create_user("bob", user(Role::Read)).unwrap_err();
        assert!(matches!(error, Error::Duplicate(_)));
        for bad in ["", "has space", "a,b", "a=b", &"x".repeat(65)] {
            assert!(users.create_user(bad, user(Role::Read)).is_err(), "{:?}", bad);
        }

        let before = users.user("bob").unwrap().clone();
        users.update_user("bob", None, star(Role::ReadWrite)).unwrap();
        let after = users.user("bob").unwrap();
        assert_eq!(after.grants, vec![Grant::all(Role::ReadWrite)]);
        assert_eq!((&after.salt, after.stored_key), (&before.salt, before.stored_key));

        users.update_user("bob", Some(user(Role::Read)), None).unwrap();
        let after = users.user("bob").unwrap();
        assert_eq!(after.grants, vec![Grant::all(Role::ReadWrite)]);
        assert_ne!(after.stored_key, before.stored_key);
        assert!(users.update_user("nobody", None, star(Role::Read)).is_err());

        users.drop_user("bob").unwrap();
        assert!(users.user("bob").is_none());
        assert!(users.drop_user("bob").is_err());
    }

    #[test]
    fn users_come_back_after_a_restart_and_a_compaction() {
        let path = temp_log("restart");
        {
            let mut users = UserStore::open(&path).unwrap();
            users.create_user("alice", user(Role::Admin)).unwrap();
            users.create_user("bob", user(Role::Read)).unwrap();
            users.create_user("carol", user(Role::Read)).unwrap();
            users.update_user("bob", None, star(Role::ReadWrite)).unwrap();
            users.drop_user("carol").unwrap();
        }

        let mut users = UserStore::open(&path).unwrap();
        assert_eq!(roles(&users), vec![("alice", Role::Admin), ("bob", Role::ReadWrite)]);
        let keys = users.user("alice").unwrap().clone();

        users.compact();
        drop(users);
        let users = UserStore::open(&path).unwrap();
        assert_eq!(roles(&users), vec![("alice", Role::Admin), ("bob", Role::ReadWrite)]);
        assert_eq!(users.user("alice").unwrap(), &keys);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_long_users_log_is_rewritten_as_it_grows() {
        let path = temp_log("grows");
        let mut users = UserStore::open(&path).unwrap();
        users.compact_min = 20;
        users.create_user("alice", user(Role::Admin)).unwrap();
        for _ in 0..50 {
            users.update_user("alice", None, star(Role::Admin)).unwrap();
        }
        assert!(users.log.as_ref().unwrap().len() < 20);
        drop(users);
        assert_eq!(roles(&UserStore::open(&path).unwrap()), vec![("alice", Role::Admin)]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_log_does_not_hold_the_password() {
        let path = temp_log("no_password");
        {
            let mut users = UserStore::open(&path).unwrap();
            let user = User::new("hunter2 hunter2 hunter2", Role::Admin).unwrap();
            users.create_user("alice", user).unwrap();
        }
        let bytes = fs::read(&path).unwrap();
        assert!(!bytes.windows(7).any(|w| w == b"hunter2"));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_log_with_something_else_in_it_is_not_a_users_log() {
        let path = temp_log("not_users");
        {
            let (mut log, _) = Log::open_all(&path, SyncPolicy::Always).unwrap();
            log.append(&Entry::DropDatabase).unwrap();
        }
        let error = UserStore::open(&path).err().unwrap();
        assert!(matches!(error, Error::Storage(_)));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_last_admin_stays_and_the_first_user_is_an_admin() {
        let mut users = UserStore::new();
        assert!(users.create_user("bob", user(Role::Read)).is_err());
        assert!(!users.auth_required());

        users.create_user("alice", user(Role::Admin)).unwrap();
        users.create_user("bob", user(Role::Read)).unwrap();
        assert!(users.drop_user("alice").is_err());
        assert!(users.update_user("alice", None, star(Role::ReadWrite)).is_err());
        users.update_user("alice", Some(user(Role::Admin)), None).unwrap();

        users.update_user("bob", None, star(Role::Admin)).unwrap();
        users.update_user("alice", None, star(Role::Read)).unwrap();
        assert!(users.drop_user("bob").is_err());
        users.drop_user("alice").unwrap();
        assert_eq!(roles(&users), vec![("bob", Role::Admin)]);
    }

    #[test]
    fn a_login_stays_required_when_the_users_are_gone() {
        let path = temp_log("login_sticks");
        {
            let (mut log, _) = Log::open_all(&path, SyncPolicy::Always).unwrap();
            log.append(
                &(Entry::PutUser { name: String::from("alice"), user: user(Role::Admin) })
            ).unwrap();
            log.append(&(Entry::DropUser { name: String::from("alice") })).unwrap();
        }
        let users = UserStore::open(&path).unwrap();
        assert!(users.users().is_empty());
        assert!(users.auth_required());
        assert!(!UserStore::new().auth_required());
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn every_change_to_the_users_moves_the_generation() {
        let mut users = UserStore::new();
        let generation = users.user_generation();
        let seen = || generation.load(Ordering::Relaxed);
        assert_eq!(seen(), 0);
        users.create_user("alice", user(Role::Admin)).unwrap();
        users.create_user("bob", user(Role::Read)).unwrap();
        assert_eq!(seen(), 2);
        users.update_user("bob", None, star(Role::ReadWrite)).unwrap();
        assert_eq!(seen(), 3);
        users.drop_user("bob").unwrap();
        assert_eq!(seen(), 4);
        assert!(users.drop_user("bob").is_err());
        assert_eq!(seen(), 4);
    }

    const OLD: &[u8] = include_bytes!("fixtures/old_users.bin");

    fn ops(path: &PathBuf) -> Vec<u8> {
        let bytes = fs::read(path).unwrap();
        let mut ops = Vec::new();
        let mut at = 8;
        while at < bytes.len() {
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            ops.push(bytes[at + 8]);
            at += len + 12;
        }
        ops
    }

    fn login(users: &UserStore, name: &str, password: &str) -> Option<Vec<Grant>> {
        let first = format!("n,,n={},r=clientnonce0123", name);
        let (exchange, server_first) = scram::start(&first, |n| users.user(n).cloned()).unwrap();
        let (last, _) = scram::client_final(password, &first, &server_first);
        exchange
            .finish(&last)
            .ok()
            .map(|(grants, _)| grants)
    }

    #[test]
    fn a_users_log_from_before_grants_is_read_as_grants_on_every_database_and_still_logs_in() {
        let path = temp_log("old_format");
        fs::write(&path, OLD).unwrap();
        assert_eq!(ops(&path), vec![6, 6, 6, 6, 6, 7]);

        let users = UserStore::open(&path).unwrap();
        assert_eq!(
            roles(&users),
            vec![("boss", Role::Admin), ("reader", Role::Read), ("writer", Role::ReadWrite)]
        );
        for (_, grants) in users.users() {
            assert_eq!(grants.len(), 1);
            assert_eq!(grants[0].db, "*");
        }
        assert!(users.auth_required());
        for (name, role) in [
            ("boss", Role::Admin),
            ("reader", Role::Read),
            ("writer", Role::ReadWrite),
        ] {
            let grants = login(&users, name, &format!("{} password", name));
            assert_eq!(grants, Some(vec![Grant::all(role)]), "{}", name);
            assert_eq!(login(&users, name, "not the password"), None, "{}", name);
        }
        assert_eq!(login(&users, "gone", "gone password"), None);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn compaction_writes_a_user_from_the_old_form_only_in_the_new_one() {
        let path = temp_log("old_then_compacted");
        fs::write(&path, OLD).unwrap();
        let mut users = UserStore::open(&path).unwrap();
        users.compact();
        drop(users);
        assert_eq!(ops(&path), vec![22, 22, 22]);

        let users = UserStore::open(&path).unwrap();
        assert_eq!(
            roles(&users),
            vec![("boss", Role::Admin), ("reader", Role::Read), ("writer", Role::ReadWrite)]
        );
        assert_eq!(
            login(&users, "writer", "writer password"),
            Some(vec![Grant::all(Role::ReadWrite)])
        );
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_change_to_an_old_user_is_written_in_the_new_form_next_to_the_old_entries() {
        let path = temp_log("old_then_changed");
        fs::write(&path, OLD).unwrap();
        {
            let mut users = UserStore::open(&path).unwrap();
            let grants = vec![shop_grant(Role::Read)];
            users.update_user("reader", None, Some(grants)).unwrap();
        }
        assert_eq!(ops(&path), vec![6, 6, 6, 6, 6, 7, 22]);
        let users = UserStore::open(&path).unwrap();
        let reader = login(&users, "reader", "reader password").unwrap();
        assert_eq!(reader, vec![shop_grant(Role::Read)]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn grants_are_made_changed_and_kept_through_a_restart_and_a_compaction() {
        let path = temp_log("grants");
        let shop = |role| Grant { db: String::from("shop"), collection: None, role };
        let logs = |role| Grant { db: String::from("logs"), collection: None, role };
        {
            let mut users = UserStore::open(&path).unwrap();
            users.create_user("boss", user(Role::Admin)).unwrap();
            let one = User::with_grants("a long enough password", vec![shop(Role::ReadWrite)]);
            users.create_user("amy", one.unwrap()).unwrap();
            let two = User::with_grants(
                "a long enough password",
                vec![shop(Role::Read), logs(Role::Admin)]
            );
            users.create_user("bea", two.unwrap()).unwrap();
            users
                .update_user("amy", None, Some(vec![logs(Role::Read), Grant::all(Role::Read)]))
                .unwrap();
            users.update_user("bea", None, Some(vec![shop(Role::Admin)])).unwrap();
        }
        let check = |users: &UserStore| {
            let listed: Vec<_> = users
                .users()
                .into_iter()
                .map(|(n, g)| (n, g.to_vec()))
                .collect();
            assert_eq!(
                listed,
                vec![
                    ("amy", vec![logs(Role::Read), Grant::all(Role::Read)]),
                    ("bea", vec![shop(Role::Admin)]),
                    ("boss", vec![Grant::all(Role::Admin)])
                ]
            );
        };
        let mut users = UserStore::open(&path).unwrap();
        check(&users);
        users.compact();
        drop(users);
        assert_eq!(ops(&path), vec![22, 22, 22]);
        check(&UserStore::open(&path).unwrap());
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn only_an_admin_on_every_database_counts_as_the_first_or_the_last_admin() {
        let mut users = UserStore::new();
        let on_shop = User::with_grants(
            "a long enough password",
            vec![shop_grant(Role::Admin)]
        ).unwrap();
        assert!(users.create_user("shopkeeper", on_shop).is_err());
        users.create_user("boss", user(Role::Admin)).unwrap();
        let on_shop = User::with_grants(
            "a long enough password",
            vec![shop_grant(Role::Admin)]
        ).unwrap();
        users.create_user("shopkeeper", on_shop).unwrap();

        assert!(users.drop_user("boss").is_err());
        let only_shop = vec![shop_grant(Role::Admin)];
        assert!(users.update_user("boss", None, Some(only_shop)).is_err());
        users.update_user("shopkeeper", None, star(Role::Admin)).unwrap();
        let only_read = vec![shop_grant(Role::Read)];
        users.update_user("boss", None, Some(only_read)).unwrap();
        assert!(users.drop_user("shopkeeper").is_err());
    }

    // written by 0.6.0: grants on databases (op 22), and a user dropped after
    const BEFORE_COLLECTIONS: &[u8] = include_bytes!("fixtures/grants_users.bin");

    #[test]
    fn a_users_log_from_before_collection_grants_still_loads_and_logs_in() {
        let path = temp_log("before_collections");
        fs::write(&path, BEFORE_COLLECTIONS).unwrap();
        assert_eq!(ops(&path), vec![22, 22, 22, 22, 7]);

        let users = UserStore::open(&path).unwrap();
        let shop = |role| Grant { db: String::from("shop"), collection: None, role };
        let logs = |role| Grant { db: String::from("logs"), collection: None, role };
        let listed: Vec<_> = users
            .users()
            .into_iter()
            .map(|(name, grants)| (name, grants.to_vec()))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("auditor", vec![shop(Role::Read), logs(Role::Read)]),
                ("boss", vec![Grant::all(Role::Admin)]),
                ("shopper", vec![shop(Role::ReadWrite)])
            ]
        );
        for (name, _) in &listed {
            assert!(login(&users, name, &format!("{} password", name)).is_some(), "{}", name);
            assert_eq!(login(&users, name, "not the password"), None, "{}", name);
        }
        assert_eq!(login(&users, "gone", "gone password"), None);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_log_with_no_collection_grants_is_still_written_in_the_form_older_versions_read() {
        let path = temp_log("still_op_22");
        fs::write(&path, BEFORE_COLLECTIONS).unwrap();
        let mut users = UserStore::open(&path).unwrap();
        users.compact();
        let own = vec![Grant::all(Role::Read)];
        let new = User::with_grants("a long enough password", own).unwrap();
        users.create_user("new", new).unwrap();
        drop(users);
        assert_eq!(ops(&path), vec![22, 22, 22, 22]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn collection_grants_are_made_changed_and_kept_through_a_restart_and_a_compaction() {
        let path = temp_log("collection_grants");
        let on = |db: &str, collection: &str, role| Grant {
            db: db.to_string(),
            collection: Some(collection.to_string()),
            role,
        };
        let shop = shop_grant(Role::Read);
        let make = |grants| User::with_grants("a long enough password", grants).unwrap();
        {
            let mut users = UserStore::open(&path).unwrap();
            users.create_user("boss", user(Role::Admin)).unwrap();
            let amy = make(vec![shop.clone(), on("shop", "orders", Role::ReadWrite)]);
            users.create_user("amy", amy).unwrap();
            users.create_user("bea", make(vec![on("logs", "app", Role::Read)])).unwrap();
            let both = vec![on("logs", "app", Role::Read), on("logs", "web", Role::Read)];
            users.update_user("bea", None, Some(both)).unwrap();
        }
        let check = |users: &UserStore| {
            let listed: Vec<_> = users
                .users()
                .into_iter()
                .map(|(n, g)| (n, g.to_vec()))
                .collect();
            assert_eq!(
                listed,
                vec![
                    ("amy", vec![shop.clone(), on("shop", "orders", Role::ReadWrite)]),
                    ("bea", vec![on("logs", "app", Role::Read), on("logs", "web", Role::Read)]),
                    ("boss", vec![Grant::all(Role::Admin)])
                ]
            );
        };
        let mut users = UserStore::open(&path).unwrap();
        check(&users);
        assert!(login(&users, "amy", "a long enough password").is_some());
        users.compact();
        drop(users);
        // a user with no collection grant is still written the way older versions read
        let mut written = ops(&path);
        written.sort();
        assert_eq!(written, vec![22, 23, 23]);
        check(&UserStore::open(&path).unwrap());
        fs::remove_file(&path).unwrap();
    }
}
