use std::io::{ self, BufRead, BufReader, ErrorKind };
use std::time::{ Duration, Instant };

use super::{ Connection, Format, hang_up, render, reply, send, shared };
use crate::document::document::Document;
use crate::document::value::Value;
use crate::engine::databases::{ self, Databases };
use crate::engine::feed::{ Event, Subscription, Wait };
use crate::error::Error;
use crate::protocol::request::{ Request, error, watching };
use crate::query::filter::{ Filter, validate };

// how long a watch waits for a change before it looks at its client and its user
const TICK: Duration = Duration::from_millis(100);

const BATCH: usize = 64 << 10;

pub struct Following {
    subscription: Subscription,
    collection: Option<String>,
    filter: Document,
}

pub fn begin(
    databases: &Databases,
    name: &str,
    request: Request,
    following: &mut Option<Following>
) -> Document {
    let Request::Watch { collection, filter, resume } = request else {
        return error(&Error::bad_request("not a watch"));
    };
    if let Err(e) = databases::check_name(name).and_then(|_| validate(&filter)) {
        return error(&e);
    }
    // a watch that made the database would let a reader fill the data directory
    let Some(handle) = databases.get(name) else {
        return error(&Error::invalid("no such database, a watch needs one that a write has made"));
    };
    let feed = {
        let db = shared(&handle.db);
        if db.is_closed() {
            return error(&Error::invalid("the database was dropped"));
        }
        db.feed()
    };
    match feed.watch(resume.as_deref()) {
        Ok(subscription) => {
            let first = watching(subscription.token());
            *following = Some(Following { subscription, collection, filter });
            first
        }
        Err(e) => error(&e),
    }
}

pub(super) enum Heard {
    Nothing,
    Closed,
    Spoke,
}

pub(super) fn listen<S: Connection>(reader: &mut BufReader<S>) -> io::Result<Heard> {
    reader.get_mut().set_deadline(Instant::now() + Duration::from_millis(1));
    match reader.fill_buf() {
        Ok(bytes) if bytes.is_empty() => Ok(Heard::Closed),
        Ok(_) => Ok(Heard::Spoke),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            Ok(Heard::Nothing),
        Err(e) => Err(e),
    }
}

fn wanted(event: &Event, collection: Option<&str>, filter: &Filter) -> bool {
    if let Some(collection) = collection {
        match event.doc.fields.get("coll") {
            Some(Value::String(coll)) if coll == collection => {}
            _ => {
                return false;
            }
        }
    }
    filter.matches(&event.doc)
}

pub(super) fn flush<S: Connection>(
    reader: &mut BufReader<S>,
    bytes: &mut Vec<u8>,
    wait: Duration
) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    reader.get_mut().set_deadline(Instant::now() + wait);
    send(reader.get_mut(), bytes)?;
    bytes.clear();
    Ok(())
}

// the writers never wait for this thread, but it waits for the client's socket, up to `idle`
pub fn follow<S: Connection>(
    reader: &mut BufReader<S>,
    format: Format,
    following: Following,
    idle: Duration,
    mut lapsed: impl FnMut() -> bool
) -> io::Result<()> {
    let Following { subscription, collection, filter } = following;
    let filter = Filter::compile(&filter).map_err(|e| io::Error::other(e.to_string()))?;
    let mut checked = Instant::now();
    let mut out: Vec<u8> = Vec::new();

    loop {
        match subscription.wait(TICK) {
            Wait::Events(events) => {
                for event in events {
                    if wanted(&event, collection.as_deref(), &filter) {
                        out.extend(render(format, &event.doc));
                    }
                    if out.len() >= BATCH {
                        flush(reader, &mut out, idle)?;
                    }
                }
                flush(reader, &mut out, idle)?;
            }
            Wait::Quiet => {}
            Wait::Ended(e) => {
                reply(reader, format, &error(&e), idle)?;
                return hang_up(reader);
            }
        }

        if checked.elapsed() < TICK {
            continue;
        }
        checked = Instant::now();
        if lapsed() {
            let refusal = error(
                &Error::unauthorized("your user was changed or dropped, log in again")
            );
            reply(reader, format, &refusal, idle)?;
            return hang_up(reader);
        }
        match listen(reader)? {
            Heard::Nothing => {}
            Heard::Closed => {
                return Ok(());
            }
            Heard::Spoke => {
                let refusal = error(
                    &Error::bad_request("a watch takes no more requests, close the socket to stop it")
                );
                reply(reader, format, &refusal, idle)?;
                return hang_up(reader);
            }
        }
    }
}
