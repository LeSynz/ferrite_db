use std::num::NonZeroU32;
use std::sync::OnceLock;

use ring::digest::{ self, SHA256 };
use ring::hmac;
use ring::pbkdf2;
use ring::rand::{ SecureRandom, SystemRandom };

use super::{ Grant, User };
use crate::error::Error;

// SCRAM-SHA-256 as in RFC 5802 and RFC 7677, the server side

pub const ITERATIONS: u32 = 15_000;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 18;
const MAX_CLIENT_NONCE: usize = 128;

pub fn new_salt() -> Result<Vec<u8>, Error> {
    let mut salt = vec![0u8; SALT_LEN];
    random(&mut salt)?;
    Ok(salt)
}

fn random(out: &mut [u8]) -> Result<(), Error> {
    SystemRandom::new()
        .fill(out)
        .map_err(|_| Error::storage("cannot get random bytes"))
}

fn sign(key: &[u8], message: &[u8]) -> [u8; 32] {
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), message);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(digest::digest(&SHA256, data).as_ref());
    out
}

pub fn derive(password: &str, salt: &[u8], iterations: u32) -> ([u8; 32], [u8; 32]) {
    let mut salted = [0u8; 32];
    let rounds = NonZeroU32::new(iterations).unwrap_or(NonZeroU32::MIN);
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, rounds, salt, password.as_bytes(), &mut salted);
    (sha256(&sign(&salted, b"Client Key")), sign(&salted, b"Server Key"))
}

// compares the MACs of both under a key that was just made up, so the time tells nothing
fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut key = [0u8; 32];
    if random(&mut key).is_err() {
        return false;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    hmac::verify(&key, b, hmac::sign(&key, a).as_ref()).is_ok()
}

// an unknown name gets a stable fake salt, so the reply doesn't reveal who exists
fn pretend_salt(name: &str) -> Vec<u8> {
    static SECRET: OnceLock<[u8; 32]> = OnceLock::new();
    let secret = SECRET.get_or_init(|| {
        let mut secret = [0u8; 32];
        let _ = random(&mut secret);
        secret
    });
    sign(secret, name.as_bytes())[..SALT_LEN].to_vec()
}

pub struct Exchange {
    name: String,
    client_first_bare: String,
    server_first: String,
    nonce: String,
    stored_key: [u8; 32],
    server_key: [u8; 32],
    grants: Option<Vec<Grant>>,
}

// the client's first message, "n,,n=<name>,r=<nonce>". `find` looks the user up
pub fn start(
    client_first: &str,
    find: impl FnOnce(&str) -> Option<User>
) -> Result<(Exchange, String), Error> {
    let mut nonce = [0u8; NONCE_LEN];
    random(&mut nonce)?;
    start_with(client_first, find, &base64(&nonce))
}

fn start_with(
    client_first: &str,
    find: impl FnOnce(&str) -> Option<User>,
    server_nonce: &str
) -> Result<(Exchange, String), Error> {
    let bad = || Error::unauthorized("bad authentication message");
    let bare = client_first.strip_prefix("n,,").ok_or_else(bad)?;
    let (name, nonce) = bare.split_once(',').ok_or_else(bad)?;
    let name = name.strip_prefix("n=").ok_or_else(bad)?;
    let client_nonce = nonce.strip_prefix("r=").ok_or_else(bad)?;
    let printable = |c: char| c.is_ascii_graphic() && c != ',';
    if
        client_nonce.is_empty() ||
        client_nonce.len() > MAX_CLIENT_NONCE ||
        !client_nonce.chars().all(printable)
    {
        return Err(bad());
    }

    let (salt, iterations, stored_key, server_key, grants) = match find(name) {
        Some(user) =>
            (user.salt, user.iterations, user.stored_key, user.server_key, Some(user.grants)),
        None => {
            // keys nobody has, so no proof will ever match
            let mut nothing = [0u8; 32];
            random(&mut nothing)?;
            (pretend_salt(name), ITERATIONS, nothing, nothing, None)
        }
    };

    let nonce = format!("{}{}", client_nonce, server_nonce);
    let server_first = format!("r={},s={},i={}", nonce, base64(&salt), iterations);
    let exchange = Exchange {
        name: name.to_string(),
        client_first_bare: bare.to_string(),
        server_first: server_first.clone(),
        nonce,
        stored_key,
        server_key,
        grants,
    };
    Ok((exchange, server_first))
}

impl Exchange {
    pub fn name(&self) -> &str {
        &self.name
    }

    // changes with every new password, since each one gets a new salt
    pub fn stored_key(&self) -> [u8; 32] {
        self.stored_key
    }

