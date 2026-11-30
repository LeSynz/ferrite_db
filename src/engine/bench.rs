// cargo test --release bench -- --ignored --nocapture
use std::fs;
use std::time::{ Duration, Instant };

use super::database::Database;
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

    // ten documents per range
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

    // 100k documents plus 50k updates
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
