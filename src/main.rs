use std::net::TcpListener;
use std::path::Path;
use std::process;
use std::time::Duration;

use crate::engine::database::Database;
use crate::storage::log::SyncPolicy;

mod document;
mod engine;
mod protocol;
mod query;
mod server;
mod storage;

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

    let db = Database::open(Path::new("ferrite.log"), policy).unwrap_or_else(|e| {
        eprintln!("{}", e);
        process::exit(1);
    });
    let listener = TcpListener::bind(&addr).unwrap_or_else(|e| {
        eprintln!("cannot listen on {}: {}", addr, e);
        process::exit(1);
    });

    println!("ferrite listening on {}", addr);
    server::serve(listener, db);
}
