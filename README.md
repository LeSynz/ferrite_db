# ferrite_db

[![CI](https://github.com/LeSynz/ferrite_db/actions/workflows/ci.yml/badge.svg)](https://github.com/LeSynz/ferrite_db/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/ferrite_db)](https://crates.io/crates/ferrite_db)
[![Downloads](https://img.shields.io/crates/d/ferrite_db)](https://crates.io/crates/ferrite_db)
[![Rust 2024](https://img.shields.io/badge/rust-2024-orange)](https://doc.rust-lang.org/edition-guide/rust-2024/)
[![Last commit](https://img.shields.io/github/last-commit/LeSynz/ferrite_db)](https://github.com/LeSynz/ferrite_db/commits/main)
[![License](https://img.shields.io/crates/l/ferrite_db)](https://crates.io/crates/ferrite_db)

A MongoDB-style document database server, written in Rust as a way to learn the language. It is a work in progress.

- Project page: https://labs.synz.xyz/ferrite
- Crate: https://crates.io/crates/ferrite_db

## Where it's at

It runs as a TCP server. Each request and each response is one line of JSON.

- Documents with nested values: null, bool, int, float, string, array, document, and an ObjectId `_id`
- Databases with named collections, created on first use
- Insert, get by id, find, update and delete
- MongoDB-style filters: equality, `$gt`, `$gte`, `$lt`, `$lte`, `$ne`, `$in`, `$and`, `$or`
- Update operators: `$set` and `$inc`
- Indexes on a field, which make equality, `$in` and range (`$gt`, `$gte`, `$lt`, `$lte`) lookups fast
- An append-only log that is replayed on startup, so data survives a restart. It rewrites itself once it is mostly out-of-date entries, so it doesn't grow forever

## Try it

```
cargo run                    # listens on 127.0.0.1:7878, data in ferrite.log
nc 127.0.0.1 7878
```

Then type one request per line:

```
{"cmd":"insert","collection":"users","doc":{"name":"Dylan","age":25}}
{"cmd":"find","collection":"users","filter":{"age":{"$gt":18}}}
{"cmd":"update","collection":"users","filter":{"name":"Dylan"},"update":{"$inc":{"age":1}}}
{"cmd":"get","collection":"users","id":{"$oid":"<id from the insert>"}}
{"cmd":"delete","collection":"users","id":{"$oid":"<id from the insert>"}}
{"cmd":"createIndex","collection":"users","field":"age"}
{"cmd":"compact"}
```

Replies look like `{"ok":true,...}` or `{"ok":false,"error":"..."}`. Pass a different address as the first argument: `cargo run -- 0.0.0.0:9000`.

The second argument is how often the log is fsynced, in milliseconds. The default is 100. `0` syncs on every write, which is the safest and about 100x slower: `cargo run -- 127.0.0.1:7878 0`. With the default, a crash of the process loses nothing, but a power cut can lose the last 100 ms of writes.

## Planned

Group commit, and later a BSON wire format.

No dependencies so far. The JSON parser and the log are written by hand.

## Development

```
cargo test
cargo run
```

## License

MIT
