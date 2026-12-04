use super::*;
use crate::document::json::to_json;

const INSERT_A: &str = r#"{"cmd":"insert","collection":"a","doc":{"n":1}}"#;
const COUNT_A: &str = r#"{"cmd":"count","collection":"a"}"#;

fn ok(reply: &str) {
    assert!(reply.contains(r#""ok":true"#), "{}", reply);
}

fn fails(reply: &str, code: &str) {
    assert!(reply.contains(r#""ok":false"#), "{}", reply);
    assert!(reply.contains(&format!(r#""code":"{}""#, code)), "{}", reply);
}

fn counted(client: &mut Client, collection: &str) -> i64 {
    let reply = client.ask(&format!(r#"{{"cmd":"count","collection":"{}"}}"#, collection));
    let Value::Document(reply) = from_json(&reply).unwrap() else { panic!("{}", reply) };
    match reply.fields.get("count") {
        Some(Value::Int(n)) => *n,
        _ => panic!("no count in {}", document_to_json(&reply)),
    }
}

fn id_of(reply: &str) -> String {
    let Value::Document(reply) = from_json(reply).unwrap() else { panic!("{}", reply) };
    let id = reply.fields.get("id");
    to_json(id.unwrap_or_else(|| panic!("no id in {}", document_to_json(&reply))))
}

fn asked(client: &mut Binary, pairs: Vec<(&str, Value)>) -> Document {
    client.ask(&request(pairs))
}

fn begun(addr: std::net::SocketAddr) -> Client {
    let mut client = Client::connect(addr);
    ok(&client.ask(r#"{"cmd":"begin"}"#));
    client
}

#[test]
fn a_commit_makes_every_write_visible_at_once_and_an_abort_none() {
    let addr = start();
    let mut tx = begun(addr);
    let mut other = Client::connect(addr);

    ok(&tx.ask(INSERT_A));
    ok(&tx.ask(r#"{"cmd":"insert","collection":"b","docs":[{"n":1},{"n":2}]}"#));
    assert_eq!(counted(&mut tx, "a"), 1);
    assert_eq!(counted(&mut tx, "b"), 2);
    assert_eq!(counted(&mut other, "a"), 0);
    assert_eq!(counted(&mut other, "b"), 0);

    let reply = tx.ask(r#"{"cmd":"commit"}"#);
    ok(&reply);
    assert!(reply.contains(r#""committed":true"#) && reply.contains(r#""ops":2"#), "{}", reply);
    assert_eq!(counted(&mut other, "a"), 1);
    assert_eq!(counted(&mut other, "b"), 2);

    let mut tx = begun(addr);
    ok(&tx.ask(INSERT_A));
    ok(&tx.ask(r#"{"cmd":"delete","collection":"b","filter":{}}"#));
    let reply = tx.ask(r#"{"cmd":"abort"}"#);
    ok(&reply);
    assert!(reply.contains(r#""aborted":true"#), "{}", reply);
    assert_eq!(counted(&mut tx, "a"), 1);
    assert_eq!(counted(&mut other, "b"), 2);
}

#[test]
fn reads_in_a_transaction_see_its_own_writes() {
    let addr = start();
    let mut setup = Client::connect(addr);
    ok(&setup.ask(r#"{"cmd":"insert","collection":"a","doc":{"n":1,"old":true}}"#));

    let mut tx = begun(addr);
    let made = tx.ask(r#"{"cmd":"insert","collection":"a","doc":{"n":2}}"#);
    let id = id_of(&made);
    let reply = tx.ask(&format!(r#"{{"cmd":"get","collection":"a","id":{}}}"#, id));
    assert!(reply.contains(r#""n":2"#), "{}", reply);

    let reply = tx.ask(
        r#"{"cmd":"update","collection":"a","filter":{"n":2},"update":{"$set":{"n":20}}}"#
    );
    assert!(reply.contains(r#""count":1"#), "{}", reply);
    let reply = tx.ask(r#"{"cmd":"find","collection":"a","filter":{"n":{"$gt":10}}}"#);
    assert!(reply.contains(r#""n":20"#), "{}", reply);

    let reply = tx.ask(r#"{"cmd":"delete","collection":"a","filter":{"old":true}}"#);
    assert!(reply.contains(r#""deleted":1"#), "{}", reply);
    assert_eq!(counted(&mut tx, "a"), 1);
    let reply = tx.ask(r#"{"cmd":"aggregate","collection":"a","pipeline":[{"$match":{"n":20}}]}"#);
    assert!(reply.contains(r#""n":20"#), "{}", reply);

    let reply = tx.ask(
        r#"{"cmd":"update","collection":"c","filter":{"k":1},"update":{"$set":{"v":1}},"upsert":true}"#
    );
    assert!(reply.contains("upserted"), "{}", reply);
    let reply = tx.ask(
        r#"{"cmd":"findOneAndUpdate","collection":"c","filter":{"k":1},"update":{"$inc":{"v":1}},"return":"after"}"#
    );
    assert!(reply.contains(r#""v":2"#), "{}", reply);
    let reply = tx.ask(
        r#"{"cmd":"replace","collection":"c","filter":{"k":1},"doc":{"k":1,"v":9}}"#
    );
    assert!(reply.contains(r#""count":1"#), "{}", reply);
    let reply = tx.ask(r#"{"cmd":"findOneAndDelete","collection":"a","filter":{"n":20}}"#);
    assert!(reply.contains(r#""n":20"#), "{}", reply);
    let reply = tx.ask(r#"{"cmd":"distinct","collection":"c","field":"v"}"#);
    assert!(reply.contains("9"), "{}", reply);

    assert_eq!(counted(&mut setup, "a"), 1);
    assert_eq!(counted(&mut setup, "c"), 0);
    ok(&tx.ask(r#"{"cmd":"commit"}"#));
    assert_eq!(counted(&mut setup, "a"), 0);
    assert_eq!(counted(&mut setup, "c"), 1);
}

#[test]
fn one_transaction_at_a_time_and_commit_or_abort_needs_one() {
    let addr = start();
    let mut client = Client::connect(addr);
    fails(&client.ask(r#"{"cmd":"commit"}"#), "bad_request");
    fails(&client.ask(r#"{"cmd":"abort"}"#), "bad_request");

    ok(&client.ask(r#"{"cmd":"begin"}"#));
    let reply = client.ask(r#"{"cmd":"begin"}"#);
    fails(&reply, "bad_request");
    assert!(reply.contains("already"), "{}", reply);
    ok(&client.ask(INSERT_A));
    ok(&client.ask(r#"{"cmd":"commit"}"#));
    fails(&client.ask(r#"{"cmd":"commit"}"#), "bad_request");

    ok(&client.ask(r#"{"cmd":"begin"}"#));
    ok(&client.ask(r#"{"cmd":"abort"}"#));
    assert_eq!(counted(&mut client, "a"), 1);
    ok(&client.ask(INSERT_A));
}

#[test]
fn a_write_by_someone_else_to_a_collection_in_use_is_a_conflict_and_ends_the_transaction() {
    let addr = start();
    let mut other = Client::connect(addr);
    ok(&other.ask(INSERT_A));

    let mut tx = begun(addr);
    assert_eq!(counted(&mut tx, "a"), 1);
    ok(&tx.ask(r#"{"cmd":"insert","collection":"b","doc":{"n":1}}"#));
    ok(&other.ask(INSERT_A));

    let reply = tx.ask(r#"{"cmd":"commit"}"#);
    fails(&reply, "conflict");
    assert_eq!(counted(&mut other, "b"), 0);
    fails(&tx.ask(r#"{"cmd":"commit"}"#), "bad_request");

    ok(&tx.ask(r#"{"cmd":"begin"}"#));
    assert_eq!(counted(&mut tx, "a"), 2);
    ok(&tx.ask(r#"{"cmd":"insert","collection":"b","doc":{"n":1}}"#));
    ok(&tx.ask(r#"{"cmd":"commit"}"#));
    assert_eq!(counted(&mut other, "b"), 1);
}

#[test]
fn two_transactions_that_use_different_collections_both_commit() {
    let addr = start();
    let mut first = begun(addr);
    let mut second = begun(addr);
    ok(&first.ask(INSERT_A));
    ok(&second.ask(r#"{"cmd":"insert","collection":"b","doc":{"n":1}}"#));
    ok(&first.ask(r#"{"cmd":"commit"}"#));
    ok(&second.ask(r#"{"cmd":"commit"}"#));

    let mut other = Client::connect(addr);
    assert_eq!(counted(&mut other, "a") + counted(&mut other, "b"), 2);
}

#[test]
fn what_a_transaction_can_not_do_is_refused_and_the_transaction_goes_on() {
    let addr = start();
    let mut tx = begun(addr);
    ok(&tx.ask(INSERT_A));

    let refused = [
        r#"{"cmd":"createIndex","collection":"a","field":"n"}"#,
        r#"{"cmd":"dropIndex","collection":"a","field":"n"}"#,
        r#"{"cmd":"drop","collection":"a"}"#,
        r#"{"cmd":"compact"}"#,
        r#"{"cmd":"dropDatabase"}"#,
        r#"{"cmd":"listCollections"}"#,
        r#"{"cmd":"listDatabases"}"#,
        r#"{"cmd":"use","db":"other"}"#,
        r#"{"cmd":"watch"}"#,
        r#"{"cmd":"users"}"#,
        r#"{"cmd":"createUser","user":"u","password":"a long enough password","role":"read"}"#,
        r#"{"cmd":"aggregate","collection":"a","pipeline":[{"$out":"x"}]}"#,
        r#"{"cmd":"aggregate","collection":"a","pipeline":[{"$merge":"x"}]}"#,
    ];
    for line in refused {
        let reply = tx.ask(line);
        fails(&reply, "bad_request");
        assert!(reply.contains("transaction"), "{} gave {}", line, reply);
        assert!(!reply.contains("aborted"), "{} gave {}", line, reply);
    }

    assert_eq!(counted(&mut tx, "a"), 1);
    ok(&tx.ask(r#"{"cmd":"commit"}"#));
    assert_eq!(counted(&mut tx, "a"), 1);
}

#[test]
fn a_transaction_belongs_to_one_database() {
    let addr = start();
    let mut tx = begun(addr);
    let reply = tx.ask(r#"{"db":"other","cmd":"insert","collection":"a","doc":{}}"#);
    fails(&reply, "bad_request");
    assert!(reply.contains("one database"), "{}", reply);
    fails(&tx.ask(r#"{"db":"other","cmd":"commit"}"#), "bad_request");
    ok(&tx.ask(INSERT_A));
    ok(&tx.ask(r#"{"cmd":"commit"}"#));

    let mut other = Client::connect(addr);
    assert_eq!(counted(&mut other, "a"), 1);
    let reply = other.ask(r#"{"db":"other","cmd":"count","collection":"a"}"#);
    assert!(reply.contains(r#""count":0"#), "{}", reply);
}

#[test]
fn a_write_that_fails_ends_the_transaction_and_a_read_that_fails_does_not() {
    let addr = start();
    let mut setup = Client::connect(addr);
    ok(&setup.ask(r#"{"cmd":"createIndex","collection":"u","field":"email","unique":true}"#));
    ok(&setup.ask(r#"{"cmd":"insert","collection":"u","doc":{"email":"a"}}"#));

    let mut tx = begun(addr);
    ok(&tx.ask(INSERT_A));
    fails(&tx.ask(r#"{"cmd":"find","collection":"a","filter":{"n":{"$bad":1}}}"#), "invalid");
    ok(&tx.ask(r#"{"cmd":"insert","collection":"a","doc":{"n":2}}"#));

    let reply = tx.ask(r#"{"cmd":"insert","collection":"u","doc":{"email":"a"}}"#);
    fails(&reply, "duplicate_key");
    assert!(reply.contains(r#""aborted":true"#), "{}", reply);
    fails(&tx.ask(r#"{"cmd":"commit"}"#), "bad_request");
    assert_eq!(counted(&mut setup, "a"), 0);
    assert_eq!(counted(&mut setup, "u"), 1);
}

#[test]
fn a_duplicate_made_by_someone_else_before_the_commit_aborts_it_whole() {
    let addr = start();
    let mut other = Client::connect(addr);
    ok(&other.ask(r#"{"cmd":"createIndex","collection":"u","field":"email","unique":true}"#));

    let mut tx = begun(addr);
    ok(&tx.ask(INSERT_A));
    ok(&tx.ask(r#"{"cmd":"insert","collection":"u","doc":{"email":"x"}}"#));
    ok(&other.ask(r#"{"cmd":"insert","collection":"u","doc":{"email":"x"}}"#));

    fails(&tx.ask(r#"{"cmd":"commit"}"#), "conflict");
    assert_eq!(counted(&mut other, "a"), 0);
    assert_eq!(counted(&mut other, "u"), 1);
}

#[test]
fn every_kind_of_lookup_in_a_transaction_sees_the_other_collection() {
    let addr = start();
    let mut setup = Client::connect(addr);
    ok(&setup.ask(INSERT_A));
    ok(&setup.ask(r#"{"cmd":"insert","collection":"b","doc":{"n":1,"tag":"seen"}}"#));
    let stages = [
        r#"{"$lookup":{"from":"b","let":{"v":"$n"},"pipeline":[{"$match":{"$expr":{"$eq":["$n","$$v"]}}}],"as":"x"}}"#,
        r#"{"$graphLookup":{"from":"b","startWith":"$n","connectFromField":"n","connectToField":"n","as":"x"}}"#,
        r#"{"$facet":{"x":[{"$lookup":{"from":"b","localField":"n","foreignField":"n","as":"y"}}]}}"#,
        r#"{"$lookup":{"from":"a","pipeline":[{"$lookup":{"from":"b","localField":"n","foreignField":"n","as":"y"}}],"as":"x"}}"#,
    ];
    let mut tx = begun(addr);
    for stage in stages {
        let line = format!(r#"{{"cmd":"aggregate","collection":"a","pipeline":[{}]}}"#, stage);
        let reply = tx.ask(&line);
        assert!(reply.contains(r#""tag":"seen""#), "{} gave {}", stage, reply);
    }
}

#[test]
fn a_transaction_has_a_limit_on_operations_and_on_bytes_and_ends_when_it_goes_over() {
    let limits = Limits { max_txn_ops: 3, max_txn_bytes: 400, ..Limits::default() };
    let addr = start_limited(limits);

    let mut tx = begun(addr);
    for _ in 0..3 {
        ok(&tx.ask(INSERT_A));
    }
    assert_eq!(counted(&mut tx, "a"), 3);
    let reply = tx.ask(INSERT_A);
    fails(&reply, "limit");
    assert!(reply.contains(r#""aborted":true"#), "{}", reply);
    fails(&tx.ask(r#"{"cmd":"commit"}"#), "bad_request");
    assert_eq!(counted(&mut tx, "a"), 0);

    let mut tx = begun(addr);
    let text = "x".repeat(500);
    let big = format!(r#"{{"cmd":"insert","collection":"a","doc":{{"text":"{}"}}}}"#, text);
    let reply = tx.ask(&big);
    fails(&reply, "limit");
    assert!(reply.contains("bytes"), "{}", reply);
    assert_eq!(counted(&mut tx, "a"), 0);
}

#[test]
fn reads_do_not_count_against_the_limit_on_operations() {
    let limits = Limits { max_txn_ops: 1, ..Limits::default() };
    let addr = start_limited(limits);
    let mut tx = begun(addr);
    for _ in 0..5 {
        assert_eq!(counted(&mut tx, "a"), 0);
    }
    ok(&tx.ask(INSERT_A));
    ok(&tx.ask(r#"{"cmd":"commit"}"#));
}

#[test]
fn a_collection_too_big_to_copy_is_a_limit_and_ends_the_transaction() {
    let limits = Limits { max_txn_docs: 2, ..Limits::default() };
    let addr = start_limited(limits);
    let mut setup = Client::connect(addr);
    for _ in 0..3 {
        ok(&setup.ask(INSERT_A));
    }
    let mut tx = begun(addr);
    let reply = tx.ask(COUNT_A);
    fails(&reply, "limit");
    assert!(reply.contains(r#""aborted":true"#), "{}", reply);
    ok(&tx.ask(COUNT_A));
}

#[test]
fn the_copies_of_all_the_collections_of_a_transaction_have_a_limit_together() {
    let limits = Limits { max_txn_total_docs: 3, ..Limits::default() };
    let addr = start_limited(limits);
    let mut setup = Client::connect(addr);
    for collection in ["a", "b"] {
        for _ in 0..2 {
            let line = format!(r#"{{"cmd":"insert","collection":"{}","doc":{{"n":1}}}}"#, collection);
            ok(&setup.ask(&line));
        }
    }
    let mut tx = begun(addr);
    assert_eq!(counted(&mut tx, "a"), 2);
    let reply = tx.ask(r#"{"cmd":"count","collection":"b"}"#);
    fails(&reply, "limit");
    assert!(reply.contains("in all") && reply.contains(r#""aborted":true"#), "{}", reply);
    assert_eq!(counted(&mut tx, "b"), 2);
}

#[test]
fn a_transaction_can_only_use_so_many_collections() {
    let limits = Limits { max_txn_collections: 2, ..Limits::default() };
    let addr = start_limited(limits);
    let mut tx = begun(addr);
    assert_eq!(counted(&mut tx, "a"), 0);
    assert_eq!(counted(&mut tx, "b"), 0);
    assert_eq!(counted(&mut tx, "a"), 0);
    let reply = tx.ask(r#"{"cmd":"count","collection":"c"}"#);
    fails(&reply, "limit");
    assert!(reply.contains("collections") && reply.contains(r#""aborted":true"#), "{}", reply);
    assert_eq!(counted(&mut tx, "c"), 0);
}

#[test]
fn a_transaction_that_sits_idle_is_aborted_and_the_connection_told() {
    let limits = Limits { txn_idle: Duration::from_millis(300), ..Limits::default() };
    let addr = start_limited(limits);
    let mut tx = begun(addr);
    ok(&tx.ask(INSERT_A));

    thread::sleep(Duration::from_millis(700));
    let mut reply = String::new();
    tx.reader.read_line(&mut reply).unwrap();
    fails(&reply, "limit");
    assert!(reply.contains("idle"), "{}", reply);
    let mut rest = String::new();
    assert_eq!(tx.reader.read_line(&mut rest).unwrap(), 0);

    let mut other = Client::connect(addr);
    assert_eq!(counted(&mut other, "a"), 0);
}

#[test]
fn a_transaction_that_keeps_working_is_not_idle() {
    let limits = Limits { txn_idle: Duration::from_millis(600), ..Limits::default() };
    let addr = start_limited(limits);
    let mut tx = begun(addr);
    for _ in 0..4 {
        thread::sleep(Duration::from_millis(250));
        ok(&tx.ask(INSERT_A));
    }
    ok(&tx.ask(r#"{"cmd":"commit"}"#));
}

#[test]
fn a_connection_that_goes_away_aborts_its_transaction_and_holds_nothing() {
    let addr = start();
    let mut other = Client::connect(addr);
    {
        let mut tx = begun(addr);
        ok(&tx.ask(INSERT_A));
        ok(&tx.ask(r#"{"cmd":"insert","collection":"b","doc":{"n":1}}"#));
    }
    thread::sleep(Duration::from_millis(200));

    ok(&other.ask(INSERT_A));
    assert_eq!(counted(&mut other, "a"), 1);
    assert_eq!(counted(&mut other, "b"), 0);
    ok(&other.ask(r#"{"cmd":"createIndex","collection":"a","field":"n"}"#));
}

#[test]
fn an_open_transaction_does_not_hold_up_anyone_else() {
    let addr = start();
    let mut tx = begun(addr);
    ok(&tx.ask(INSERT_A));
    let mut other = Client::connect(addr);
    ok(&other.ask(INSERT_A));
    ok(&other.ask(r#"{"cmd":"createIndex","collection":"a","field":"n"}"#));
    ok(&other.ask(r#"{"cmd":"drop","collection":"a"}"#));
}

#[test]
fn each_operation_is_checked_against_the_role_as_usual() {
    let store = grant_store(
        &[
            ("boss", vec![Grant::all(Role::Admin)]),
            ("reader", grants(&[(DB, Role::Read)])),
            ("writer", grants(&[(DB, Role::ReadWrite)])),
            ("scoped", vec![scoped(DB, "a", Role::ReadWrite)]),
        ]
    );
    let addr = start_with_store(store, None);

    let mut reader = logged_in(addr, "reader");
    ok(&reader.ask(r#"{"cmd":"begin"}"#));
    assert_eq!(counted(&mut reader, "a"), 0);
    let reply = reader.ask(INSERT_A);
    fails(&reply, "unauthorized");
    assert!(!reply.contains("aborted"), "{}", reply);
    assert_eq!(counted(&mut reader, "a"), 0);
    ok(&reader.ask(r#"{"cmd":"commit"}"#));

    let mut writer = logged_in(addr, "writer");
    ok(&writer.ask(r#"{"cmd":"begin"}"#));
    ok(&writer.ask(INSERT_A));
    fails(&writer.ask(r#"{"cmd":"users"}"#), "bad_request");
    ok(&writer.ask(r#"{"cmd":"commit"}"#));
    assert_eq!(counted(&mut writer, "a"), 1);

    let mut scoped = logged_in(addr, "scoped");
    ok(&scoped.ask(r#"{"cmd":"begin"}"#));
    ok(&scoped.ask(INSERT_A));
    fails(&scoped.ask(r#"{"cmd":"insert","collection":"b","doc":{}}"#), "unauthorized");
    fails(&scoped.ask(r#"{"cmd":"count","collection":"b"}"#), "unauthorized");
    ok(&scoped.ask(r#"{"cmd":"commit"}"#));
    assert_eq!(counted(&mut scoped, "a"), 2);
}

#[test]
fn changes_are_published_when_the_transaction_commits_and_in_the_order_it_made_them() {
    let addr = start();
    let mut seed = Client::connect(addr);
    ok(&seed.ask(r#"{"cmd":"insert","collection":"seed","doc":{}}"#));
    ok(&seed.ask(r#"{"cmd":"insert","collection":"a","doc":{"n":0}}"#));

    let mut watcher = Client::connect(addr);
    ok(&watcher.ask(r#"{"cmd":"watch"}"#));
    let mut tx = begun(addr);
    ok(&tx.ask(r#"{"cmd":"insert","collection":"a","doc":{"n":1}}"#));
    ok(&tx.ask(r#"{"cmd":"insert","collection":"b","doc":{"n":2}}"#));
    ok(&tx.ask(
        r#"{"cmd":"update","collection":"a","filter":{"n":1},"update":{"$set":{"n":10}}}"#
    ));
    ok(&tx.ask(r#"{"cmd":"delete","collection":"a","filter":{"n":0}}"#));

    watcher.stream.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    let mut line = String::new();
    assert!(watcher.reader.read_line(&mut line).is_err(), "an event before the commit: {}", line);

    ok(&tx.ask(r#"{"cmd":"commit"}"#));
    watcher.stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut seen = Vec::new();
    for _ in 0..4 {
        let mut line = String::new();
        watcher.reader.read_line(&mut line).unwrap();
        let Value::Document(event) = from_json(&line).unwrap() else { panic!("{}", line) };
        let op = event.text_field("op").unwrap();
        let coll = event.text_field("coll").unwrap();
        let n = match event.fields.get("doc") {
            Some(Value::Document(doc)) => match doc.fields.get("n") {
                Some(Value::Int(n)) => *n,
                _ => -1,
            },
            _ => -1,
        };
        seen.push(format!("{}:{}:{}", op, coll, n));
    }
    assert_eq!(seen, ["insert:a:1", "insert:b:2", "update:a:10", "delete:a:-1"]);

    ok(&seed.ask(r#"{"cmd":"insert","collection":"c","doc":{}}"#));
    let mut line = String::new();
    watcher.reader.read_line(&mut line).unwrap();
    assert!(line.contains(r#""coll":"c""#), "{}", line);
}

#[test]
fn an_aborted_or_conflicting_transaction_publishes_nothing() {
    let addr = start();
    let mut seed = Client::connect(addr);
    ok(&seed.ask(INSERT_A));
    let mut watcher = Client::connect(addr);
    ok(&watcher.ask(r#"{"cmd":"watch"}"#));

    let mut tx = begun(addr);
    ok(&tx.ask(INSERT_A));
    ok(&tx.ask(r#"{"cmd":"abort"}"#));

    let mut tx = begun(addr);
    assert_eq!(counted(&mut tx, "a"), 1);
    ok(&tx.ask(r#"{"cmd":"insert","collection":"b","doc":{}}"#));
    ok(&seed.ask(INSERT_A));
    fails(&tx.ask(r#"{"cmd":"commit"}"#), "conflict");

    watcher.stream.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    let mut line = String::new();
    watcher.reader.read_line(&mut line).unwrap();
    assert!(line.contains(r#""coll":"a""#), "the plain insert came first: {}", line);
    let mut line = String::new();
    assert!(watcher.reader.read_line(&mut line).is_err(), "{}", line);
}

#[test]
fn a_transaction_works_over_the_binary_wire() {
    let addr = start();
    let mut bin = Binary::connect(addr);
    let reply = asked(&mut bin, vec![("cmd", text("begin"))]);
    assert!(succeeded(&reply));
    let doc = Document::from_pairs(vec![("n", Value::Int(7))]);
    let reply = asked(
        &mut bin,
        vec![("cmd", text("insert")), ("collection", text("a")), ("doc", Value::Document(doc))]
    );
    assert!(succeeded(&reply));

    let mut other = Client::connect(addr);
    assert_eq!(counted(&mut other, "a"), 0);
    let reply = asked(&mut bin, vec![("cmd", text("count")), ("collection", text("a"))]);
    assert!(matches!(reply.fields.get("count"), Some(Value::Int(1))));

    let reply = asked(&mut bin, vec![("cmd", text("commit"))]);
    assert!(succeeded(&reply));
    assert!(matches!(reply.fields.get("ops"), Some(Value::Int(1))));
    assert_eq!(counted(&mut other, "a"), 1);

    asked(&mut bin, vec![("cmd", text("begin"))]);
    asked(
        &mut bin,
        vec![
            ("cmd", text("delete")),
            ("collection", text("a")),
            ("filter", Value::Document(Document::new()))
        ]
    );
    let reply = asked(&mut bin, vec![("cmd", text("abort"))]);
    assert!(succeeded(&reply));
    assert_eq!(counted(&mut other, "a"), 1);
}

#[test]
fn a_commit_is_in_the_log_when_the_reply_comes() {
    use crate::storage::log::SyncPolicy;

    let dir = temp_dir("tx_disk");
    let path = dir.join("test.log");
    let addr = start_with(Databases::open(&dir, SyncPolicy::Group).unwrap());
    let mut setup = Client::connect(addr);
    ok(&setup.ask(INSERT_A));
    let mut tx = begun(addr);
    for n in 0..20 {
        ok(&tx.ask(&format!(r#"{{"cmd":"insert","collection":"a","doc":{{"n":{}}}}}"#, n)));
    }
    assert_eq!(crate::storage::log::count_records(&path), 1);
    let size = std::fs::metadata(&path).unwrap().len();
    ok(&tx.ask(r#"{"cmd":"commit"}"#));
    assert_eq!(crate::storage::log::count_records(&path), 21);
    assert!(std::fs::metadata(&path).unwrap().len() > size);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_full_server_refuses_what_a_transaction_adds() {
    let databases = Databases::memory();
    let full = databases.full_flag();
    let addr = start_with(databases);
    let mut setup = Client::connect(addr);
    ok(&setup.ask(INSERT_A));

    let mut tx = begun(addr);
    ok(&tx.ask(r#"{"cmd":"delete","collection":"a","filter":{}}"#));
    ok(&tx.ask(r#"{"cmd":"abort"}"#));

    let mut grows = begun(addr);
    ok(&grows.ask(INSERT_A));
    let mut shrinks = begun(addr);
    ok(&shrinks.ask(r#"{"cmd":"delete","collection":"a","filter":{}}"#));

    full.store(true, std::sync::atomic::Ordering::Relaxed);
    fails(&grows.ask(INSERT_A), "limit");
    let mut again = begun(addr);
    fails(&again.ask(INSERT_A), "limit");
    ok(&shrinks.ask(r#"{"cmd":"commit"}"#));
    assert_eq!(counted(&mut setup, "a"), 0);
}

#[test]
fn a_database_that_does_not_exist_is_made_by_a_commit_that_writes_and_not_by_one_that_reads() {
    let databases = Arc::new(Databases::memory());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let served = Arc::clone(&databases);
    thread::spawn(move || {
        serve_with(listener, served, UserStore::new(), Limits::default(), None, None)
    });

    let mut client = Client::connect(addr);
    ok(&client.ask(r#"{"cmd":"begin"}"#));
    assert_eq!(counted(&mut client, "a"), 0);
    ok(&client.ask(r#"{"cmd":"commit"}"#));
    assert!(databases.get(DB).is_none());

    ok(&client.ask(r#"{"cmd":"begin"}"#));
    ok(&client.ask(INSERT_A));
    ok(&client.ask(r#"{"cmd":"commit"}"#));
    assert!(databases.get(DB).is_some());
    assert_eq!(counted(&mut client, "a"), 1);
}

#[test]
fn a_database_that_is_dropped_under_a_transaction_is_a_conflict() {
    let addr = start();
    let mut other = Client::connect(addr);
    ok(&other.ask(INSERT_A));

    let mut tx = begun(addr);
    assert_eq!(counted(&mut tx, "a"), 1);
    ok(&tx.ask(r#"{"cmd":"insert","collection":"b","doc":{}}"#));
    ok(&other.ask(r#"{"cmd":"dropDatabase"}"#));
    ok(&other.ask(INSERT_A));

    fails(&tx.ask(r#"{"cmd":"commit"}"#), "conflict");
    assert_eq!(counted(&mut other, "b"), 0);
}
