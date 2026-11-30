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
{"cmd":"insert","collection":"users","doc":{"name":"Dylan","age":25,"address":{"city":"Leeds"}}}
{"cmd":"find","collection":"users","filter":{"age":{"$gt":18}},"sort":{"age":-1},"skip":0,"limit":10}
{"cmd":"count","collection":"users","filter":{"address.city":"Leeds"}}
{"cmd":"get","collection":"users","id":{"$oid":"<id from the insert>"}}
{"cmd":"update","collection":"users","filter":{"name":"Dylan"},"update":{"$inc":{"age":1}},"limit":1}
{"cmd":"delete","collection":"users","id":{"$oid":"<id from the insert>"}}
{"cmd":"delete","collection":"users","filter":{"age":{"$lt":18}},"limit":5}
{"cmd":"createIndex","collection":"users","field":"address.city"}
{"cmd":"compact"}
```

- **Filters:** equality, `$gt`, `$gte`, `$lt`, `$lte`, `$ne`, `$in`, `$and`, `$or`. A filter key can be a path into nested documents, like `"address.city"`.
- **Arrays:** `{"tags": "red"}` finds `["red", "blue"]`, and `{"scores": {"$gt": 5}}` finds `[1, 9]`, since it is enough for one element to match. `$all`, `$size` and `$elemMatch` are there for arrays. A path goes into an array at a position, `"scores.0"`, and `"items.price"` is the price of every item. `$ne` means no element matches.
- **Updates:** `$set` and `$inc`, also with paths. A path creates the documents it goes through, and `"scores.2"` sets that position of an array, or adds to its end if it is the next one.
- **`sort` with a `limit`** on an indexed field is read straight off the index.
- **`limit`** (at least 1) works on `find`, `update` and `delete`. Without it they act on every match. Which documents a limit picks is not defined unless the `find` has a `sort`.
- **`sort`** is `{"age": -1}` for one field, or `[["age", -1], ["name", 1]]` for several, since the fields of a document have no order. 1 is ascending. Values sort as null, numbers, strings, documents, arrays, ids, then bools, and a missing field counts as null. Equal values go by id, so `skip` and `limit` pages never overlap.
- **Field names** can't be empty, contain a `.`, or start with `$`.
- **`delete`** takes an `id` or a `filter`, not both. An empty filter `{}` deletes everything in the collection.

Replies look like `{"ok":true,...}` or `{"ok":false,"error":"..."}`. Pass a different address as the first argument: `cargo run -- 0.0.0.0:9000`.

The second argument sets how the log reaches the disk:

- A number of milliseconds between fsyncs, 100 by default. A crash of the process loses nothing, but a power cut can lose the last 100 ms of writes.
- `group`: a write is only answered once it is on disk, and writes from different clients share one fsync. No acknowledged write is lost, and it gets faster the more clients write at once.
- `0`: fsync on every write. The same guarantee as `group`, but about 1.7k writes a second however many clients there are.

```
cargo run -- 127.0.0.1:7878 group
```

## Login

By default there is no login and the server only accepts connections on a loopback address (`127.0.0.1`). To listen on anything else, set a token. It has to be at least 16 characters, and a random one is best:

```
export FERRITE_TOKEN=$(openssl rand -hex 32)
cargo run -- 0.0.0.0:7878
```

The server refuses to start on a non-loopback address without a token. The token is read from the environment, not an argument, because arguments show up in `ps`. With a token set, a connection has to log in first, and until then every line gets `authentication required`:

```
{"cmd":"auth","token":"<your token>"}
```

A wrong token gets an error and the connection is closed. A client that doesn't log in within 10 seconds is dropped. The token is sent as plain text, so on an open network use an SSH tunnel or a VPN. There is no TLS yet.

## Limits

A request line can be at most 16 MiB and JSON can nest at most 100 levels. The server takes at most 1000 connections at a time and drops a client that is silent for 60 seconds. Anything over a limit gets an error reply, and for a line that is too long the connection is closed.

## Planned

A BSON wire format.

No dependencies so far. The JSON parser and the log are written by hand.

## Development

```
cargo test
cargo run
```

## License

MIT
