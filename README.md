# ferrite_db

[![CI](https://github.com/LeSynz/ferrite_db/actions/workflows/ci.yml/badge.svg)](https://github.com/LeSynz/ferrite_db/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/ferrite_db)](https://crates.io/crates/ferrite_db)
[![Downloads](https://img.shields.io/crates/d/ferrite_db)](https://crates.io/crates/ferrite_db)
[![docs.rs](https://img.shields.io/docsrs/ferrite_db)](https://docs.rs/ferrite_db)
[![Rust 2024](https://img.shields.io/badge/rust-2024-orange)](https://doc.rust-lang.org/edition-guide/rust-2024/)
[![License](https://img.shields.io/crates/l/ferrite_db)](https://crates.io/crates/ferrite_db)
[![Last commit](https://img.shields.io/github/last-commit/LeSynz/ferrite_db)](https://github.com/LeSynz/ferrite_db/commits/main)

A MongoDB-style document database server, written in Rust as a way to learn the language. It is a work in progress.

- Project page: https://labs.synz.xyz/ferrite
- Crate: https://crates.io/crates/ferrite_db

## Where it's at

There is no server yet. What exists is the database underneath it:

- Documents with nested values: null, bool, int, float, string, array, document, and an ObjectId `_id`
- Databases with named collections, created on first use
- Insert, get by id, find, update and delete
- MongoDB-style filters: equality, `$gt`, `$gte`, `$lt`, `$lte`, `$ne`, `$in`, `$and`, `$or`
- Update operators: `$set` and `$inc`
- An append-only log that is replayed on startup, so data survives a restart

`cargo run` runs a small demo against `ferrite.log`.

## Planned

A TCP server speaking JSON lines, a CLI client, snapshots, indexes, and later a BSON wire format.

No dependencies so far. The JSON parser and the log are written by hand.

## Development

```
cargo test
cargo run
```

## License

MIT
