// cargo test --release bench -- --ignored --nocapture
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{ AtomicBool, AtomicUsize, Ordering };
use std::thread;
use std::time::{ Duration, Instant };

use super::database::Database;
use super::memory;
use crate::document::document::Document;
use crate::document::value::Value;
use crate::query::find::{ Direction, FindOptions };
use crate::storage::log::SyncPolicy;

fn doc(i: i64) -> Document {
    Document::from_pairs(
        vec![
            ("n", Value::Int(i)),
            ("name", Value::String(format!("user{}", i))),
            ("score", Value::Float((i as f64) * 0.5))
        ]
    )
}

fn report(name: &str, count: usize, start: Instant) {
    let secs = start.elapsed().as_secs_f64();
    println!(
        "{:<30} {:>12.0} ops/s  {:>10.2} us/op",
        name,
        (count as f64) / secs,
        (secs * 1e6) / (count as f64)
    );
}

#[test]
#[ignore]
fn bench() {
    let n = 100_000;
    let mut db = Database::new();
    let mut ids = Vec::with_capacity(n);

    let start = Instant::now();
    for i in 0..n {
        ids.push(db.insert("bench", doc(i as i64)).unwrap());
    }
    report("insert, memory only", n, start);

    let start = Instant::now();
    for id in &ids {
        assert!(db.get("bench", id).is_some());
    }
    report("get by _id", n, start);

    let filter = Document::from_pairs(vec![("n", Value::Int((n as i64) - 1))]);
    let scans = 20;
    let start = Instant::now();
    for _ in 0..scans {
        assert_eq!(db.find("bench", &filter, &FindOptions::default()).unwrap().len(), 1);
    }
    report("find by field, 100k docs", scans, start);

    db.create_index("bench", "n").unwrap();
    let finds = 100_000;
    let start = Instant::now();
    for i in 0..finds {
        let filter = Document::from_pairs(vec![("n", Value::Int((i % n) as i64))]);
        assert_eq!(db.find("bench", &filter, &FindOptions::default()).unwrap().len(), 1);
    }
    report("find by field, indexed", finds, start);

    let range = |i: usize| {
        let bounds = Document::from_pairs(
            vec![("$gte", Value::Int(i as i64)), ("$lt", Value::Int((i as i64) + 10))]
        );
        Document::from_pairs(vec![("n", Value::Document(bounds))])
    };
    let start = Instant::now();
    for i in 0..finds {
        assert_eq!(
            db
                .find("bench", &range(i % (n - 10)), &FindOptions::default())
                .unwrap()
                .len(),
            10
        );
    }
    report("find range of 10, indexed", finds, start);

    let everyone = Document::new();
    let by_score = |limit: Option<usize>| FindOptions {
        sort: vec![(String::from("score"), Direction::Descending)],
        limit,
        ..FindOptions::default()
    };

    let sorts = 5;
    let start = Instant::now();
    for _ in 0..sorts {
        assert_eq!(db.find("bench", &everyone, &by_score(None)).unwrap().len(), n);
    }
    report("find, sort all 100k", sorts, start);

    let top = 100;
    let start = Instant::now();
    for _ in 0..top {
        assert_eq!(
            db
                .find("bench", &everyone, &by_score(Some(10)))
                .unwrap()
                .len(),
            10
        );
    }
    report("find, sort, limit 10", top, start);

    db.create_index("bench", "score").unwrap();
    let start = Instant::now();
    for _ in 0..finds {
        assert_eq!(
            db
                .find("bench", &everyone, &by_score(Some(10)))
                .unwrap()
                .len(),
            10
        );
    }
    report("same, score indexed", finds, start);

    let by_score_asc = FindOptions {
        sort: vec![(String::from("score"), Direction::Ascending)],
        skip: 50_000,
        limit: Some(10),
    };
    let start = Instant::now();
    for _ in 0..top {
        assert_eq!(db.find("bench", &everyone, &by_score_asc).unwrap().len(), 10);
    }
    report("same, skip 50k", top, start);

    let rare = Document::from_pairs(vec![("name", Value::String(String::from("user99999")))]);
    let start = Instant::now();
    for _ in 0..top {
        assert_eq!(
            db
                .find("bench", &rare, &by_score(Some(10)))
                .unwrap()
                .len(),
            1
        );
    }
    report("sort, limit 10, rare unindexed filter", top, start);

    let first = FindOptions { limit: Some(10), ..FindOptions::default() };
    let start = Instant::now();
    for _ in 0..finds {
        assert_eq!(db.find("bench", &everyone, &first).unwrap().len(), 10);
    }
    report("find, limit 10, no sort", finds, start);

    let start = Instant::now();
    for _ in 0..finds {
        assert_eq!(db.count("bench", &everyone).unwrap(), n);
    }
    report("count, no filter", finds, start);

    let path = std::path::PathBuf::from(format!("target/ferrite_bench_{}.log", std::process::id()));

    let _ = fs::remove_file(&path);
    let mut db = Database::open(&path, SyncPolicy::Always).unwrap();
    let count = 1_000;
    let start = Instant::now();
    for i in 0..count {
        db.insert("bench", doc(i as i64)).unwrap();
    }
    report("insert, fsync every write", count, start);
    drop(db);

    let _ = fs::remove_file(&path);
    let mut db = Database::open(&path, SyncPolicy::Every(Duration::from_millis(100))).unwrap();
    let count = 100_000;
    let start = Instant::now();
    for i in 0..count {
        db.insert("bench", doc(i as i64)).unwrap();
    }
    report("insert, fsync every 100 ms", count, start);
    drop(db);

    let start = Instant::now();
    Database::open(&path, SyncPolicy::Always).unwrap();
    report("replay log, per entry", count, start);

    let mut db = Database::open(&path, SyncPolicy::Every(Duration::from_millis(100))).unwrap();
    db.create_index("bench", "n").unwrap();
    let bump = Document::from_pairs(
        vec![("$inc", Value::Document(Document::from_pairs(vec![("hits", Value::Int(1))])))]
    );
    db.update("bench", &Document::new(), &bump, None).unwrap();
    for i in 0..50_000 {
        let filter = Document::from_pairs(vec![("n", Value::Int(i))]);
        db.update("bench", &filter, &bump, None).unwrap();
    }

    let before = fs::metadata(&path).unwrap().len();
    let start = Instant::now();
    db.compact().unwrap();
    let after = fs::metadata(&path).unwrap().len();
    println!(
        "compact: {:.0} ms, log {} MB to {} MB",
        start.elapsed().as_secs_f64() * 1e3,
        before >> 20,
        after >> 20
    );
    drop(db);

    let start = Instant::now();
    Database::open(&path, SyncPolicy::Always).unwrap();
    println!("open after compact: {:.0} ms", start.elapsed().as_secs_f64() * 1e3);

    fs::remove_file(&path).unwrap();
}

