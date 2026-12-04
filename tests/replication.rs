use std::fs::{ self, OpenOptions };
use std::io::{ BufRead, BufReader, Write };
use std::net::{ TcpListener, TcpStream };
use std::path::{ Path, PathBuf };
use std::process::{ Child, Command, Stdio };
use std::thread;
use std::time::{ Duration, Instant };

// two real servers on loopback, each with its own data directory, killed and started again as a crash would

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("replication_{}", name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct Server {
    child: Child,
    port: u16,
    dir: PathBuf,
    output: PathBuf,
}

impl Server {
    fn start(dir: &Path, port: u16, name: &str, env: &[(&str, &str)]) -> Server {
        let output = dir.join(format!("{}.out", name));
        let out = OpenOptions::new().create(true).append(true).open(&output).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_ferrite_db"))
            .arg(format!("127.0.0.1:{}", port))
            .env("FERRITE_DATA", dir.join(name))
            .envs(env.iter().copied())
            .stdout(Stdio::from(out.try_clone().unwrap()))
            .stderr(Stdio::from(out))
            .spawn()
            .unwrap();
        let server = Server { child, port, dir: dir.join(name), output };
        let by = Instant::now() + Duration::from_secs(20);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < by, "the server did not start: {}", server.said());
            thread::sleep(Duration::from_millis(20));
        }
        server
    }

    fn follow(leader: &Server, dir: &Path, name: &str, env: &[(&str, &str)]) -> Server {
        let from = format!("127.0.0.1:{}", leader.port);
        let mut all = vec![("FERRITE_REPLICATE_FROM", from.as_str())];
        all.extend_from_slice(env);
        Server::start(dir, free_port(), name, &all)
    }

    fn client(&self) -> Client {
        Client::connect(self.port)
    }

    // SIGKILL, so nothing is synced or shut down
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    fn said(&self) -> String {
        fs::read_to_string(&self.output).unwrap_or_default()
    }

    fn log(&self, database: &str) -> Vec<u8> {
        fs::read(self.dir.join(format!("{}.log", database))).unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Client {
    reader: BufReader<TcpStream>,
}

impl Client {
    fn connect(port: u16) -> Client {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        Client { reader: BufReader::new(stream) }
    }

    fn ask(&mut self, line: &str) -> String {
        let stream = self.reader.get_mut();
        stream.write_all(format!("{}\n", line).as_bytes()).unwrap();
        let mut reply = String::new();
        self.reader.read_line(&mut reply).unwrap();
        reply
    }

    fn ok(&mut self, line: &str) -> String {
        let reply = self.ask(line);
        assert!(reply.contains(r#""ok":true"#), "{} -> {}", line, reply);
        reply
    }

    fn insert(&mut self, db: &str, collection: &str, n: i64) {
        self.ok(
            &format!(
                r#"{{"cmd":"insert","db":"{}","collection":"{}","doc":{{"n":{}}}}}"#,
                db,
                collection,
                n
            )
        );
    }

    fn count(&mut self, db: &str, collection: &str) -> i64 {
        let reply = self.ask(
            &format!(r#"{{"cmd":"count","db":"{}","collection":"{}"}}"#, db, collection)
        );
        let Some((_, rest)) = reply.split_once(r#""count":"#) else {
            return -1;
        };
        let digits: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse().unwrap_or(-1)
    }
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let by = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < by, "timed out waiting for {}", what);
        thread::sleep(Duration::from_millis(20));
    }
}

// the follower has the same count, and the same log file byte for byte
fn same_as(leader: &Server, follower: &Server, database: &str, collection: &str, count: i64) {
    let mut client = follower.client();
    eventually(&format!("{} documents in {}", count, database), || {
        client.count(database, collection) == count
    });
    eventually("the same log", || leader.log(database) == follower.log(database));
}

fn resets(server: &Server, database: &str) -> usize {
    server.said().matches(&format!("{}: starting again", database)).count()
}

#[test]
fn writes_on_the_leader_appear_on_the_follower_and_it_takes_none_of_its_own() {
    let dir = temp_dir("basic");
    let leader = Server::start(&dir, free_port(), "leader", &[]);
    let mut on_leader = leader.client();
    for n in 0..100 {
        on_leader.insert("shop", "items", n);
    }
    on_leader.ok(r#"{"cmd":"createIndex","db":"shop","collection":"items","fields":["n"]}"#);
    on_leader.ok(
        r#"{"cmd":"update","db":"shop","collection":"items","filter":{"n":{"$lt":10}},"update":{"$set":{"small":true}}}"#
    );

    let follower = Server::follow(&leader, &dir, "follower", &[]);
    same_as(&leader, &follower, "shop", "items", 100);

    // new writes, and a database that did not exist when the follower connected
    for n in 100..150 {
        on_leader.insert("shop", "items", n);
    }
    on_leader.insert("later", "things", 1);
    same_as(&leader, &follower, "shop", "items", 150);
    same_as(&leader, &follower, "later", "things", 1);

    let mut on_follower = follower.client();
    let reply = on_follower.ask(
        r#"{"cmd":"find","db":"shop","collection":"items","filter":{"small":true}}"#
    );
    assert_eq!(reply.matches(r#""small":true"#).count(), 10, "{}", reply);
    let reply = on_follower.ask(r#"{"cmd":"listIndexes","db":"shop","collection":"items"}"#);
    assert!(reply.contains(r#""ok":true"#) && reply.contains('n'), "{}", reply);

    for line in [
        r#"{"cmd":"insert","db":"shop","collection":"items","doc":{"n":1}}"#,
        r#"{"cmd":"delete","db":"shop","collection":"items","filter":{}}"#,
        r#"{"cmd":"createIndex","db":"shop","collection":"items","fields":["x"]}"#,
        r#"{"cmd":"compact","db":"shop"}"#,
        r#"{"cmd":"dropDatabase","db":"shop"}"#,
        r#"{"cmd":"createUser","user":"bob","password":"a long enough one","role":"read"}"#,
        r#"{"cmd":"begin","db":"shop"}"#,
        r#"{"cmd":"aggregate","db":"shop","collection":"items","pipeline":[{"$out":"copy"}]}"#,
    ] {
        let reply = on_follower.ask(line);
        assert!(reply.contains(r#""code":"read_only""#), "{} -> {}", line, reply);
    }
    assert_eq!(on_follower.count("shop", "items"), 150);

    let reply = on_leader.ok(r#"{"cmd":"replicationStatus"}"#);
    assert!(reply.contains(r#""role":"leader""#), "{}", reply);
    assert!(reply.contains(r#""shop""#) && reply.contains(r#""lagBytes":0"#), "{}", reply);
    let reply = on_follower.ok(r#"{"cmd":"replicationStatus"}"#);
    assert!(reply.contains(r#""role":"follower""#), "{}", reply);
    assert!(reply.contains(r#""connected":true"#), "{}", reply);
    assert!(reply.contains(&format!("127.0.0.1:{}", leader.port)), "{}", reply);

    // a database dropped on the leader goes from the follower
    on_leader.ok(r#"{"cmd":"dropDatabase","db":"later"}"#);
    eventually("the database to be dropped", || {
        !follower.dir.join("later.log").exists() && on_follower.count("later", "things") == 0
    });
    let reply = on_follower.ok(r#"{"cmd":"listDatabases"}"#);
    assert!(reply.contains("shop") && !reply.contains("later"), "{}", reply);
}

#[test]
fn a_follower_that_is_restarted_goes_on_from_its_own_log() {
    let dir = temp_dir("follower_restart");
    let leader = Server::start(&dir, free_port(), "leader", &[]);
    let mut on_leader = leader.client();
    for n in 0..50 {
        on_leader.insert("shop", "items", n);
    }
    let follower = Server::follow(&leader, &dir, "follower", &[]);
    same_as(&leader, &follower, "shop", "items", 50);
    assert_eq!(resets(&follower, "shop"), 1);
    let port = follower.port;
    let resets_before = resets(&follower, "shop");
    follower.kill();

    for n in 50..120 {
        on_leader.insert("shop", "items", n);
    }
    let from = format!("127.0.0.1:{}", leader.port);
    let follower = Server::start(&dir, port, "follower", &[("FERRITE_REPLICATE_FROM", &from)]);
    same_as(&leader, &follower, "shop", "items", 120);
    // it asked for the rest of the log and was not given the whole of it again
    assert_eq!(resets(&follower, "shop"), resets_before);
    assert!(follower.said().contains("recovered shop"), "{}", follower.said());
}

#[test]
fn a_leader_that_is_killed_and_started_again_is_followed_again() {
    let dir = temp_dir("leader_restart");
    let port = free_port();
    let leader = Server::start(&dir, port, "leader", &[]);
    let mut on_leader = leader.client();
    for n in 0..60 {
        on_leader.insert("shop", "items", n);
    }
    let follower = Server::follow(&leader, &dir, "follower", &[]);
    same_as(&leader, &follower, "shop", "items", 60);
    let resets_before = resets(&follower, "shop");
    leader.kill();

    // the follower can still be read while the leader is gone
    let mut on_follower = follower.client();
    assert_eq!(on_follower.count("shop", "items"), 60);

    let leader = Server::start(&dir, port, "leader", &[]);
    let mut on_leader = leader.client();
    for n in 60..90 {
        on_leader.insert("shop", "items", n);
    }
    same_as(&leader, &follower, "shop", "items", 90);
    assert_eq!(resets(&follower, "shop"), resets_before);
    assert!(follower.said().contains("lost the leader"), "{}", follower.said());
}

#[test]
fn a_compaction_on_the_leader_makes_the_follower_start_that_database_again() {
    let dir = temp_dir("compaction");
    let leader = Server::start(&dir, free_port(), "leader", &[]);
    let mut on_leader = leader.client();
    for n in 0..200 {
        on_leader.insert("shop", "items", n);
    }
    on_leader.insert("other", "items", 1);
    let follower = Server::follow(&leader, &dir, "follower", &[]);
    same_as(&leader, &follower, "shop", "items", 200);
    assert_eq!((resets(&follower, "shop"), resets(&follower, "other")), (1, 1));

    // while the follower is connected
    on_leader.ok(r#"{"cmd":"delete","db":"shop","collection":"items","filter":{"n":{"$gte":50}}}"#);
    on_leader.ok(r#"{"cmd":"compact","db":"shop"}"#);
    same_as(&leader, &follower, "shop", "items", 50);
    assert_eq!(resets(&follower, "shop"), 2);
    assert_eq!(resets(&follower, "other"), 1);

    // while the follower is not, so it is the checksum of its last record that gives it away
    let port = follower.port;
    follower.kill();
    for n in 0..100 {
        on_leader.insert("shop", "items", 1000 + n);
    }
    on_leader.ok(r#"{"cmd":"delete","db":"shop","collection":"items","filter":{"n":{"$gte":1000}}}"#);
    for n in 0..30 {
        on_leader.insert("shop", "items", 2000 + n);
    }
    on_leader.ok(r#"{"cmd":"compact","db":"shop"}"#);
    let from = format!("127.0.0.1:{}", leader.port);
    let follower = Server::start(&dir, port, "follower", &[("FERRITE_REPLICATE_FROM", &from)]);
    same_as(&leader, &follower, "shop", "items", 80);
    assert_eq!(resets(&follower, "shop"), 3);
    assert_eq!(resets(&follower, "other"), 1);
}

#[test]
fn a_transaction_arrives_all_or_nothing() {
    let dir = temp_dir("transaction");
    let leader = Server::start(&dir, free_port(), "leader", &[]);
    let mut on_leader = leader.client();
    on_leader.insert("shop", "items", 0);
    let follower = Server::follow(&leader, &dir, "follower", &[]);
    same_as(&leader, &follower, "shop", "items", 1);

    let docs: Vec<String> = (0..2000).map(|n| format!(r#"{{"n":{},"pad":"{}"}}"#, n, "x".repeat(200))).collect();
    let mut tx = leader.client();
    tx.ok(r#"{"cmd":"begin","db":"shop"}"#);
    tx.ok(&format!(r#"{{"cmd":"insert","db":"shop","collection":"a","docs":[{}]}}"#, docs.join(",")));
    tx.ok(&format!(r#"{{"cmd":"insert","db":"shop","collection":"b","docs":[{}]}}"#, docs.join(",")));

    let watcher = {
        let port = follower.port;
        thread::spawn(move || {
            let mut client = Client::connect(port);
            let mut seen = Vec::new();
            let by = Instant::now() + Duration::from_secs(20);
            while Instant::now() < by {
                // b is read after a, so once a is all there b has to be as well
                let a = client.count("shop", "a");
                let b = client.count("shop", "b");
                seen.push((a, b));
                if a == 2000 {
                    break;
                }
            }
            seen
        })
    };
    tx.ok(r#"{"cmd":"commit","db":"shop"}"#);
    let seen = watcher.join().unwrap();
    for (a, b) in &seen {
        assert!(*a == 0 || *a == 2000, "a partial transaction was seen: {} in a", a);
        assert!(*b == 0 || *b == 2000, "a partial transaction was seen: {} in b", b);
        assert!(*a == 0 || *b == 2000);
    }
    assert_eq!(seen.last().unwrap().0, 2000);

    same_as(&leader, &follower, "shop", "b", 2000);
    // and as one record in its log, not as separate writes
    assert_eq!(leader.log("shop"), follower.log("shop"));
}

#[test]
fn users_and_grants_follow_and_a_user_can_be_the_one_that_follows() {
    let dir = temp_dir("users");
    let leader = Server::start(&dir, free_port(), "leader", &[("FERRITE_TOKEN", TOKEN)]);
    let mut on_leader = leader.client();
    on_leader.ok(&format!(r#"{{"cmd":"auth","token":"{}"}}"#, TOKEN));
    on_leader.ok(
        r#"{"cmd":"createUser","user":"copier","password":"a long enough one","role":"admin"}"#
    );
    on_leader.ok(
        r#"{"cmd":"createUser","user":"reader","password":"another long one","grants":[{"db":"shop","role":"read"}]}"#
    );
    on_leader.insert("shop", "items", 1);

    let follower = Server::follow(
        &leader,
        &dir,
        "follower",
        &[
            ("FERRITE_TOKEN", "fedcba9876543210fedcba9876543210"),
            ("FERRITE_REPLICATE_USER", "copier"),
            ("FERRITE_REPLICATE_PASSWORD", "a long enough one"),
        ]
    );
    let mut on_follower = follower.client();
    on_follower.ok(r#"{"cmd":"auth","token":"fedcba9876543210fedcba9876543210"}"#);
    eventually("the users", || {
        let reply = on_follower.ask(r#"{"cmd":"users"}"#);
        reply.contains("copier") && reply.contains("reader")
    });

    on_leader.ok(r#"{"cmd":"updateUser","user":"reader","grants":[{"db":"shop","role":"readWrite"}]}"#);
    on_leader.ok(r#"{"cmd":"dropUser","user":"reader"}"#);
    eventually("the changed users", || {
        let reply = on_follower.ask(r#"{"cmd":"users"}"#);
        reply.contains("copier") && !reply.contains("reader")
    });
    eventually("the document", || on_follower.count("shop", "items") == 1);
    eventually("the same logs", || {
        leader.log("shop") == follower.log("shop") && leader.log("_users") == follower.log("_users")
    });
}
