use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{ AtomicU64, Ordering };
use std::time::Instant;

// What went wrong, sorted by what the client can do about it
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    // not valid JSON, or not shaped like a request
    BadRequest(String),
    // a filter, update or document that can't be used as it is
    Invalid(String),
    Duplicate(String),
    // a second document under the key of a unique index
    DuplicateKey(String),
    Unauthorized(String),
    Limit(String),
    // the disk, or the log on it. Not the client's doing
    Storage(String),
}

impl Error {
    pub fn bad_request(message: impl Into<String>) -> Error {
        Error::BadRequest(message.into())
    }

    pub fn invalid(message: impl Into<String>) -> Error {
        Error::Invalid(message.into())
    }

    pub fn duplicate(message: impl Into<String>) -> Error {
        Error::Duplicate(message.into())
    }

    pub fn duplicate_key(message: impl Into<String>) -> Error {
        Error::DuplicateKey(message.into())
    }

    pub fn unauthorized(message: impl Into<String>) -> Error {
        Error::Unauthorized(message.into())
    }

    pub fn limit(message: impl Into<String>) -> Error {
        Error::Limit(message.into())
    }

    pub fn storage(message: impl Into<String>) -> Error {
        Error::Storage(message.into())
    }

    // sent to clients next to the message, so they don't have to read the message
    pub fn code(&self) -> &'static str {
        match self {
            Error::BadRequest(_) => "bad_request",
            Error::Invalid(_) => "invalid",
            Error::Duplicate(_) => "duplicate",
            Error::DuplicateKey(_) => "duplicate_key",
            Error::Unauthorized(_) => "unauthorized",
            Error::Limit(_) => "limit",
            Error::Storage(_) => "storage",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            | Error::BadRequest(m)
            | Error::Invalid(m)
            | Error::Duplicate(m)
            | Error::DuplicateKey(m)
            | Error::Unauthorized(m)
            | Error::Limit(m)
            | Error::Storage(m) => m,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.message())
    }
}

pub struct Throttle(AtomicU64);

impl Throttle {
    pub const fn new() -> Throttle {
        Throttle(AtomicU64::new(0))
    }

    pub fn ready(&self) -> bool {
        static START: OnceLock<Instant> = OnceLock::new();
        let now = (START.get_or_init(Instant::now).elapsed().as_millis() as u64) + 1000;
        let last = self.0.load(Ordering::Relaxed);
        now - last >= 1000 &&
            self.0.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_throttle_is_ready_once_a_second() {
        let throttle = Throttle::new();
        assert!(throttle.ready());
        assert!(!throttle.ready());
        assert!(!throttle.ready());
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(throttle.ready());
        assert!(!throttle.ready());
    }

    #[test]
    fn every_kind_has_its_own_code_and_keeps_its_message() {
        let all = [
            (Error::bad_request("a"), "bad_request"),
            (Error::invalid("b"), "invalid"),
            (Error::duplicate("c"), "duplicate"),
            (Error::duplicate_key("g"), "duplicate_key"),
            (Error::unauthorized("d"), "unauthorized"),
            (Error::limit("e"), "limit"),
            (Error::storage("f"), "storage"),
        ];
        let mut codes = Vec::new();
        for (error, code) in &all {
            assert_eq!(error.code(), *code);
            assert_eq!(error.to_string(), error.message());
            codes.push(*code);
        }
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), all.len());
        assert_eq!(Error::invalid(String::from("x")).message(), "x");
    }
}
