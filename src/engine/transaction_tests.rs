use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{ Arc, RwLock };

use super::*;
use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::query::find::FindOptions;
use crate::server::Limits;
use crate::server::{ exclusive, shared };
use crate::storage::log::{ count_records, SyncPolicy };


fn temp_log(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("ferrite_tx_{}_{}.log", std::process::id(), name));
    let _ = fs::remove_file(&path);
    path
}

fn person(age: i64) -> Document {
    Document::from_pairs(vec![("age", Value::Int(age))])
}

fn named(name: &str) -> Document {
    Document::from_pairs(vec![("name", Value::String(name.to_string()))])
}

fn memory() -> RwLock<Database> {
    RwLock::new(Database::new())
}

fn on_disk(path: &PathBuf) -> RwLock<Database> {
    RwLock::new(Database::open(path, SyncPolicy::Always).unwrap())
}

fn begin(db: &RwLock<Database>, collections: &[&str]) -> Transaction {
    let mut tx = Transaction::new("test", shared(db).full_flag());
    for name in collections {
        tx.load(db, name, &Limits::default()).unwrap();
    }
    tx
}

// a write outside any transaction
fn put(db: &RwLock<Database>, collection: &str, doc: Document) -> ObjectId {
    exclusive(db).ensure_collection(collection);
    shared(db).insert_in(collection, doc).unwrap()
}

fn count(db: &RwLock<Database>, collection: &str) -> usize {
    shared(db).count(collection, &Document::new()).unwrap()
}

fn count_in(tx: &Transaction, collection: &str) -> usize {
    tx.work().count(collection, &Document::new()).unwrap()
}

fn is_conflict(result: &Result<usize, Error>) -> bool {
    matches!(result, Err(Error::Conflict(_)))
}

#[test]
fn a_commit_applies_every_write_and_gives_the_number_of_entries() {
    let db = memory();
    let old = put(&db, "users", person(1));
    let tx = begin(&db, &["users", "orders"]);

    tx.work().insert_in("users", person(2)).unwrap();
    tx.work().insert_in("orders", person(3)).unwrap();
    tx.work().delete_in("users", &old).unwrap();
    assert_eq!(count(&db, "users"), 1);
    assert_eq!(count(&db, "orders"), 0);

    assert_eq!(tx.commit(&db).unwrap(), 3);
    assert_eq!(count(&db, "users"), 1);
    assert_eq!(count(&db, "orders"), 1);
    assert!(shared(&db).get("users", &old).is_none());
}

#[test]
fn a_transaction_sees_its_own_writes_and_the_database_does_not() {
    let db = memory();
    put(&db, "users", person(1));
    let tx = begin(&db, &["users"]);

    let id = tx.work().insert_in("users", person(5)).unwrap();
    let all = Document::new();
    let bumped = Document::from_pairs(
        vec![("$set", Value::Document(person(9)))]
    );
    assert_eq!(tx.work().update_in("users", &all, &bumped, None).unwrap(), 2);
    assert_eq!(count_in(&tx, "users"), 2);
    assert!(tx.work().get("users", &id).is_some());

    assert_eq!(count(&db, "users"), 1);
    assert!(shared(&db).get("users", &id).is_none());
    let found = shared(&db).find("users", &all, &FindOptions::default()).unwrap();
    assert!(matches!(found[0].fields.get("age"), Some(Value::Int(1))));
}

