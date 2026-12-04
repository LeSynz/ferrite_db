use std::collections::HashMap;
use std::fs::File;
use std::io::{ self, BufReader };
use std::sync::Arc;
use std::thread;
use std::time::{ Duration, Instant };

use super::changes::{ Heard, flush, listen };
use super::{ Connection, Context, shared };
use crate::document::document::Document;
use crate::engine::databases::{ Handle, USERS_LOG_NAME };
use crate::error::Error;
use crate::protocol::request::{ error, replicating };
use crate::replication::{ Frame, encode };
use crate::storage::log::{ self, Mark };

// how often the logs are looked at for new bytes, which is how late a follower can be on a quiet server
const POLL: Duration = Duration::from_millis(20);

const BEAT: Duration = Duration::from_secs(1);

// the most one frame holds, unless a single record is bigger
const CHUNK: usize = 1 << 20;

// what a follower has of each log: the length of its file and the checksum of the last record in it
pub type Offers = Vec<(String, u64, u32)>;

pub fn begin(context: &Context, offers: Offers, replicate: &mut Option<Offers>) -> Document {
    if context.status.is_follower() {
        return error(&Error::invalid("this server follows another, follow that one instead"));
    }
    if context.databases.log_path(USERS_LOG_NAME).is_none() {
        return error(
            &Error::invalid("this server has no data directory, so there is no log to follow")
        );
    }
    *replicate = Some(offers);
    replicating()
}

// one log being followed: the file as it was when `generation` was read, and how far it has been sent
struct Followed {
    handle: Option<Arc<Handle>>,
    mark: Arc<Mark>,
    generation: u64,
    file: File,
    pos: u64,
}

fn storage(e: Error) -> io::Error {
    io::Error::other(e.to_string())
}

// Starts at what the follower offered if that is still in the log, else from the start after a reset.
// A log that was rewritten has other bytes where the follower's last record ended, so its checksum doesn't match
fn open(
    context: &Context,
    name: &str,
    handle: Option<Arc<Handle>>,
    mark: Arc<Mark>,
    offered: Option<(u64, u32)>,
    out: &mut Vec<u8>
) -> io::Result<Followed> {
    let path = context.databases
        .log_path(name)
        .ok_or_else(|| io::Error::other("no data directory"))?;
    loop {
        let (generation, end) = mark.read();
        let mut file = File::open(&path)?;
        let mut pos = 8;
        let kept = match offered {
            Some((from, crc)) if from <= end => log::checksum_before(&mut file, from)? == Some(crc),
            _ => false,
        };
        match offered {
            Some((from, _)) if kept => {
                pos = from;
            }
            _ => out.extend(encode(&Frame::Reset(name.to_string()))),
        }
        // a rewrite in between would have made the file one this generation is not about
        if mark.read().0 == generation {
            return Ok(Followed { handle, mark, generation, file, pos });
        }
    }
}

// Sends the logs until the follower goes away. Nothing here holds a lock while it writes: the logs are
// read from their files up to what the writers have finished, and a follower that is slow only waits for itself.
pub fn stream<S: Connection>(
    reader: &mut BufReader<S>,
    context: &Context,
    offers: Offers,
    mut lapsed: impl FnMut() -> bool
) -> io::Result<()> {
    let idle = context.limits.idle_timeout;
    let joined = context.status.join(context.ip.to_string());
    let mut offered: HashMap<String, (u64, u32)> = offers
        .into_iter()
        .map(|(name, pos, crc)| (name, (pos, crc)))
        .collect();
    let mut followed: HashMap<String, Followed> = HashMap::new();
    let mut out = encode(&Frame::Names(context.databases.names()));
    let (mut beat, mut checked) = (Instant::now(), Instant::now());

    if let Some(mark) = shared(context.users).mark() {
        let at = offered.remove(USERS_LOG_NAME);
        followed.insert(
            USERS_LOG_NAME.to_string(),
            open(context, USERS_LOG_NAME, None, mark, at, &mut out)?
        );
    }

    loop {
        let names = context.databases.names();
        for name in &names {
            let Some(handle) = context.databases.get(name) else {
                continue;
            };
            let current = followed
                .get(name)
                .and_then(|log| log.handle.as_ref())
                .is_some_and(|had| Arc::ptr_eq(had, &handle));
            if current {
                continue;
            }
            let Some(mark) = handle.mark.clone() else {
                continue;
            };
            // a database that was dropped and made again is a new one, so it starts over
            let at = if followed.contains_key(name) { None } else { offered.remove(name) };
            match open(context, name, Some(handle), mark, at, &mut out) {
                Ok(log) => {
                    followed.insert(name.clone(), log);
                }
                // dropped since the list was taken, which the next round sees
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e);
                }
            }
        }
        let gone: Vec<String> = followed
            .iter()
            .filter(|(name, log)| log.handle.is_some() && !names.contains(name))
            .map(|(name, _)| name.clone())
            .collect();
        for name in gone {
            followed.remove(&name);
            joined.forget(&name);
            out.extend(encode(&Frame::Drop(name)));
        }

        let mut sent = false;
        for (name, log) in followed.iter_mut() {
            let (generation, end) = log.mark.read();
            if generation != log.generation {
                let (handle, mark) = (log.handle.clone(), log.mark.clone());
                *log = open(context, name, handle, mark, None, &mut out)?;
                continue;
            }
            if log.pos < end {
                let read = log::read_records_at(&mut log.file, log.pos, end, CHUNK);
                let bytes = match read {
                    Ok(bytes) if !bytes.is_empty() => bytes,
                    // a rewrite that came in after the mark was read leaves a short read, which the next round starts over from
                    other => {
                        if log.mark.read().0 != log.generation {
                            continue;
                        }
                        return Err(match other {
                            Err(e) => storage(e),
                            Ok(_) => io::Error::other("the log ends in the middle of a record"),
                        });
                    }
                };
                let start = log.pos;
                log.pos += bytes.len() as u64;
                out.extend(encode(&Frame::Records { name: name.clone(), start, end, bytes }));
                sent = true;
            }
            joined.update(name, log.pos, end);
            if out.len() >= CHUNK {
                flush(reader, &mut out, idle)?;
            }
        }
        flush(reader, &mut out, idle)?;

        if checked.elapsed() >= POLL {
            checked = Instant::now();
            if lapsed() {
                return super::hang_up(reader);
            }
            match listen(reader)? {
                Heard::Nothing => {}
                Heard::Closed => {
                    return Ok(());
                }
                Heard::Spoke => {
                    return super::hang_up(reader);
                }
            }
        }
        if !sent {
            if beat.elapsed() >= BEAT {
                beat = Instant::now();
                out.extend(encode(&Frame::Beat));
                flush(reader, &mut out, idle)?;
            }
            thread::sleep(POLL);
        }
    }
}
