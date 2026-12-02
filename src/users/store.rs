use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{ AtomicU64, Ordering };

use super::{ check_name, Role, User };
use crate::error::Error;
use crate::storage::log::{ Entry, Log, SyncPolicy };

const COMPACT_MIN: usize = 1000;

// every user of the server, in a log of their own. Changes are rare and each is synced before it is answered
pub struct UserStore {
    users: HashMap<String, User>,
    log: Option<Log>,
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
        Ok(store)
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

    pub fn users(&self) -> Vec<(&str, Role)> {
        let mut users: Vec<_> = self.users
            .iter()
            .map(|(name, user)| (name.as_str(), user.role))
            .collect();
        users.sort();
        users
    }

    fn admins(&self) -> usize {
        self.users
            .values()
            .filter(|user| user.role == Role::Admin)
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
        if self.users.is_empty() && user.role != Role::Admin {
            return Err(
                Error::invalid(
                    "the first user has to be an admin, or there is nobody to make the others"
                )
            );
        }
        self.users.insert(name.to_string(), user.clone());
        self.auth_seen = true;
        self.changed(Entry::PutUser { name: name.to_string(), user })
    }

    // `keys` has the new password in a user with some role, only its keys are taken. The role is `role`, or what the user had
    pub fn update_user(
        &mut self,
        name: &str,
        keys: Option<User>,
        role: Option<Role>
    ) -> Result<(), Error> {
        self.healthy()?;
        let Some(current) = self.users.get(name) else {
            return Err(Error::invalid(format!("there is no user {}", name)));
        };
        let role = role.unwrap_or(current.role);
        if current.role == Role::Admin && role != Role::Admin && self.admins() == 1 {
            return Err(Error::invalid("the last admin can't be given another role"));
        }
        let mut user = keys.unwrap_or_else(|| current.clone());
        user.role = role;
        self.users.insert(name.to_string(), user.clone());
        self.changed(Entry::PutUser { name: name.to_string(), user })
    }

    pub fn drop_user(&mut self, name: &str) -> Result<(), Error> {
        self.healthy()?;
        let Some(current) = self.users.get(name) else {
            return Err(Error::invalid(format!("there is no user {}", name)));
        };
        if self.users.len() == 1 || (current.role == Role::Admin && self.admins() == 1) {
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

    #[test]
    fn users_are_made_changed_and_dropped() {
        let mut users = UserStore::new();
        assert!(!users.auth_required());
        users.create_user("alice", user(Role::Admin)).unwrap();
        users.create_user("bob", user(Role::Read)).unwrap();
        assert!(users.auth_required());
        assert_eq!(users.users(), vec![("alice", Role::Admin), ("bob", Role::Read)]);

        let error = users.create_user("bob", user(Role::Read)).unwrap_err();
        assert!(matches!(error, Error::Duplicate(_)));
        for bad in ["", "has space", "a,b", "a=b", &"x".repeat(65)] {
            assert!(users.create_user(bad, user(Role::Read)).is_err(), "{:?}", bad);
        }

        let before = users.user("bob").unwrap().clone();
        users.update_user("bob", None, Some(Role::ReadWrite)).unwrap();
        let after = users.user("bob").unwrap();
        assert_eq!(after.role, Role::ReadWrite);
        assert_eq!((&after.salt, after.stored_key), (&before.salt, before.stored_key));

        users.update_user("bob", Some(user(Role::Read)), None).unwrap();
        let after = users.user("bob").unwrap();
        assert_eq!(after.role, Role::ReadWrite);
        assert_ne!(after.stored_key, before.stored_key);
        assert!(users.update_user("nobody", None, Some(Role::Read)).is_err());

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
            users.update_user("bob", None, Some(Role::ReadWrite)).unwrap();
            users.drop_user("carol").unwrap();
        }

        let mut users = UserStore::open(&path).unwrap();
        assert_eq!(users.users(), vec![("alice", Role::Admin), ("bob", Role::ReadWrite)]);
        let keys = users.user("alice").unwrap().clone();

        users.compact();
        drop(users);
        let users = UserStore::open(&path).unwrap();
        assert_eq!(users.users(), vec![("alice", Role::Admin), ("bob", Role::ReadWrite)]);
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
            users.update_user("alice", None, Some(Role::Admin)).unwrap();
        }
        assert!(users.log.as_ref().unwrap().len() < 20);
        drop(users);
        assert_eq!(UserStore::open(&path).unwrap().users(), vec![("alice", Role::Admin)]);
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
        assert!(users.update_user("alice", None, Some(Role::ReadWrite)).is_err());
        users.update_user("alice", Some(user(Role::Admin)), None).unwrap();

        users.update_user("bob", None, Some(Role::Admin)).unwrap();
        users.update_user("alice", None, Some(Role::Read)).unwrap();
        assert!(users.drop_user("bob").is_err());
        users.drop_user("alice").unwrap();
        assert_eq!(users.users(), vec![("bob", Role::Admin)]);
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
        users.update_user("bob", None, Some(Role::ReadWrite)).unwrap();
        assert_eq!(seen(), 3);
        users.drop_user("bob").unwrap();
        assert_eq!(seen(), 4);
        assert!(users.drop_user("bob").is_err());
        assert_eq!(seen(), 4);
    }
}
