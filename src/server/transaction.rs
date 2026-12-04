use std::sync::Arc;
use std::time::Instant;

use super::Limits;
use crate::document::document::Document;
use crate::engine::database::Database;
use crate::engine::databases::{ self, Databases, Handle };
use crate::engine::transaction::Transaction;
use crate::error::Error;
use crate::protocol::request::{
    self,
    Request,
    aborted,
    began,
    committed,
    ended,
    error,
    is_error,
    unconfirmed,
    with_ended,
};

pub struct Open {
    db: String,
    // as at `begin`, None if there was none
    handle: Option<Arc<Handle>>,
    tx: Transaction,
    ops: usize,
    bytes: usize,
    last: Instant,
}

impl Open {
    pub fn touch(&mut self) {
        self.last = Instant::now();
    }

    pub fn last(&self) -> Instant {
        self.last
    }
}

pub fn idle() -> Document {
    ended(&Error::limit("the transaction was idle for too long and was aborted"))
}

fn not_open() -> Document {
    error(&Error::bad_request("there is no transaction, send begin first"))
}

pub fn handle(
    databases: &Databases,
    limits: &Limits,
    slot: &mut Option<Open>,
    name: &str,
    request: Request,
    size: usize
) -> Document {
    if let Some(refusal) = slot.as_ref().and_then(|open| one_database(open, name)) {
        return refusal;
    }
    match request {
        Request::Begin => begin(databases, slot, name),
        Request::Commit => {
            match slot.take() {
                Some(open) => commit(databases, open),
                None => not_open(),
            }
        }
        Request::Abort => {
            match slot.take() {
                Some(_) => aborted(),
                None => not_open(),
            }
        }
        request => run(limits, slot, request, size),
    }
}

fn begin(databases: &Databases, slot: &mut Option<Open>, name: &str) -> Document {
    if slot.is_some() {
        return error(
            &Error::bad_request("a transaction is already open, commit or abort it first")
        );
    }
    if let Err(e) = databases::check_name(name) {
        return error(&e);
    }
    *slot = Some(Open {
        db: name.to_string(),
        handle: databases.get(name),
        tx: Transaction::new(name, databases.full_flag()),
        ops: 0,
        bytes: 0,
        last: Instant::now(),
    });
    began()
}

fn one_database(open: &Open, name: &str) -> Option<Document> {
    if open.db == name {
        return None;
    }
    Some(
        error(
            &Error::bad_request("a transaction is on one database, commit or abort it first")
        )
    )
}

fn run(limits: &Limits, slot: &mut Option<Open>, request: Request, size: usize) -> Document {
    let Some(open) = slot.as_mut() else {
        return not_open();
    };

    let write = request.is_write();
    if write {
        open.ops += 1;
        open.bytes += size;
        if open.ops > limits.max_txn_ops {
            *slot = None;
            return ended(&Error::limit("the transaction has too many operations"));
        }
        if open.bytes > limits.max_txn_bytes {
            *slot = None;
            return ended(&Error::limit("the transaction has too many bytes of writes"));
        }
    }

    let names: Vec<String> = request
        .collections()
        .into_iter()
        .map(|(collection, _)| collection.to_string())
        .collect();
    let empty;
    let source = match &open.handle {
        Some(handle) => &handle.db,
        None => {
            empty = Handle::empty();
            &empty.db
        }
    };
    for collection in &names {
        if let Err(e) = open.tx.load(source, collection, limits) {
            *slot = None;
            return ended(&e);
        }
    }

    let reply = if write {
        request::write_shared(open.tx.work(), request)
    } else {
        request::read(open.tx.work(), &request)
    };
    if write && is_error(&reply) {
        *slot = None;
        return with_ended(reply);
    }
    reply
}

fn commit(databases: &Databases, open: Open) -> Document {
    let Open { db, handle, tx, ops, .. } = open;
    let writes = !tx.work().written().is_empty();
    let target = match (handle, databases.get(&db)) {
        (Some(began), Some(now)) if Arc::ptr_eq(&began, &now) => now,
        (None, Some(now)) => now,
        (None, None) if !writes => {
            return committed(0);
        }
        (None, None) => {
            match databases.get_or_create(&db) {
                Ok(handle) => handle,
                Err(e) => {
                    return error(&e);
                }
            }
        }
        _ => {
            return error(&Error::conflict("the database was dropped since the transaction began"));
        }
    };

    if let Err(e) = tx.commit(&target.db) {
        return error(&e);
    }
    if let Some(position) = Database::take_position() {
        if let Some(durable) = &target.durable {
            if let Err(e) = durable.wait(position) {
                return unconfirmed(&e);
            }
        }
    }
    committed(ops)
}