fn rich(i: i64) -> Document {
    let mut pairs = vec![
        ("n", Value::Int(i)),
        ("name", Value::String(format!("user{}", i))),
        ("score", Value::Float((i as f64) * 0.5)),
        ("created", Value::Date(1_600_000_000_000 + ((i * 7919) % 100_000) * 1000)),
        ("kind", Value::String(format!("k{}", i % 10)))
    ];
    if i % 20 == 0 {
        pairs.push(("opt", Value::Int(i)));
    }
    Document::from_pairs(pairs)
}

fn timed(name: &str, count: usize, mut f: impl FnMut(usize)) {
    let start = Instant::now();
    for i in 0..count {
        f(i);
    }
    report(name, count, start);
}

fn one(field: &str, value: Value) -> Document {
    Document::from_pairs(vec![(field, value)])
}

fn operator(op: &str, field: &str, value: Value) -> Document {
    Document::from_pairs(vec![(op, Value::Document(one(field, value)))])
}

fn sorted(field: &str, direction: Direction, limit: usize) -> FindOptions {
    FindOptions {
        sort: vec![(field.to_string(), direction)],
        limit: Some(limit),
        ..FindOptions::default()
    }
}

#[test]
#[ignore]
fn index_bench() {
    let n = 100_000;
    let mut db = Database::new();
    for field in ["n", "name", "score", "created"] {
        db.create_index("bench", field).unwrap();
    }
    let start = Instant::now();
    for i in 0..n {
        db.insert("bench", rich(i as i64)).unwrap();
    }
    report("insert, 4 indexes", n, start);
    db.create_index("bench", "kind").unwrap();
    db.create_index("bench", "opt").unwrap();

    let everyone = Document::new();
    let by_date = sorted("created", Direction::Descending, 10);
    timed("sort by date, indexed, limit 10", 200, |_| {
        assert_eq!(db.find("bench", &everyone, &by_date).unwrap().len(), 10);
    });
    let oldest = sorted("created", Direction::Ascending, 10);
    timed("same, ascending", 200, |_| {
        assert_eq!(db.find("bench", &everyone, &oldest).unwrap().len(), 10);
    });

    let sparse_up = sorted("opt", Direction::Ascending, 10);
    timed("sparse sort, missing first", 200, |_| {
        assert_eq!(db.find("bench", &everyone, &sparse_up).unwrap().len(), 10);
    });
    let sparse_down = sorted("opt", Direction::Descending, 10);
    timed("sparse sort, missing last", 20_000, |_| {
        assert_eq!(db.find("bench", &everyone, &sparse_down).unwrap().len(), 10);
    });

    let kind = one("kind", Value::String(String::from("k3")));
    let first = FindOptions { limit: Some(10), ..FindOptions::default() };
    timed("low cardinality + limit 10", 2_000, |_| {
        assert_eq!(db.find("bench", &kind, &first).unwrap().len(), 10);
    });
    let by_score = sorted("score", Direction::Descending, 10);
    timed("low cardinality + sort index + limit", 2_000, |_| {
        assert_eq!(db.find("bench", &kind, &by_score).unwrap().len(), 10);
    });
    timed("count, low cardinality", 200, |_| {
        assert_eq!(db.count("bench", &kind).unwrap(), n / 10);
    });

    let mut both = one("n", Value::Document(one("$lt", Value::Int(50))));
    both.fields.insert("kind", Value::String(String::from("k3")));
    timed("two indexed filters, one rare", 20_000, |_| {
        assert_eq!(db.count("bench", &both).unwrap(), 5);
    });
    let mut wide_and_rare = one("n", Value::Document(one("$lt", Value::Int(n as i64))));
    wide_and_rare.fields.insert("name", Value::String(String::from("user7")));
    timed("range of 100k + equality", 5_000, |_| {
        assert_eq!(db.count("bench", &wide_and_rare).unwrap(), 1);
    });

    let bump = operator("$inc", "hits", Value::Int(1));
    let start = Instant::now();
    for _ in 0..3 {
        assert_eq!(db.update("bench", &everyone, &bump, None).unwrap(), n);
    }
    report("update all, 6 indexes", 3 * n, start);
    timed("update one by n, 6 indexes", 50_000, |i| {
        let filter = one("n", Value::Int(i as i64));
        db.update("bench", &filter, &bump, None).unwrap();
    });
    let rescore = operator("$inc", "score", Value::Int(1));
    timed("update an indexed field by n", 50_000, |i| {
        let filter = one("n", Value::Int(i as i64));
        db.update("bench", &filter, &rescore, None).unwrap();
    });

    db.create_index("tags", "t").unwrap();
    db.insert("tags", one("t", Value::Array(Vec::new()))).unwrap();
    let start = Instant::now();
    for i in 0..3_000 {
        let push = operator("$push", "t", Value::Int(i));
        db.update("tags", &everyone, &push, None).unwrap();
    }
    report("push to an indexed array, 3000", 3_000, start);

    let mut db = Database::new();
    for i in 0..n {
        db.insert("bench", rich(i as i64)).unwrap();
    }
    let rest = one("n", Value::Document(one("$gte", Value::Int(100))));
    db.delete_many("bench", &rest, None).unwrap();
    timed("scan after deleting 99.9%", 200, |_| {
        assert_eq!(db.count("bench", &kind).unwrap(), 10);
    });
}

