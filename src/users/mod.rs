use std::fmt;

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

// never the password, only what SCRAM needs
#[derive(Clone, PartialEq)]
pub struct User {
    pub role: Role,
    pub salt: Vec<u8>,
    pub iterations: u32,
    pub stored_key: [u8; 32],
    pub server_key: [u8; 32],
}

impl fmt::Debug for User {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("User").field("role", &self.role).finish_non_exhaustive()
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

// SCRAM wants a password normalized with SASLprep, which needs Unicode tables, so only plain ASCII is taken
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
    // slow on purpose, call it before taking the database lock
    pub fn new(password: &str, role: Role) -> Result<User, Error> {
        check_password(password)?;
        let salt = scram::new_salt()?;
        let (stored_key, server_key) = scram::derive(password, &salt, scram::ITERATIONS);
        Ok(User { role, salt, iterations: scram::ITERATIONS, stored_key, server_key })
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
}
