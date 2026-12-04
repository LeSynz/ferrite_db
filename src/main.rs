use std::net::{ TcpListener, ToSocketAddrs };
use std::path::{ Path, PathBuf };
use std::process;
use std::sync::{ Arc, RwLock };
#[cfg(unix)]
use std::sync::atomic::{ AtomicI32, Ordering };
#[cfg(unix)]
use std::thread;
use std::time::Duration;

use crate::engine::databases::{ Databases, USERS_LOG };
use crate::engine::{ memory, migrate };
use crate::replication::{ Status, follower };
use crate::server::{ auth, tls };
use crate::storage::log::{ self, SyncPolicy };
use crate::users::store::UserStore;

mod document;
mod engine;
mod error;
mod protocol;
mod query;
mod replication;
mod server;
mod storage;
mod users;

// the service will use /var/lib/ferrite, until then the current directory
const DEFAULT_DATA: &str = "ferrite_data";

#[cfg(unix)]
static SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
unsafe extern "C" {
    fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
}

// all a signal handler may safely do is set a flag
#[cfg(unix)]
extern "C" fn on_signal(signum: i32) {
    SIGNAL.store(signum, Ordering::Relaxed);
}

#[cfg(unix)]
fn sync_logs_on_signal(databases: Arc<Databases>, users_log: PathBuf) {
    unsafe {
        signal(2, on_signal);
        signal(15, on_signal);
    }
    thread::spawn(move || {
        loop {
            let signum = SIGNAL.load(Ordering::Relaxed);
            if signum != 0 {
                for (path, e) in databases.sync_all() {
                    eprintln!("cannot sync {}: {}", path.display(), e);
                }
                if let Err(e) = log::sync_path(&users_log) {
                    eprintln!("cannot sync the users log: {}", e);
                }
                process::exit(128 + signum);
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
}

#[cfg(not(unix))]
fn sync_logs_on_signal(_databases: Arc<Databases>, _users_log: PathBuf) {}

fn env_text(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(text) => Some(text),
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => {
            eprintln!("{} is not valid text", name);
            process::exit(1);
        }
    }
}

// FERRITE_REPLICATE_FROM makes this server a follower. The rest is how it logs in to the leader
fn follower_config() -> Option<follower::Config> {
    let leader = env_text("FERRITE_REPLICATE_FROM")?;
    let token = env_text("FERRITE_REPLICATE_TOKEN");
    let login = match (env_text("FERRITE_REPLICATE_USER"), env_text("FERRITE_REPLICATE_PASSWORD")) {
        (Some(user), Some(password)) => Some((user, password)),
        (None, None) => None,
        _ => {
            eprintln!("FERRITE_REPLICATE_USER and FERRITE_REPLICATE_PASSWORD have to be set together");
            process::exit(1);
        }
    };
    if token.is_some() && login.is_some() {
        eprintln!("give FERRITE_REPLICATE_TOKEN or a user and password, not both");
        process::exit(1);
    }
    if !leader.contains(':') {
        eprintln!("FERRITE_REPLICATE_FROM is host:port");
        process::exit(1);
    }

    let ca = std::env::var_os("FERRITE_REPLICATE_TLS_CA");
    let cert = std::env::var_os("FERRITE_REPLICATE_TLS_CERT");
    let key = std::env::var_os("FERRITE_REPLICATE_TLS_KEY");
    let tls = match (ca, cert, key) {
        (Some(ca), Some(cert), Some(key)) =>
            Some((ca, Some((cert, key)))),
        (Some(ca), None, None) => Some((ca, None)),
        (None, None, None) => None,
        _ => {
            eprintln!("FERRITE_REPLICATE_TLS_CERT and _KEY go together and need FERRITE_REPLICATE_TLS_CA");
            process::exit(1);
        }
    };
    let tls = tls.map(|(ca, identity)| {
        let identity = identity.as_ref().map(|(cert, key)| (Path::new(cert), Path::new(key)));
        tls::client_config(Path::new(&ca), identity).unwrap_or_else(|e| {
            eprintln!("{}", e);
            process::exit(1);
        })
    });
    Some(follower::Config { leader, token, login, tls })
}

fn main() {
    let mut args = std::env::args().skip(1);
    let addr = match args.next() {
        Some(addr) => addr,
        None =>
            match std::env::var("FERRITE_ADDR") {
                Ok(addr) => addr,
                Err(std::env::VarError::NotPresent) => String::from("127.0.0.1:7878"),
                Err(_) => {
                    eprintln!("FERRITE_ADDR is not valid text");
                    process::exit(1);
                }
            }
    };

    // the argument wins over FERRITE_SYNC, which is "group", or milliseconds between fsyncs where 0 syncs on every write
    let sync = match args.next() {
        Some(text) => Some(text),
        None =>
            match std::env::var("FERRITE_SYNC") {
                Ok(text) => Some(text),
                Err(std::env::VarError::NotPresent) => None,
                Err(_) => {
                    eprintln!("FERRITE_SYNC is not valid text");
                    process::exit(1);
                }
            }
    };
    let sync = sync.unwrap_or_else(|| String::from("100"));
    let policy = SyncPolicy::parse(&sync).unwrap_or_else(|| {
        eprintln!("sync must be \"group\" or a number of milliseconds");
        process::exit(1);
    });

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

    let client_ca = std::env::var_os("FERRITE_TLS_CLIENT_CA");
    let crl = std::env::var_os("FERRITE_TLS_CRL");
    let tls = match (std::env::var_os("FERRITE_TLS_CERT"), std::env::var_os("FERRITE_TLS_KEY")) {
        (Some(cert), Some(key)) => {
            let config = tls
                ::load(
                    Path::new(&cert),
                    Path::new(&key),
                    client_ca.as_deref().map(Path::new),
                    crl.as_deref().map(Path::new)
                )
                .unwrap_or_else(|e| {
                    eprintln!("{}", e);
                    process::exit(1);
                });
            Some(config)
        }
        (None, None) if client_ca.is_none() && crl.is_none() => None,
        (None, None) => {
            eprintln!(
                "FERRITE_TLS_CLIENT_CA and FERRITE_TLS_CRL need FERRITE_TLS_CERT and FERRITE_TLS_KEY"
            );
            process::exit(1);
        }
        _ => {
            eprintln!("FERRITE_TLS_CERT and FERRITE_TLS_KEY have to be set together");
            process::exit(1);
        }
    };

    // checked before the log is opened or the port bound, so a refused start leaves nothing behind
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

    // megabytes, for the whole process. 0 is no limit, and unset is most of the memory there is
    let max_memory = match std::env::var("FERRITE_MAX_MEMORY") {
        Ok(text) =>
            match text.parse::<usize>() {
                Ok(0) => None,
                Ok(mb) if memory::resident().is_some() => Some(mb << 20),
                Ok(_) => {
                    eprintln!("FERRITE_MAX_MEMORY needs /proc to be measured, or 0 for no limit");
                    process::exit(1);
                }
                Err(_) => {
                    eprintln!("FERRITE_MAX_MEMORY must be a number of megabytes");
                    process::exit(1);
                }
            }
        Err(std::env::VarError::NotPresent) =>
            if memory::resident().is_some() { memory::default_limit() } else { None }
        Err(_) => {
            eprintln!("FERRITE_MAX_MEMORY is not valid text");
            process::exit(1);
        }
    };

    let data = std::env
        ::var_os("FERRITE_DATA")
        .map_or_else(|| PathBuf::from(DEFAULT_DATA), PathBuf::from);
    let data = std::path::absolute(&data).unwrap_or(data);

    // the log of a server from before there were databases, moved into the data directory if there is one
    let old_log = std::env
        ::var_os("FERRITE_LOG")
        .map_or_else(|| PathBuf::from("ferrite.log"), PathBuf::from);
    let old_log = std::path::absolute(&old_log).unwrap_or(old_log);

    // before the port, so clients don't sit in the backlog during a long replay
    println!("opening {}, sync {}", data.display(), sync);
    match migrate::from_single_log(&old_log, &data) {
        Ok(true) => println!("moved {} into the database default", old_log.display()),
        Ok(false) => {}
        Err(e) => {
            eprintln!("{}", e);
            process::exit(1);
        }
    }
    let replicate = follower_config();
    let opened = if replicate.is_some() {
        Databases::open_replica(&data, policy)
    } else {
        Databases::open(&data, policy)
    };
    let databases = opened.unwrap_or_else(|e| {
        eprintln!("{}", e);
        process::exit(1);
    });
    let users_log = data.join(USERS_LOG);
    let users = UserStore::open(&users_log).unwrap_or_else(|e| {
        eprintln!("{}", e);
        process::exit(1);
    });
    let databases = Arc::new(databases);
    let users = Arc::new(RwLock::new(users));
    let listener = TcpListener::bind(&addr).unwrap_or_else(|e| {
        eprintln!("cannot listen on {}: {}", addr, e);
        process::exit(1);
    });
    sync_logs_on_signal(databases.clone(), users_log);

    match max_memory {
        Some(max) => {
            println!("memory limit {} MB", max >> 20);
            memory::watch(max, databases.full_flag());
        }
        None => println!("no memory limit"),
    }

    println!(
        "ferrite listening on {}{}{}",
        addr,
        match (tls.is_some(), client_ca.is_some()) {
            (true, true) => " (tls, client certificates required)",
            (true, false) => " (tls)",
            _ => "",
        },
        if token.is_some() {
            " (token required)"
        } else if users.read().is_ok_and(|users| users.auth_required()) {
            " (login required)"
        } else {
            ""
        }
    );
    let status = match &replicate {
        Some(config) => Status::follower(&config.leader),
        None => Status::leader(),
    };
    let status = Arc::new(status);
    if let Some(config) = replicate {
        println!("read only, following {}", config.leader);
        follower::spawn(config, databases.clone(), users.clone(), status.clone());
    }
    server::serve(listener, databases, users, server::Limits::default(), token, tls, status);
}

// checks the name as given, since that is what gets bound
fn is_loopback(addr: &str) -> std::io::Result<bool> {
    let addrs: Vec<_> = addr.to_socket_addrs()?.collect();
    Ok(!addrs.is_empty() && addrs.iter().all(|a| a.ip().is_loopback()))
}
