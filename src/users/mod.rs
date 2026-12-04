use std::fmt;

use crate::engine::databases;
use crate::error::Error;

pub mod scram;
pub mod store;

// What a user may do. Each includes the one before.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Role {
    Read,
    ReadWrite,
    Admin,
}

impl Role {
    pub fn parse(text: &str) -> Result<Role, Error> {
        match text {
            "read" => Ok(Role::Read),
            "readWrite" => Ok(Role::ReadWrite),
            "admin" => Ok(Role::Admin),
            _ => Err(Error::bad_request("a role is read, readWrite or admin")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Role::Read => "read",
            Role::ReadWrite => "readWrite",
            Role::Admin => "admin",
        }
    }

    pub fn byte(self) -> u8 {
        self as u8
    }

    pub fn from_byte(byte: u8) -> Option<Role> {
        match byte {
            0 => Some(Role::Read),
            1 => Some(Role::ReadWrite),
            2 => Some(Role::Admin),
            _ => None,
        }
    }
}

// in a grant, the database that stands for all of them
pub const ALL: &str = "*";

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Grant {
    pub db: String,
    // None is the whole database
    pub collection: Option<String>,
    pub role: Role,
}

impl Grant {
    pub fn all(role: Role) -> Grant {
        Grant { db: ALL.to_string(), collection: None, role }
    }
}

pub fn check_grants(grants: &[Grant]) -> Result<(), Error> {
    if grants.is_empty() {
        return Err(Error::invalid("a user needs at least one grant"));
    }
    for (i, grant) in grants.iter().enumerate() {
        if grant.db != ALL {
            databases::check_name(&grant.db)?;
        }
        if let Some(collection) = &grant.collection {
            check_collection_grant(grant, collection)?;
        }
        let twice = grants[..i]
            .iter()
            .any(|before| before.db == grant.db && before.collection == grant.collection);
        if twice {
            return Err(Error::invalid(format!("{} is in the grants twice", grant.db)));
        }
    }
    Ok(())
}

// compact and dropDatabase are about the whole database, so admin has no meaning on one collection
pub fn check_collection_grant(grant: &Grant, collection: &str) -> Result<(), Error> {
    if grant.db == ALL {
        return Err(Error::invalid("a grant on a collection needs a database, not *"));
    }
    if collection.is_empty() {
        return Err(Error::invalid("a collection in a grant can't be empty"));
    }
    if grant.role == Role::Admin {
        return Err(Error::invalid("a grant on a collection is read or readWrite"));
    }
    Ok(())
}

// worked out once at login, so each request is a cheap check
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Access {
    all: Option<Role>,
    some: Vec<(String, Role)>,
    // (database, collection, role), which stands in for the database's role on that collection
    collections: Vec<(String, String, Role)>,
}

impl Access {
    pub fn root() -> Access {
        Access { all: Some(Role::Admin), some: Vec::new(), collections: Vec::new() }
    }

    pub fn new(grants: &[Grant]) -> Access {
        let mut access = Access { all: None, some: Vec::new(), collections: Vec::new() };
        for grant in grants {
            if let Some(collection) = &grant.collection {
                let found = access.collections
                    .iter_mut()
                    .find(|(db, name, _)| *db == grant.db && name == collection);
                match found {
                    Some(found) => {
                        found.2 = found.2.max(grant.role);
                    }
                    None => {
                        access.collections.push((grant.db.clone(), collection.clone(), grant.role));
                    }
                }
                continue;
            }
            if grant.db == ALL {
                access.all = access.all.max(Some(grant.role));
                continue;
            }
            match access.some.iter_mut().find(|(db, _)| *db == grant.db) {
                Some(found) => {
                    found.1 = found.1.max(grant.role);
                }
                None => access.some.push((grant.db.clone(), grant.role)),
            }
        }
        access.some.sort();
        access.collections.sort();
        access
    }

    pub fn allows(&self, db: &str, needs: Role) -> bool {
        self.all >= Some(needs) || self.some.iter().any(|(name, role)| name == db && *role >= needs)
    }

    pub fn role_on(&self, db: &str) -> Option<Role> {
        let own = self.some
            .iter()
            .find(|(name, _)| name == db)
            .map(|(_, role)| *role);
        self.all.max(own)
    }

    // a grant on the collection if there is one, else the role on its database
    pub fn role_on_collection(&self, db: &str, collection: &str) -> Option<Role> {
        let own = self.collections
            .iter()
            .find(|(name, found, _)| name == db && found == collection)
            .map(|(_, _, role)| *role);
        own.or_else(|| self.role_on(db))
    }

    pub fn allows_collection(&self, db: &str, collection: &str, needs: Role) -> bool {
        self.role_on_collection(db, collection) >= Some(needs)
    }

    // some grant reaches the database, even if only one collection of it
    pub fn has_access(&self, db: &str) -> bool {
        self.role_on(db).is_some() || self.collections.iter().any(|(name, _, _)| name == db)
    }