    // the client's last message, "c=biws,r=<nonce>,p=<proof>". Gives the grants and the server's "v=<signature>"
    pub fn finish(self, client_final: &str) -> Result<(Vec<Grant>, String), Error> {
        let failed = || Error::unauthorized("authentication failed");
        let (without_proof, proof) = client_final.rsplit_once(",p=").ok_or_else(failed)?;
        // biws is "n,,", no channel binding
        if without_proof != format!("c=biws,r={}", self.nonce) {
            return Err(failed());
        }
        let proof = unbase64(proof)
            .filter(|p| p.len() == 32)
            .ok_or_else(failed)?;

        let message = format!("{},{},{}", self.client_first_bare, self.server_first, without_proof);
        let signature = sign(&self.stored_key, message.as_bytes());
        let mut client_key = [0u8; 32];
        for i in 0..32 {
            client_key[i] = proof[i] ^ signature[i];
        }

        let proven = same(&sha256(&client_key), &self.stored_key);
        match self.grants {
            Some(grants) if proven => {
                let server_signature = sign(&self.server_key, message.as_bytes());
                Ok((grants, format!("v={}", base64(&server_signature))))
            }
            _ => Err(failed()),
        }
    }
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n =
            ((chunk[0] as u32) << 16) |
            ((*chunk.get(1).unwrap_or(&0) as u32) << 8) |
            (*chunk.get(2).unwrap_or(&0) as u32);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn unbase64(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if text.len() % 4 != 0 {
        return None;
    }

    let mut out = Vec::with_capacity((text.len() / 4) * 3);
    for (i, chunk) in text.chunks(4).enumerate() {
        let last = (i + 1) * 4 == text.len();
        let padding = chunk
            .iter()
            .rev()
            .take_while(|b| **b == b'=')
            .count();
        if padding > 2 || (padding > 0 && !last) {
            return None;
        }

        let mut n = 0u32;
        for b in &chunk[..4 - padding] {
            let sextet = ALPHABET.iter().position(|a| a == b)? as u32;
            n = (n << 6) | sextet;
        }
        n <<= 6 * (padding as u32);
        // the bits that padding leaves over have to be zero
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        if bytes[3 - padding..].iter().any(|b| *b != 0) {
            return None;
        }
        out.extend_from_slice(&bytes[..3 - padding]);
    }
    Some(out)
}

// the client's first message, for a server that logs in to another one
pub fn client_first(name: &str) -> Result<String, Error> {
    let mut nonce = [0u8; NONCE_LEN];
    random(&mut nonce)?;
    Ok(format!("n,,n={},r={}", name, base64(&nonce)))
}

// the last message, and the signature the server has to answer with
pub fn client_final(password: &str, client_first: &str, server_first: &str) -> (String, String) {
    let bare = client_first.strip_prefix("n,,").unwrap();
    let field = |key: &str| {
        server_first
            .split(',')
            .find_map(|part| part.strip_prefix(key))
            .unwrap()
    };
    let (nonce, salt, iterations) = (field("r="), unbase64(field("s=")).unwrap(), field("i="));

    let mut salted = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(iterations.parse().unwrap()).unwrap(),
        &salt,
        password.as_bytes(),
        &mut salted
    );
    let client_key = sign(&salted, b"Client Key");
    let without_proof = format!("c=biws,r={}", nonce);
    let message = format!("{},{},{}", bare, server_first, without_proof);
    let signature = sign(&sha256(&client_key), message.as_bytes());
    let proof: Vec<u8> = client_key
        .iter()
        .zip(signature)
        .map(|(a, b)| a ^ b)
        .collect();
    let server_signature = sign(&sign(&salted, b"Server Key"), message.as_bytes());
    (format!("{},p={}", without_proof, base64(&proof)), format!("v={}", base64(&server_signature)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::Role;

    fn user(password: &str, role: Role) -> User {
        let salt = vec![7u8; SALT_LEN];
        let (stored_key, server_key) = derive(password, &salt, 4096);
        User { grants: vec![Grant::all(role)], salt, iterations: 4096, stored_key, server_key }
    }

    #[test]
    fn base64_is_the_standard_one() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded);
            assert_eq!(unbase64(coded).unwrap(), plain.as_bytes());
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(unbase64(&base64(&all)).unwrap(), all);
    }

    #[test]
    fn base64_that_is_not_what_base64_makes_is_refused() {
        for bad in [
            "Zg=",
            "Zg",
            "Z===",
            "Zm9v=",
            "Zm8=Zm8=",
            "Zm9*",
            "Zg==\n",
            "Zh==",
            "Zm9=",
            "=Zm9",
        ] {
            assert!(unbase64(bad).is_none(), "{:?}", bad);
        }
    }