#[test]
#[ignore]
fn replay_bench() {
    let path = std::path::PathBuf::from(
        format!("target/ferrite_replay_bench_{}.log", std::process::id())
    );
    let _ = fs::remove_file(&path);
    let count = 4_000;
    let mut db = Database::open(&path, SyncPolicy::Every(Duration::from_millis(100))).unwrap();
    for i in 0..count {
        db.insert("bench", doc(i as i64)).unwrap();
    }
    let bump = operator("$inc", "hits", Value::Int(1));
    for i in 0..count {
        db.update("bench", &one("n", Value::Int(i as i64)), &bump, None).unwrap();
    }
    drop(db);

    let start = Instant::now();
    Database::open(&path, SyncPolicy::Always).unwrap();
    report("replay, 4k updates by unindexed field", count, start);
    fs::remove_file(&path).unwrap();
}

#[test]
#[ignore]
fn mixed_bench() {
    let n = 50_000;
    let mut db = Database::new();
    for field in ["n", "kind"] {
        db.create_index("bench", field).unwrap();
    }
    for i in 0..n {
        db.insert("bench", rich(i as i64)).unwrap();
    }
    let db = Arc::new(db);
    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));

    let mut threads = Vec::new();
    for t in 0..4u64 {
        let (db, stop, reads) = (db.clone(), stop.clone(), reads.clone());
        threads.push(
            thread::spawn(move || {
                let mut x = 12345 + t;
                let options = FindOptions { limit: Some(10), ..FindOptions::default() };
                while !stop.load(Ordering::Relaxed) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let r = x >> 20;
                    let filter = if r % 4 == 0 {
                        one("kind", Value::String(format!("k{}", r % 10)))
                    } else {
                        one("n", Value::Int((r % (n as u64)) as i64))
                    };
                    db.find_with("bench", &filter, &options, |docs| docs.len()).unwrap();
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            })
        );
    }
    for t in 0..2u64 {
        let (db, stop, writes) = (db.clone(), stop.clone(), writes.clone());
        threads.push(
            thread::spawn(move || {
                let mut x = 999 + t;
                let bump = operator("$inc", "hits", Value::Int(1));
                while !stop.load(Ordering::Relaxed) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let r = x >> 20;
                    if r % 2 == 0 {
                        let filter = one("n", Value::Int((r % (n as u64)) as i64));
                        db.update_in("bench", &filter, &bump, None).unwrap();
                    } else {
                        db.insert_in("bench", rich((r % 1_000_000) as i64)).unwrap();
                    }
                    writes.fetch_add(1, Ordering::Relaxed);
                }
            })
        );
    }
    let seconds = 3;
    thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Ordering::Relaxed);
    for thread in threads {
        thread.join().unwrap();
    }
    println!(
        "4 readers, 2 writers: {:.0} reads/s, {:.0} writes/s",
        (reads.load(Ordering::Relaxed) as f64) / (seconds as f64),
        (writes.load(Ordering::Relaxed) as f64) / (seconds as f64)
    );
}

