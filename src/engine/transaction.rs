use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{ Arc, RwLock };

use super::database::Database;
use crate::error::Error;
use crate::server::{ Limits, exclusive, shared };

// optimistic: works on copies of its collections, and a commit is refused if any changed since
pub struct Transaction {
    work: Database,
    seen: HashMap<String, u64>,
    // documents copied so far
    copied: usize,
}

impl Transaction {
    pub fn new(db: &str, full: Arc<AtomicBool>) -> Transaction {
        Transaction { work: Database::working(db, full), seen: HashMap::new(), copied: 0 }
    }

    pub fn work(&self) -> &Database {
        &self.work
    }

    pub fn load(
        &mut self,
        db: &RwLock<Database>,
        collection: &str,
        limits: &Limits
    ) -> Result<(), Error> {
        if self.seen.contains_key(collection) {
            return Ok(());
        }
        if self.seen.len() >= limits.max_txn_collections {
            return Err(
                Error::limit(
                    format!(
                        "a transaction can't use more than {} collections",
                        limits.max_txn_collections
                    )
                )
            );
        }
        let room = limits.max_txn_total_docs.saturating_sub(self.copied);
        let (version, copy) = shared(db)
            .snapshot(collection, limits.max_txn_docs.min(room))
            .map_err(|e| {
                if room < limits.max_txn_docs {
                    Error::limit(
                        format!(
                            "a transaction can't copy more than {} documents in all",
                            limits.max_txn_total_docs
                        )
                    )
                } else {
                    e
                }
            })?;
        self.copied += copy.len();
        self.work.put_collection(collection, copy);
        self.seen.insert(collection.to_string(), version);
        Ok(())
    }

    pub fn commit(mut self, db: &RwLock<Database>) -> Result<usize, Error> {
        for name in self.work.written() {
            if !shared(db).has_collection(&name) {
                exclusive(db).ensure_collection(&name);
            }
        }
        let guard = shared(db);
        let count = guard.commit_in(&mut self.work, &self.seen)?;
        let wanted = guard.wants_compaction();
        drop(guard);
        if wanted {
            exclusive(db).compact_if_wanted();
        }
        Ok(count)
    }
}

#[cfg(test)]
#[path = "transaction_tests.rs"]
mod tests;