    pub fn sees_all(&self) -> bool {
        self.all.is_some()
    }

    pub fn is_server_admin(&self) -> bool {
        self.all == Some(Role::Admin)
    }
}

// never the password, only what SCRAM needs
#[derive(Clone, PartialEq)]
pub struct User {
    pub grants: Vec<Grant>,
    pub salt: Vec<u8>,
    pub iterations: u32,
    pub stored_key: [u8; 32],
    pub server_key: [u8; 32],
}

impl fmt::Debug for User {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("User").field("grants", &self.grants).finish_non_exhaustive()
    }
}

const MIN_PASSWORD: usize = 8;
const MAX_PASSWORD: usize = 256;
const MAX_NAME: usize = 64;

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '@')
}

// SCRAM has to escape a comma and an equals sign
pub fn check_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.len() > MAX_NAME || !name.chars().all(name_char) {
        return Err(
            Error::invalid(format!("a user name is 1 to {} letters, digits, or _ . - @", MAX_NAME))
        );
    }
    Ok(())
}

fn password_char(c: char) -> bool {
    c.is_ascii_graphic() || c == ' '
}

// SASLprep needs Unicode tables, so only plain ASCII passwords are accepted
fn check_password(password: &str) -> Result<(), Error> {
    if !password.chars().all(password_char) {
        return Err(
            Error::invalid("a password can only have ASCII letters, digits, punctuation and spaces")
        );
    }
    if password.len() < MIN_PASSWORD || password.len() > MAX_PASSWORD {
        return Err(
            Error::invalid(format!("a password is {} to {} bytes long", MIN_PASSWORD, MAX_PASSWORD))
        );
    }
    Ok(())
}

impl User {
    #[cfg(test)]
    pub fn new(password: &str, role: Role) -> Result<User, Error> {
        User::with_grants(password, vec![Grant::all(role)])
    }

    // slow on purpose, call it before taking the lock of the users
    pub fn with_grants(password: &str, grants: Vec<Grant>) -> Result<User, Error> {
        check_password(password)?;
        let salt = scram::new_salt()?;
        let (stored_key, server_key) = scram::derive(password, &salt, scram::ITERATIONS);
        Ok(User { grants, salt, iterations: scram::ITERATIONS, stored_key, server_key })
    }