fn inserting(name: &str, indexes: &[(&[&str], bool)]) {
    let n = 100_000;
    let db = {
        let mut db = Database::new();
        db.ensure_collection("bench");
        db
    };
    for (fields, unique) in indexes {
        let fields: Vec<String> = fields
            .iter()
            .map(|field| field.to_string())
            .collect();
        db.create_index_in("bench", &fields, *unique).unwrap();
    }
    let start = Instant::now();
    for i in 0..n {
        db.insert_in("bench", rich(i as i64)).unwrap();
    }
    report(name, n, start);
}

#[test]
#[ignore]
fn compound_bench() {
    inserting("insert, no index", &[]);
    inserting("insert, index on n", &[(&["n"], false)]);
    inserting("insert, unique index on n", &[(&["n"], true)]);
    inserting("insert, index on kind, created", &[(&["kind", "created"], false)]);
    inserting("insert, unique on kind, n", &[(&["kind", "n"], true)]);

    let n = 100_000;
    let mut db = Database::new();
    for i in 0..n {
        db.insert("bench", rich(i as i64)).unwrap();
    }
    let mut size = memory::resident().unwrap_or(0);
    let mut build = |db: &Database, name: &str, fields: &[&str], unique: bool| {
        let fields: Vec<String> = fields
            .iter()
            .map(|field| field.to_string())
            .collect();
        let start = Instant::now();
        db.create_index_in("bench", &fields, unique).unwrap();
        report(&format!("build {}", name), n, start);
        let now = memory::resident().unwrap_or(0);
        println!("    {} KiB more, {} bytes a document", (now - size) / 1024, (now - size) / n);
        size = now;
    };
    build(&db, "index on kind", &["kind"], false);
    build(&db, "index on created", &["created"], false);

    let from = 1_600_000_000_000 + 40_000 * 1000;
    let mut window = one("kind", Value::String(String::from("k3")));
    window.fields.insert(
        "created",
        Value::Document(
            Document::from_pairs(
                vec![("$gte", Value::Date(from)), ("$lt", Value::Date(from + 1_000_000))]
            )
        )
    );
    let kind = one("kind", Value::String(String::from("k3")));
    let newest = sorted("created", Direction::Descending, 10);
    let run = |db: &Database, label: &str| {
        timed(&format!("kind and a window, {}", label), 2_000, |_| {
            assert!(!db.find("bench", &window, &FindOptions::default()).unwrap().is_empty());
        });
        timed(&format!("kind, newest 10, {}", label), 2_000, |_| {
            assert_eq!(db.find("bench", &kind, &newest).unwrap().len(), 10);
        });
    };
    run(&db, "single indexes");

    build(&db, "unique on n", &["n"], true);
    build(&db, "compound kind, created", &["kind", "created"], false);
    build(&db, "unique compound kind, n", &["kind", "n"], true);
    run(&db, "compound index");
}
