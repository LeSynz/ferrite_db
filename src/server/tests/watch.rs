use super::*;
use crate::document::json::to_json;

const INSERT_N: &str = r#"{"cmd":"insert","collection":"n","doc":{"a":1}}"#;

// a watch needs the database to be there, which a write makes
fn seeded() -> std::net::SocketAddr {
    let addr = start();
    let reply = Client::connect(addr).ask(r#"{"cmd":"insert","collection":"seed","doc":{}}"#);
    assert!(reply.contains(r#""ok":true"#));
    addr
}

fn send(client: &mut Client, line: &str) {
    client.stream.write_all(format!("{}\n", with_db(line)).as_bytes()).unwrap();
}

fn line(client: &mut Client) -> String {
    client.stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut line = String::new();
    client.reader.read_line(&mut line).unwrap();
    line
}

// true if nothing arrives in a short while
fn quiet(client: &mut Client) -> bool {
    client.stream.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    let mut line = String::new();
    client.reader.read_line(&mut line).is_err()
}

fn parsed(line: &str) -> Document {
    let Value::Document(doc) = from_json(line).unwrap() else { panic!("{}", line) };
    doc
}

fn word(doc: &Document, name: &str) -> String {
    doc.text_field(name).unwrap_or_else(|_| panic!("no {} in {:?}", name, document_to_json(doc)))
}

fn watching(addr: std::net::SocketAddr, request: &str) -> (Client, Document) {
    let mut client = Client::connect(addr);
    send(&mut client, request);
    let ack = line(&mut client);
    assert!(ack.contains(r#""ok":true"#) && ack.contains(r#""watching":true"#), "{}", ack);
    (client, parsed(&ack))
}

fn event(client: &mut Client) -> Document {
    let doc = parsed(&line(client));
    assert!(doc.fields.get("ok").is_none(), "{}", document_to_json(&doc));
    doc
}

fn inner<'a>(doc: &'a Document, name: &str) -> &'a Document {
    match doc.fields.get(name) {
        Some(Value::Document(inner)) => inner,
        _ => panic!("no {} in {}", name, document_to_json(doc)),
    }
}

#[test]
fn a_watcher_gets_an_event_for_each_change_in_its_collection() {
    let addr = seeded();
    let (mut watcher, ack) = watching(addr, r#"{"cmd":"watch","collection":"n"}"#);
    assert!(ack.text_field("token").is_ok());

    let mut writer = Client::connect(addr);
    let made = parsed(&writer.ask(INSERT_N));
    writer.ask(r#"{"cmd":"insert","collection":"other","doc":{"a":2}}"#);
    writer.ask(r#"{"cmd":"update","collection":"n","filter":{"a":1},"update":{"$set":{"a":5}}}"#);
    let id = made.fields.get("id").unwrap().clone();
    let delete = format!(r#"{{"cmd":"delete","collection":"n","id":{}}}"#, to_json(&id));
    writer.ask(&delete);

    let first = event(&mut watcher);
    assert_eq!(word(&first, "op"), "insert");
    assert_eq!(word(&first, "db"), DB);
    assert_eq!(word(&first, "coll"), "n");
    assert!(first.fields.get("id") == Some(&id));
    assert!(inner(&first, "doc").fields.get("a") == Some(&Value::Int(1)));

    let second = event(&mut watcher);
    assert_eq!(word(&second, "op"), "update");
    assert!(inner(&second, "doc").fields.get("a") == Some(&Value::Int(5)));
    assert!(second.fields.get("id") == Some(&id));

    let third = event(&mut watcher);
    assert_eq!(word(&third, "op"), "delete");
    assert!(third.fields.get("id") == Some(&id));
    assert!(third.fields.get("doc").is_none());

    let tokens = [&first, &second, &third].map(|doc| word(doc, "token"));
    assert!(tokens[0] != tokens[1] && tokens[1] != tokens[2]);
    assert!(quiet(&mut watcher));
}

#[test]
fn a_watch_on_the_database_sees_every_collection() {
    let addr = seeded();
    let (mut watcher, _) = watching(addr, r#"{"cmd":"watch"}"#);
    let mut writer = Client::connect(addr);
    writer.ask(r#"{"cmd":"insert","collection":"a","doc":{"x":1}}"#);
    writer.ask(r#"{"cmd":"insert","collection":"b","doc":{"x":2}}"#);
    writer.ask(r#"{"cmd":"createIndex","collection":"b","field":"x"}"#);
    writer.ask(r#"{"cmd":"drop","collection":"a"}"#);

    let seen: Vec<String> = (0..4)
        .map(|_| {
            let doc = event(&mut watcher);
            format!("{}:{}", word(&doc, "op"), word(&doc, "coll"))
        })
        .collect();
    assert_eq!(seen, ["insert:a", "insert:b", "createIndex:b", "drop:a"]);
}

#[test]
fn match_stages_choose_which_events_are_sent() {
    let addr = seeded();
    let request =
        r#"{"cmd":"watch","pipeline":[{"$match":{"op":"insert"}},{"$match":{"doc.kind":"x"}}]}"#;
    let (mut watcher, _) = watching(addr, request);
    let mut writer = Client::connect(addr);
    writer.ask(r#"{"cmd":"insert","collection":"n","doc":{"kind":"y","n":1}}"#);
    writer.ask(r#"{"cmd":"insert","collection":"n","doc":{"kind":"x","n":2}}"#);
    writer.ask(r#"{"cmd":"update","collection":"n","filter":{"n":2},"update":{"$set":{"n":3}}}"#);
    writer.ask(r#"{"cmd":"insert","collection":"n","doc":{"kind":"x","n":4}}"#);

    let first = event(&mut watcher);
    assert!(inner(&first, "doc").fields.get("n") == Some(&Value::Int(2)));
    let second = event(&mut watcher);
    assert!(inner(&second, "doc").fields.get("n") == Some(&Value::Int(4)));
    assert!(quiet(&mut watcher));
}

#[test]
fn a_watch_resumes_after_a_token_and_a_bad_token_is_an_error_that_keeps_the_connection() {
    let addr = seeded();
    let (mut first, _) = watching(addr, r#"{"cmd":"watch"}"#);
    let mut writer = Client::connect(addr);
    for n in 1..=3 {
        let insert = format!(r#"{{"cmd":"insert","collection":"n","doc":{{"n":{}}}}}"#, n);
        writer.ask(&insert);
    }
    let seen: Vec<Document> = (0..3).map(|_| event(&mut first)).collect();

    let resume = format!(
        r#"{{"cmd":"watch","resumeAfter":"{}"}}"#,
        word(&seen[0], "token")
    );
    let (mut second, _) = watching(addr, &resume);
    for expected in &seen[1..] {
        let again = event(&mut second);
        assert_eq!(word(&again, "token"), word(expected, "token"));
        assert!(again.fields.get("id") == expected.fields.get("id"));
    }
    assert!(quiet(&mut second));

    let mut client = Client::connect(addr);
    for (token, code, said) in [
        ("nonsense", "bad_request", "token"),
        ("1.1", "invalid", "restart"),
        ("1.99999999", "invalid", "restart"),
    ] {
        let reply = client.ask(&format!(r#"{{"cmd":"watch","resumeAfter":"{}"}}"#, token));
        assert!(reply.contains(&format!(r#""code":"{}""#, code)), "{}", reply);
        assert!(reply.contains(said), "{}", reply);
    }
    assert!(client.ask(r#"{"cmd":"count","collection":"n"}"#).contains(r#""count":3"#));
}

#[test]
fn a_watch_on_a_database_that_is_not_there_is_refused() {
    let mut client = Client::connect(start());
    let reply = client.ask(r#"{"cmd":"watch","db":"nowhere"}"#);
    assert!(reply.contains(r#""code":"invalid""#), "{}", reply);
    assert!(reply.contains("no such database"), "{}", reply);
    assert!(client.ask(r#"{"cmd":"count","collection":"n","db":"nowhere"}"#).contains("ok\":true"));
}

#[test]
fn a_watch_connection_takes_no_more_requests() {
    let addr = seeded();
    let (mut watcher, _) = watching(addr, r#"{"cmd":"watch"}"#);
    send(&mut watcher, r#"{"cmd":"count","collection":"n"}"#);
    let reply = line(&mut watcher);
    assert!(reply.contains(r#""code":"bad_request""#) && reply.contains("watch"), "{}", reply);
    assert_eq!(line(&mut watcher), "");
}

#[test]
fn a_watch_takes_a_connection_and_gives_it_back_when_the_client_closes() {
    let addr = start_limited(Limits { max_connections: 2, ..Limits::default() });
    let mut writer = Client::connect(addr);
    assert!(writer.ask(INSERT_N).contains(r#""ok":true"#));
    let (watcher, _) = watching(addr, r#"{"cmd":"watch"}"#);

    let mut third = Client::connect(addr);
    assert!(third.ask(INSERT_N).contains("too many connections"));

    drop(watcher);
    assert!(
        eventually(|| Client::connect(addr).ask(INSERT_N).contains(r#""ok":true"#)),
        "the slot did not come back"
    );
}

#[test]
fn a_watcher_needs_read_on_what_it_watches() {
    let store = grant_store(
        &[
            ("boss", grants(&[("*", Role::Admin)])),
            ("viewer", grants(&[("*", Role::Read)])),
            ("shopper", grants(&[("shop", Role::ReadWrite)])),
            ("orders", vec![scoped("shop", "orders", Role::Read)]),
        ]
    );
    let addr = start_with_store(store, Some(TOKEN));
    let mut boss = logged_in(addr, "boss");
    for db in ["shop", "other"] {
        assert!(worked(&boss.ask(&on(db, PUT))));
    }
    let watch = |db: &str, collection: Option<&str>| {
        match collection {
            Some(collection) => {
                format!(r#"{{"cmd":"watch","db":"{}","collection":"{}"}}"#, db, collection)
            }
            None => format!(r#"{{"cmd":"watch","db":"{}"}}"#, db),
        }
    };

    let mut viewer = logged_in(addr, "viewer");
    assert!(viewer.ask(&watch("other", None)).contains(r#""watching":true"#));
    let mut shopper = logged_in(addr, "shopper");
    assert!(refused(&shopper.ask(&watch("other", None))));
    assert!(refused(&shopper.ask(&watch("other", Some("u")))));
    assert!(shopper.ask(&watch("shop", Some("u"))).contains(r#""watching":true"#));

    let mut orders = logged_in(addr, "orders");
    assert!(refused(&orders.ask(&watch("shop", None))));
    assert!(refused(&orders.ask(&watch("shop", Some("u")))));
    assert!(orders.ask(&watch("shop", Some("orders"))).contains(r#""watching":true"#));
}

#[test]
fn a_watch_ends_when_its_user_is_dropped() {
    let addr = start_with_users(
        Some(TOKEN),
        &[("boss", "boss password", Role::Admin), ("zed", "zed password", Role::Read)]
    );
    let mut boss = Client::connect(addr);
    assert!(login_as(&mut boss, "boss", "boss password"));
    assert!(boss.ask(INSERT).contains(r#""ok":true"#));
    let mut zed = Client::connect(addr);
    assert!(login_as(&mut zed, "zed", "zed password"));
    send(&mut zed, r#"{"cmd":"watch"}"#);
    assert!(line(&mut zed).contains(r#""watching":true"#));

    assert!(boss.ask(r#"{"cmd":"dropUser","user":"zed"}"#).contains(r#""dropped":true"#));
    let reply = line(&mut zed);
    assert!(reply.contains("log in again"), "{}", reply);
    assert_eq!(line(&mut zed), "");
}

#[test]
fn dropping_the_database_ends_the_watch_after_its_last_event() {
    let addr = start();
    let mut writer = Client::connect(addr);
    assert!(writer.ask(INSERT_N).contains(r#""ok":true"#));
    let (mut watcher, _) = watching(addr, r#"{"cmd":"watch"}"#);
    assert!(writer.ask(r#"{"cmd":"dropDatabase"}"#).contains(r#""ok":true"#));

    assert_eq!(word(&event(&mut watcher), "op"), "dropDatabase");
    let end = line(&mut watcher);
    assert!(end.contains(r#""ok":false"#) && end.contains("dropped"), "{}", end);
    assert_eq!(line(&mut watcher), "");
}

#[test]
fn a_watcher_that_does_not_read_never_holds_up_a_writer_and_is_closed_with_an_error() {
    let addr = seeded();
    let (mut stuck, _) = watching(addr, r#"{"cmd":"watch"}"#);
    let mut writer = Client::connect(addr);

    let filler = "x".repeat(1000);
    let batch = format!(
        r#"{{"cmd":"insert","collection":"big","docs":[{}]}}"#,
        vec![format!(r#"{{"pad":"{}"}}"#, filler); 1000].join(",")
    );
    let started = Instant::now();
    for _ in 0..40 {
        assert!(writer.ask(&batch).contains(r#""ok":true"#));
    }
    assert!(started.elapsed() < Duration::from_secs(60), "the writer was held up");

    let mut events = 0;
    let end = loop {
        let text = line(&mut stuck);
        if text.contains(r#""ok":false"#) {
            break text;
        }
        events += 1;
    };
    assert!(end.contains(r#""code":"limit""#) && end.contains("behind"), "{}", end);
    assert!(events < 40_000, "{} events", events);
    assert_eq!(line(&mut stuck), "");
    assert!(writer.ask(INSERT_N).contains(r#""ok":true"#));
}

#[test]
fn the_binary_wire_watches_too() {
    let addr = seeded();
    let mut watcher = Binary::connect(addr);
    let ack = watcher.ask(
        &request(vec![("cmd", text("watch")), ("collection", text("c"))])
    );
    assert!(succeeded(&ack) && ack.fields.get("watching") == Some(&Value::Bool(true)));

    let mut writer = Client::connect(addr);
    writer.ask(r#"{"cmd":"insert","collection":"c","doc":{"a":7}}"#);
    writer.ask(r#"{"cmd":"insert","collection":"d","doc":{"a":8}}"#);

    let event = watcher.receive().expect("an event");
    assert!(event.fields.get("ok").is_none());
    assert_eq!(word(&event, "op"), "insert");
    assert_eq!(word(&event, "coll"), "c");
    assert!(matches!(event.fields.get("id"), Some(Value::ObjectId(_))));
    assert!(inner(&event, "doc").fields.get("a") == Some(&Value::Int(7)));
    assert!(event.fields.get("token").is_some());
}

#[test]
fn a_watch_works_over_tls_and_notices_the_client_leaving() {
    let id = identity(&["localhost"]);
    let limits = Limits { max_connections: 2, ..Limits::default() };
    let addr = start_tls(server_config(&id), limits, None);
    let config = client_config(Some(&id));

    let mut writer = TlsClient::connect(addr, &config);
    assert!(writer.ask(INSERT_N).contains(r#""ok":true"#));
    let mut watcher = TlsClient::connect(addr, &config);
    let ack = watcher.ask(r#"{"cmd":"watch","collection":"n"}"#);
    assert!(ack.contains(r#""watching":true"#), "{}", ack);

    // the server looks at the socket while it waits, which must not hurt the stream
    for _ in 0..3 {
        thread::sleep(Duration::from_millis(250));
        assert!(writer.ask(INSERT_N).contains(r#""ok":true"#));
        let mut event = String::new();
        watcher.reader.read_line(&mut event).unwrap();
        assert!(event.contains(r#""op":"insert""#) && event.contains(r#""coll":"n""#), "{}", event);
    }

    drop(watcher);
    assert!(
        eventually(|| TlsClient::connect(addr, &config).ask(INSERT_N).contains(r#""ok":true"#)),
        "the slot did not come back"
    );
}

#[test]
fn a_filter_that_does_not_compile_is_an_error_reply_and_not_a_watch() {
    let databases = Databases::memory();
    databases.get_or_create(DB).unwrap();
    let request = Request::Watch {
        collection: None,
        filter: Document::from_pairs(vec![("$bogus", Value::Int(1))]),
        resume: None,
    };
    let mut following = None;
    let reply = changes::begin(&databases, DB, request, &mut following);
    assert!(reply.fields.get("watching").is_none(), "{}", document_to_json(&reply));
    assert_eq!(word(&reply, "code"), "invalid");
    assert!(following.is_none());
}