    #[test]
    fn the_example_of_rfc_7677_comes_out_the_same() {
        let salt = unbase64("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let (stored_key, server_key) = derive("pencil", &salt, 4096);
        let stored = User {
            grants: vec![Grant::all(Role::Read)],
            salt,
            iterations: 4096,
            stored_key,
            server_key,
        };

        let (exchange, first) = start_with(
            "n,,n=user,r=rOprNGfwEbeRWgbNEkqO",
            |name| (name == "user").then(|| stored),
            "%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0"
        ).unwrap();
        assert_eq!(
            first,
            "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"
        );

        let last =
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
        let (grants, signature) = exchange.finish(last).unwrap();
        assert_eq!(grants, vec![Grant::all(Role::Read)]);
        assert_eq!(signature, "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=");
    }

    #[test]
    fn a_client_with_the_password_gets_in_and_checks_the_server_back() {
        let stored = user("correct horse", Role::ReadWrite);
        let first = "n,,n=alice,r=fyko+d2lbbFgONRv9qkxdawL";
        let (exchange, server_first) = start(first, |_| Some(stored.clone())).unwrap();
        let (last, expected) = client_final("correct horse", first, &server_first);

        let (grants, signature) = exchange.finish(&last).unwrap();
        assert_eq!(grants, vec![Grant::all(Role::ReadWrite)]);
        assert_eq!(signature, expected);
    }

    #[test]
    fn a_wrong_password_or_a_changed_message_is_refused() {
        let stored = user("correct horse", Role::Admin);
        let first = "n,,n=alice,r=abc123";
        let attempt = |password: &str| {
            let (exchange, server_first) = start(first, |_| Some(stored.clone())).unwrap();
            let (last, _) = client_final(password, first, &server_first);
            (exchange, last)
        };

        let (exchange, last) = attempt("wrong horse");
        assert!(exchange.finish(&last).is_err());

        let (exchange, last) = attempt("correct horse");
        assert!(exchange.finish(&last.replace("r=abc123", "r=abc124")).is_err());

        let (exchange, last) = attempt("correct horse");
        let at = last.find("p=").unwrap() + 2;
        let mut bytes = last.into_bytes();
        bytes[at] = if bytes[at] == b'A' { b'B' } else { b'A' };
        assert!(exchange.finish(&String::from_utf8(bytes).unwrap()).is_err());

        for last in ["", "p=", "c=biws,p=AAAA", "c=eSws,r=x,p=AAAA", "x,p=AA==", ",p="] {
            let (exchange, _) = start(first, |_| Some(stored.clone())).unwrap();
            assert!(exchange.finish(last).is_err(), "{:?}", last);
        }
    }

    #[test]
    fn a_name_that_is_not_a_user_gets_a_salt_and_then_fails() {
        let first = "n,,n=nobody,r=abc";
        let (one, server_first) = start(first, |_| None).unwrap();
        let (_, again) = start(first, |_| None).unwrap();
        let salt = |text: &str| text.split(',').nth(1).unwrap().to_string();
        assert_eq!(salt(&server_first), salt(&again));
        assert!(server_first.ends_with(&format!("i={}", ITERATIONS)));
        let (_, other) = start("n,,n=somebody,r=abc", |_| None).unwrap();
        assert_ne!(salt(&server_first), salt(&other));

        let (last, _) = client_final("any password at all", first, &server_first);
        assert!(one.finish(&last).is_err());
    }

    #[test]
    fn the_first_message_has_to_be_well_formed() {
        for bad in [
            "",
            "n,,",
            "n,,n=alice",
            "n,,n=alice,r=",
            "n,,n=alice,r=a,b",
            "n,,n=alice,r=a b",
            "y,,n=alice,r=abc",
            "p=tls-unique,,n=alice,r=abc",
            "n,a=x,n=alice,r=abc",
            "n,,r=abc,n=alice",
        ] {
            assert!(start(bad, |_| None).is_err(), "{:?}", bad);
        }
        let long = format!("n,,n=alice,r={}", "x".repeat(MAX_CLIENT_NONCE + 1));
        assert!(start(&long, |_| None).is_err());
        let longest = format!("n,,n=alice,r={}", "x".repeat(MAX_CLIENT_NONCE));
        assert!(start(&longest, |_| None).is_ok());
    }

    #[test]
    fn an_exchange_knows_the_name_it_started_with() {
        let (exchange, _) = start("n,,n=alice,r=abc", |_| None).unwrap();
        assert_eq!(exchange.name(), "alice");
    }

    #[test]
    fn same_tells_equal_from_not_equal() {
        let (a, mut b) = ([1u8; 32], [1u8; 32]);
        assert!(same(&a, &b));
        b[31] = 2;
        assert!(!same(&a, &b));
        b[31] = 1;
        b[0] = 0;
        assert!(!same(&a, &b));
    }

    #[test]
    fn a_new_user_keeps_no_password_and_checks_it_has_a_fit_one() {
        let made = User::new("a good password", Role::Read).unwrap();
        assert_eq!(made.iterations, ITERATIONS);
        assert_eq!(made.salt.len(), SALT_LEN);
        assert_ne!(made, User::new("a good password", Role::Read).unwrap());
        assert!(User::new("short", Role::Read).is_err());
        assert!(User::new(&"x".repeat(257), Role::Read).is_err());
    }
}