    pub fn is_server_admin(&self) -> bool {
        self.grants.iter().any(|grant| grant.db == ALL && grant.role == Role::Admin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_does_not_print_its_keys() {
        let user = User::new("a good password", Role::Read).unwrap();
        let text = format!("{:?}", user);
        assert!(text.contains("Read"), "{}", text);
        assert!(!text.contains("stored_key") && !text.contains("server_key"), "{}", text);
        assert!(!text.contains(&format!("{:?}", user.stored_key)), "{}", text);
    }

    #[test]
    fn a_password_is_plain_ascii() {
        assert!(User::new("a good password", Role::Read).is_ok());
        assert!(User::new("p4ss!word~", Role::Read).is_ok());
        for bad in [
            "pässword long",
            "密码密码密码密码",
            "tab\there long",
            "new\nline long",
            "nul\0 long long",
        ] {
            let error = User::new(bad, Role::Read).err().unwrap();
            assert_eq!(error.code(), "invalid", "{:?}", bad);
            assert!(error.message().contains("ASCII"), "{:?}", bad);
        }
    }

    fn grant(db: &str, role: Role) -> Grant {
        Grant { db: db.to_string(), collection: None, role }
    }

    fn on(db: &str, collection: &str, role: Role) -> Grant {
        Grant { db: db.to_string(), collection: Some(collection.to_string()), role }
    }

    #[test]
    fn access_is_the_strongest_grant_that_matches_the_database() {
        let access = Access::new(
            &[
                grant("shop", Role::ReadWrite),
                grant("*", Role::Read),
                grant("logs", Role::Admin),
                grant("shop", Role::Admin),
            ]
        );
        assert_eq!(access.role_on("shop"), Some(Role::Admin));
        assert_eq!(access.role_on("logs"), Some(Role::Admin));
        assert_eq!(access.role_on("other"), Some(Role::Read));
        assert!(access.allows("other", Role::Read) && !access.allows("other", Role::ReadWrite));
        assert!(access.allows("shop", Role::Admin));
        assert!(access.sees_all());
        assert!(!access.is_server_admin());

        let one = Access::new(&[grant("shop", Role::ReadWrite)]);
        assert_eq!(one.role_on("shop"), Some(Role::ReadWrite));
        assert_eq!(one.role_on("shops"), None);
        assert_eq!(one.role_on("*"), None);
        assert!(!one.allows("other", Role::Read));
        assert!(one.allows("shop", Role::Read) && !one.allows("shop", Role::Admin));
        assert!(!one.sees_all());

        assert!(Access::root().allows("anything", Role::Admin));
        assert!(Access::root().is_server_admin() && Access::root().sees_all());
        assert!(Access::new(&[Grant::all(Role::Admin)]).is_server_admin());
        assert!(!Access::new(&[grant("shop", Role::Admin)]).is_server_admin());
    }

    #[test]
    fn the_same_grants_in_any_order_are_the_same_access() {
        let one = Access::new(&[grant("a", Role::Read), grant("b", Role::Admin)]);
        let two = Access::new(
            &[grant("b", Role::Admin), grant("a", Role::Read), grant("a", Role::Read)]
        );
        assert_eq!(one, two);
        assert_ne!(one, Access::new(&[grant("a", Role::Read), grant("b", Role::ReadWrite)]));
    }

    #[test]
    fn grants_need_a_database_name_or_a_star_each_once_and_at_least_one() {
        assert!(check_grants(&[grant("*", Role::Read), grant("shop", Role::Admin)]).is_ok());
        assert_eq!(check_grants(&[]).unwrap_err().code(), "invalid");
        for bad in ["", "a b", "a.b", "admin", "local", "_users", "**"] {
            let error = check_grants(&[grant(bad, Role::Read)]).unwrap_err();
            assert_eq!(error.code(), "invalid", "{:?}", bad);
        }
        let twice = check_grants(&[grant("shop", Role::Read), grant("shop", Role::Admin)]);
        assert_eq!(twice.unwrap_err().code(), "invalid");
        assert!(check_grants(&[grant("*", Role::Read), grant("*", Role::Read)]).is_err());
    }

    #[test]
    fn a_grant_on_a_collection_takes_the_place_of_the_database_grant_for_that_collection() {
        let access = Access::new(
            &[grant("shop", Role::ReadWrite), on("shop", "secrets", Role::Read)]
        );
        assert_eq!(access.role_on_collection("shop", "orders"), Some(Role::ReadWrite));
        assert_eq!(access.role_on_collection("shop", "secrets"), Some(Role::Read));
        assert!(access.allows_collection("shop", "orders", Role::ReadWrite));
        assert!(access.allows_collection("shop", "secrets", Role::Read));
        assert!(!access.allows_collection("shop", "secrets", Role::ReadWrite));
        assert!(access.allows("shop", Role::ReadWrite));

        let wider = Access::new(&[grant("*", Role::Read), on("shop", "orders", Role::ReadWrite)]);
        assert!(wider.allows_collection("shop", "orders", Role::ReadWrite));
        assert!(!wider.allows_collection("shop", "other", Role::ReadWrite));
        assert!(wider.allows_collection("logs", "orders", Role::Read));
        assert!(!wider.allows_collection("logs", "orders", Role::ReadWrite));

        let only = Access::new(&[on("shop", "orders", Role::ReadWrite)]);
        assert!(only.allows_collection("shop", "orders", Role::ReadWrite));
        assert!(!only.allows_collection("shop", "other", Role::Read));
        assert!(!only.allows_collection("logs", "orders", Role::Read));
        assert_eq!(only.role_on_collection("shop", "other"), None);
        // it is not a grant on the database
        assert!(!only.allows("shop", Role::Read));
        assert_eq!(only.role_on("shop"), None);
        assert!(!only.sees_all() && !only.is_server_admin());
        assert!(only.has_access("shop"));
        assert!(!only.has_access("logs"));
        assert!(Access::new(&[grant("shop", Role::Read)]).has_access("shop"));
        assert!(!Access::new(&[grant("shop", Role::Read)]).has_access("logs"));
        assert!(Access::root().allows_collection("any", "thing", Role::Admin));
    }

    #[test]
    fn the_same_collection_grants_in_any_order_are_the_same_access() {
        let one = Access::new(&[on("a", "x", Role::Read), on("a", "y", Role::ReadWrite)]);
        let two = Access::new(
            &[on("a", "y", Role::ReadWrite), on("a", "x", Role::Read), on("a", "x", Role::Read)]
        );
        assert_eq!(one, two);
        assert_ne!(one, Access::new(&[on("a", "x", Role::Read), on("a", "y", Role::Read)]));
        assert_ne!(one, Access::new(&[grant("a", Role::Read), grant("a", Role::ReadWrite)]));
    }

    #[test]
    fn a_collection_grant_is_read_or_readwrite_on_a_database_and_each_one_once() {
        let two = [on("shop", "orders", Role::Read), on("shop", "users", Role::ReadWrite)];
        assert!(check_grants(&two).is_ok());
        let both = [grant("shop", Role::Admin), on("shop", "orders", Role::Read)];
        assert!(check_grants(&both).is_ok());
        for bad in [
            on("shop", "orders", Role::Admin),
            on("*", "orders", Role::Read),
            on("shop", "", Role::Read),
            on("a b", "orders", Role::Read),
        ] {
            assert_eq!(check_grants(&[bad.clone()]).unwrap_err().code(), "invalid", "{:?}", bad);
        }
        let twice = check_grants(&[on("shop", "a", Role::Read), on("shop", "a", Role::ReadWrite)]);
        assert_eq!(twice.unwrap_err().code(), "invalid");
    }
}
