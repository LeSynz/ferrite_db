use std::net::{ TcpListener, ToSocketAddrs };
use std::path::Path;
use std::process;
use std::time::Duration;

use crate::engine::database::Database;
use crate::engine::memory;
use crate::server::{ auth, tls };
use crate::storage::log::SyncPolicy;

mod document;
mod engine;
mod error;
mod protocol;
mod query;
mod server;
mod storage;
mod users;

fn main() {
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or_else(|| String::from("127.0.0.1:7878"));

    // "group", or milliseconds between fsyncs, where 0 syncs on every write
    let policy = match args.next().as_deref() {
        None => SyncPolicy::Every(Duration::from_millis(100)),
        Some("group") => SyncPolicy::Group,
        Some(text) =>
            match text.parse::<u64>() {
                Ok(0) => SyncPolicy::Always,
                Ok(ms) => SyncPolicy::Every(Duration::from_millis(ms)),
                Err(_) => {
                    eprintln!("sync must be \"group\" or a number of milliseconds");
                    process::exit(1);
                }
            }
    };

    // in the environment and not an argument, which `ps` shows to everyone
    let token = match std::env::var("FERRITE_TOKEN") {
        Ok(token) => {
            if let Err(e) = auth::check_strength(&token) {
                eprintln!("{}", e);
                process::exit(1);
            }
            Some(token)
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => {
            eprintln!("FERRITE_TOKEN is not valid text");
            process::exit(1);
        }
    };

    // the paths are not secret, so they can be in the environment like the token
    let tls = match (std::env::var_os("FERRITE_TLS_CERT"), std::env::var_os("FERRITE_TLS_KEY")) {
        (Some(cert), Some(key)) => {
            let config = tls::load(Path::new(&cert), Path::new(&key)).unwrap_or_else(|e| {
                eprintln!("{}", e);
                process::exit(1);
            });
            Some(config)
        }
        (None, None) => None,
        _ => {
            eprintln!("FERRITE_TLS_CERT and FERRITE_TLS_KEY have to be set together");
            process::exit(1);
        }
    };

    // All of that before the log is opened or the port is, so that a start that is
    // refused leaves nothing behind and is never listening, not even for a moment.
    let local = match is_loopback(&addr) {
        Ok(local) => local,
        Err(e) => {
            eprintln!("cannot listen on {}: {}", addr, e);
            process::exit(1);
        }
    };
    if token.is_none() && !local {
        eprintln!("refusing to listen on {} without a FERRITE_TOKEN set", addr);
        process::exit(1);
    }
    if token.is_some() && tls.is_none() && !local {
        eprintln!("warning: listening on {} without TLS, so the token goes over the network as plain text", addr);
    }

    // in megabytes, the size of the whole process counts
    let max_memory = match std::env::var("FERRITE_MAX_MEMORY") {
        Ok(text) =>
            match text.parse::<usize>() {
                Ok(mb) if mb > 0 && memory::resident().is_some() => Some(mb << 20),
                Ok(_) => {
                    eprintln!(
                        "FERRITE_MAX_MEMORY has to be above 0, and needs /proc to be measured"
                    );
                    process::exit(1);
                }
                Err(_) => {
                    eprintln!("FERRITE_MAX_MEMORY must be a number of megabytes");
                    process::exit(1);
                }
            }
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => {
            eprintln!("FERRITE_MAX_MEMORY is not valid text");
            process::exit(1);
        }
    };

    let listener = TcpListener::bind(&addr).unwrap_or_else(|e| {
        eprintln!("cannot listen on {}: {}", addr, e);
        process::exit(1);
    });
    let db = Database::open(Path::new("ferrite.log"), policy).unwrap_or_else(|e| {
        eprintln!("{}", e);
        process::exit(1);
    });

    if let Some(max) = max_memory {
        memory::watch(max, db.full_flag());
    }

    println!(
        "ferrite listening on {}{}{}",
        addr,
        if tls.is_some() {
            " (tls)"
        } else {
            ""
        },
        if token.is_some() {
            " (token required)"
        } else if db.has_users() {
            " (login required)"
        } else {
            ""
        }
    );
    server::serve_with(listener, db, server::Limits::default(), token, tls);
}

// Whether every address the name can mean is a loopback one. Works on the name as it was
// given, since it is what is bound, and has to be known before anything is.
fn is_loopback(addr: &str) -> std::io::Result<bool> {
    let addrs: Vec<_> = addr.to_socket_addrs()?.collect();
    Ok(!addrs.is_empty() && addrs.iter().all(|a| a.ip().is_loopback()))
}
