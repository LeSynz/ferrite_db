use crate::error::Error;

pub mod scram;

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

// What the server keeps of a user: never the password, only what SCRAM needs to
// check a proof that the client knows it.
#[derive(Clone, PartialEq, Debug)]
pub struct User {
    pub role: Role,
    pub salt: Vec<u8>,
    pub iterations: u32,
    pub stored_key: [u8; 32],
    pub server_key: [u8; 32],
}

const MIN_PASSWORD: usize = 8;
const MAX_PASSWORD: usize = 256;
const MAX_NAME: usize = 64;

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '@')
}

// Names can't hold what SCRAM has to escape, a comma or an equals sign.
pub fn check_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.len() > MAX_NAME || !name.chars().all(name_char) {
        return Err(
            Error::invalid(format!("a user name is 1 to {} letters, digits, or _ . - @", MAX_NAME))
        );
    }
    Ok(())
}

fn check_password(password: &str) -> Result<(), Error> {
    if password.len() < MIN_PASSWORD || password.len() > MAX_PASSWORD {
        return Err(
            Error::invalid(format!("a password is {} to {} bytes long", MIN_PASSWORD, MAX_PASSWORD))
        );
    }
    Ok(())
}

impl User {
    // Slow on purpose, so a stolen log can't be guessed against quickly. Call it before
    // taking the database lock.
    pub fn new(password: &str, role: Role) -> Result<User, Error> {
        check_password(password)?;
        let salt = scram::new_salt()?;
        let (stored_key, server_key) = scram::derive(password, &salt, scram::ITERATIONS);
        Ok(User { role, salt, iterations: scram::ITERATIONS, stored_key, server_key })
    }
}
