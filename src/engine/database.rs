use std::collections::HashMap;

use super::collection::Collection;

pub struct Database {
    collections: HashMap<String, Collection>,
}

impl Database {
    pub fn new() -> Self {
        Database { collections: HashMap::new() }
    }

    // Created on first use, like MongoDB.
    pub fn collection(&mut self, name: &str) -> &mut Collection {
        self.collections.entry(name.to_string()).or_insert_with(Collection::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::document::Document;

    #[test]
    fn collection_is_kept_between_calls() {
        let mut db = Database::new();
        let id = db.collection("users").insert(Document::new()).unwrap();
        assert!(db.collection("users").get(&id).is_some());
    }

    #[test]
    fn collections_are_separate() {
        let mut db = Database::new();
        let id = db.collection("users").insert(Document::new()).unwrap();
        assert!(db.collection("admins").get(&id).is_none());
    }
}