#[test]
fn a_transaction_that_is_dropped_leaves_the_database_and_the_log_as_they_were() {
    let path = temp_log("dropped");
    let db = on_disk(&path);
    put(&db, "users", person(1));
    let before = fs::read(&path).unwrap();

    let tx = begin(&db, &["users", "fresh"]);
    tx.work().insert_in("users", person(2)).unwrap();
    tx.work().insert_in("fresh", person(3)).unwrap();
    drop(tx);

    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(count(&db, "users"), 1);
    assert!(!shared(&db).has_collection("fresh"));
    assert_eq!(shared(&db).log_len(), 1);
    drop(db);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_collection_that_changed_since_it_was_loaded_is_a_conflict_and_nothing_is_applied() {
    let path = temp_log("conflict");
    let db = on_disk(&path);
    put(&db, "users", person(1));
    put(&db, "orders", person(1));
    let tx = begin(&db, &["users", "orders"]);
    tx.work().insert_in("orders", person(2)).unwrap();

    put(&db, "users", person(7));
    let before = fs::read(&path).unwrap();
    let result = tx.commit(&db);

    assert!(is_conflict(&result), "{:?}", result);
    assert_eq!(count(&db, "orders"), 1);
    assert_eq!(fs::read(&path).unwrap(), before);
    drop(db);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_collection_that_was_only_read_still_counts_for_a_conflict() {
    let db = memory();
    let id = put(&db, "users", person(1));
    let tx = begin(&db, &["users", "orders"]);
    tx.work().insert_in("orders", person(2)).unwrap();

    let delete = Document::from_pairs(vec![("age", Value::Int(1))]);
    shared(&db).delete_many_in("users", &delete, None).unwrap();

    assert!(is_conflict(&tx.commit(&db)));
    assert!(!shared(&db).has_collection("orders") || count(&db, "orders") == 0);
    assert!(shared(&db).get("users", &id).is_none());
}

#[test]
fn a_change_to_a_collection_the_transaction_never_touched_is_no_conflict() {
    let db = memory();
    put(&db, "users", person(1));
    put(&db, "logs", person(1));
    let tx = begin(&db, &["users"]);
    tx.work().insert_in("users", person(2)).unwrap();

    put(&db, "logs", person(2));
    assert_eq!(tx.commit(&db).unwrap(), 1);
    assert_eq!(count(&db, "users"), 2);
}

#[test]
fn a_collection_that_was_missing_is_made_by_the_commit() {
    let db = memory();
    let tx = begin(&db, &["fresh"]);
    tx.work().insert_in("fresh", person(1)).unwrap();
    assert_eq!(tx.commit(&db).unwrap(), 1);
    assert_eq!(count(&db, "fresh"), 1);
}

#[test]
fn a_collection_replaced_whole_is_a_conflict_even_if_it_was_empty_when_loaded() {
    let db = memory();
    exclusive(&db).ensure_collection("users");
    let tx = begin(&db, &["users", "orders"]);
    tx.work().insert_in("orders", person(2)).unwrap();

    shared(&db).replace_all_in("users", vec![person(1)]).unwrap();

    assert!(is_conflict(&tx.commit(&db)));
}

#[test]
fn a_collection_dropped_and_made_again_is_a_conflict() {
    let db = memory();
    put(&db, "users", person(1));
    let tx = begin(&db, &["users"]);
    tx.work().insert_in("users", person(2)).unwrap();

    exclusive(&db).drop_collection("users").unwrap();
    put(&db, "users", person(1));
    assert!(is_conflict(&tx.commit(&db)));
    assert_eq!(count(&db, "users"), 1);
}

#[test]
fn a_collection_that_was_dropped_is_a_conflict_too() {
    let db = memory();
    put(&db, "users", person(1));
    let tx = begin(&db, &["users", "orders"]);
    tx.work().insert_in("orders", person(2)).unwrap();

    exclusive(&db).drop_collection("users").unwrap();
    assert!(is_conflict(&tx.commit(&db)));
}

#[test]
fn a_collection_that_came_back_from_the_log_is_not_mistaken_for_an_empty_one() {
    let path = temp_log("replayed");
    {
        let db = on_disk(&path);
        put(&db, "users", person(1));
    }
    let db = on_disk(&path);
    let tx = begin(&db, &["users"]);
    tx.work().insert_in("users", person(2)).unwrap();

    exclusive(&db).drop_collection("users").unwrap();
    exclusive(&db).ensure_collection("users");
    assert!(is_conflict(&tx.commit(&db)));
    drop(db);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_unique_index_is_kept_in_the_transaction_and_a_clash_at_commit_is_a_conflict() {
    let db = memory();
    exclusive(&db).ensure_collection("users");
    shared(&db).create_index_in("users", &[String::from("name")], true).unwrap();
    put(&db, "users", named("ann"));

    let tx = begin(&db, &["users"]);
    let clash = tx.work().insert_in("users", named("ann"));
    assert!(matches!(clash, Err(Error::DuplicateKey(_))), "{:?}", clash);
    assert_eq!(count_in(&tx, "users"), 1);
    tx.work().insert_in("users", named("bob")).unwrap();

    put(&db, "users", named("bob"));
    assert!(is_conflict(&tx.commit(&db)));
    assert_eq!(count(&db, "users"), 2);
    let again = shared(&db).insert_in("users", named("bob"));
    assert!(matches!(again, Err(Error::DuplicateKey(_))));
}

#[test]
fn indexes_of_the_collection_come_with_the_copy_and_are_used_after_commit() {
    let db = memory();
    exclusive(&db).ensure_collection("users");
    shared(&db).create_index_in("users", &[String::from("name")], true).unwrap();
    let tx = begin(&db, &["users"]);
    tx.work().insert_in("users", named("cy")).unwrap();
    tx.commit(&db).unwrap();

    assert_eq!(shared(&db).list_indexes("users"), vec![(vec![String::from("name")], true)]);
    let clash = shared(&db).insert_in("users", named("cy"));
    assert!(matches!(clash, Err(Error::DuplicateKey(_))));
}

#[test]
fn a_commit_is_one_group_in_the_log_and_replays_whole() {
    let path = temp_log("group");
    {
        let db = on_disk(&path);
        put(&db, "users", person(1));
        let tx = begin(&db, &["users", "orders"]);
        for age in 10..15 {
            tx.work().insert_in("users", person(age)).unwrap();
        }
        tx.work().insert_in("orders", person(1)).unwrap();
        assert_eq!(tx.commit(&db).unwrap(), 6);
        assert_eq!(shared(&db).log_len(), 7);
    }
    assert_eq!(count_records(&path), 7);

    let db = on_disk(&path);
    assert_eq!(count(&db, "users"), 6);
    assert_eq!(count(&db, "orders"), 1);
    drop(db);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_crash_at_any_byte_of_a_commit_leaves_all_of_it_or_none() {
    let path = temp_log("torn");
    let before;
    {
        let db = on_disk(&path);
        put(&db, "users", person(1));
        before = fs::metadata(&path).unwrap().len() as usize;
        let tx = begin(&db, &["users", "orders"]);
        for age in 10..14 {
            tx.work().insert_in("users", person(age)).unwrap();
        }
        let bump = Document::from_pairs(vec![("$set", Value::Document(person(0)))]);
        tx.work().update_in("users", &person(1), &bump, None).unwrap();
        tx.work().insert_in("orders", person(1)).unwrap();
        tx.commit(&db).unwrap();
    }
    let whole = fs::read(&path).unwrap();
    assert!(whole.len() > before);

    let torn = temp_log("torn_copy");
    for cut in before..=whole.len() {
        fs::write(&torn, &whole[..cut]).unwrap();
        let db = on_disk(&torn);
        let (users, orders) = (count(&db, "users"), count(&db, "orders"));
        let expected = if cut == whole.len() { (5, 1) } else { (1, 0) };
        assert_eq!((users, orders), expected, "cut at {} of {}", cut, whole.len());
    }
    fs::remove_file(&path).unwrap();
    fs::remove_file(&torn).unwrap();
}

#[test]
fn a_commit_that_changed_nothing_writes_nothing() {
    let path = temp_log("empty");
    let db = on_disk(&path);
    put(&db, "users", person(1));
    let before = fs::read(&path).unwrap();

    let tx = begin(&db, &["users"]);
    assert_eq!(count_in(&tx, "users"), 1);
    let none = Document::from_pairs(vec![("age", Value::Int(99))]);
    tx.work().delete_many_in("users", &none, None).unwrap();
    assert_eq!(tx.commit(&db).unwrap(), 0);
    assert_eq!(fs::read(&path).unwrap(), before);
    drop(db);
    fs::remove_file(&path).unwrap();
}

#[test]
fn a_full_server_refuses_a_commit_that_adds_but_not_one_that_only_deletes() {
    let db = memory();
    let id = put(&db, "users", person(1));
    let full = shared(&db).full_flag();

    let grows = begin(&db, &["users"]);
    grows.work().insert_in("users", person(2)).unwrap();
    let shrinks = begin(&db, &["users"]);
    shrinks.work().delete_in("users", &id).unwrap();

    full.store(true, Ordering::Relaxed);
    let refused = grows.commit(&db);
    assert!(matches!(refused, Err(Error::Limit(_))), "{:?}", refused);
    assert_eq!(count(&db, "users"), 1);
    assert_eq!(shrinks.commit(&db).unwrap(), 1);
    assert_eq!(count(&db, "users"), 0);

    let late = begin(&db, &["users"]);
    let refused = late.work().insert_in("users", person(3));
    assert!(matches!(refused, Err(Error::Limit(_))));
}

#[test]
fn a_collection_with_too_many_documents_is_not_copied() {
    let db = memory();
    for age in 0..5 {
        put(&db, "users", person(age));
    }
    let mut tx = Transaction::new("test", shared(&db).full_flag());
    let few = |max_txn_docs| Limits { max_txn_docs, ..Limits::default() };
    let refused = tx.load(&db, "users", &few(4));
    assert!(matches!(refused, Err(Error::Limit(_))), "{:?}", refused);
    tx.load(&db, "users", &few(5)).unwrap();
}

#[test]
fn loading_twice_keeps_the_copy_and_what_was_written_to_it() {
    let db = memory();
    put(&db, "users", person(1));
    let mut tx = begin(&db, &["users"]);
    tx.work().insert_in("users", person(2)).unwrap();
    tx.load(&db, "users", &Limits::default()).unwrap();
    assert_eq!(count_in(&tx, "users"), 2);
}

#[test]
fn a_database_that_was_dropped_cannot_be_committed_to() {
    let db = memory();
    put(&db, "users", person(1));
    let tx = begin(&db, &["users"]);
    tx.work().insert_in("users", person(2)).unwrap();
    exclusive(&db).close();
    assert!(tx.commit(&db).is_err());
}

#[test]
fn commits_that_lock_the_same_collections_from_two_threads_do_not_deadlock() {
    let db = Arc::new(memory());
    put(&db, "a", person(0));
    put(&db, "b", person(0));

    let workers: Vec<_> = (0..4)
        .map(|worker| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                let mut done = 0;
                while done < 50 {
                    let names = if worker % 2 == 0 { ["a", "b"] } else { ["b", "a"] };
                    let tx = begin(&db, &names);
                    tx.work().insert_in("a", person(worker)).unwrap();
                    tx.work().insert_in("b", person(worker)).unwrap();
                    if tx.commit(&db).is_ok() {
                        done += 1;
                    }
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(count(&db, "a"), 1 + 4 * 50);
    assert_eq!(count(&db, "b"), 1 + 4 * 50);
}
