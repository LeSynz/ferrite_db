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

It runs as a TCP server. Each request and each response is one line of JSON, or a binary message if the client asks for that (see Binary wire).

- Documents with nested values: null, bool, int, float, string, array, document, a date (`{"$date": milliseconds}`), and an ObjectId `_id`
- Databases with named collections, created on first use
- Insert, get by id, find (with `sort`, `skip` and `limit`), `projection` on both (fields to leave in or out, paths, `$slice`), update and delete
- MongoDB-style filters: equality, `$gt`, `$gte`, `$lt`, `$lte`, `$ne`, `$in`, `$nin`, `$exists`, `$not`, `$mod`, `$type`, `$regex` (with `$options` of `i`, `m`, `s`, `x`, also as an item of `$in` and `$nin`), `$and`, `$or`, and for arrays `$all`, `$size`, `$elemMatch`
- Update operators: `$set`, `$inc`, `$mul`, `$min`, `$max`, `$unset`, `$rename`, `$push` (with `$each`, `$position`, `$sort` and `$slice`), `$addToSet`, `$pop`, `$pull`, `$pullAll`, `$bit` and `$currentDate`. `$setOnInsert`, and `"upsert": true` on an update, which inserts a document built from the equalities of the filter when nothing matches. Paths can use the positional `$`, `$[]` and `$[name]` with `arrayFilters` (which can have `$and` and `$or`), as in MongoDB
- `aggregate` pipelines: `$match`, `$project`, `$addFields`, `$set`, `$unset`, `$sort`, `$skip`, `$limit`, `$count`, `$group`, `$unwind`, `$lookup`, `$replaceRoot`, `$replaceWith` and `$sortByCount`, with the usual expression operators
- Users with roles for each database, logging in with SCRAM-SHA-256, and a token for an admin
- Indexes on a field, which make equality, `$in` and range (`$gt`, `$gte`, `$lt`, `$lte`) lookups fast
- An append-only log, in a compact binary format with a checksum on every record, that is replayed on startup, so data survives a restart. It rewrites itself once it is mostly out-of-date entries, so it doesn't grow forever

## Try it

```
cargo run                    # listens on 127.0.0.1:7878, data in ./ferrite_data
nc 127.0.0.1 7878
```

Then name the database to work in (it is made by the first write to it), and type one request per line:

```
{"cmd":"use","db":"shop"}
{"cmd":"insert","collection":"users","doc":{"name":"Dylan","age":25,"address":{"city":"Leeds"}}}
{"cmd":"find","collection":"users","filter":{"age":{"$gt":18}},"sort":{"age":-1},"skip":0,"limit":10}
{"cmd":"count","collection":"users","filter":{"address.city":"Leeds"}}
{"cmd":"aggregate","collection":"users","pipeline":[{"$match":{"age":{"$gte":18}}},{"$group":{"_id":"$address.city","people":{"$sum":1},"oldest":{"$max":"$age"}}},{"$sort":{"people":-1}}]}
{"cmd":"get","collection":"users","id":{"$oid":"<id from the insert>"}}
{"cmd":"update","collection":"users","filter":{"name":"Dylan"},"update":{"$inc":{"age":1}},"limit":1}
{"cmd":"delete","collection":"users","id":{"$oid":"<id from the insert>"}}
{"cmd":"delete","collection":"users","filter":{"age":{"$lt":18}},"limit":5}
{"cmd":"createIndex","collection":"users","field":"address.city"}
{"cmd":"createIndex","collection":"users","fields":["address.city","age"],"unique":true}
{"cmd":"dropIndex","collection":"users","fields":["address.city","age"]}
{"cmd":"listIndexes","collection":"users"}
{"cmd":"compact"}
```

- **Filters:** equality, `$gt`, `$gte`, `$lt`, `$lte`, `$ne`, `$in`, `$and`, `$or`. A filter key can be a path into nested documents, like `"address.city"`.
- **Arrays:** `{"tags": "red"}` finds `["red", "blue"]`, and `{"scores": {"$gt": 5}}` finds `[1, 9]`, since it is enough for one element to match. `$all`, `$size` and `$elemMatch` are there for arrays. A path goes into an array at a position, `"scores.0"`, and `"items.price"` is the price of every item. `$ne` means no element matches.
- **Updates:** `$set` and `$inc`, also with paths. A path creates the documents it goes through, and `"scores.2"` sets that position of an array, or adds to its end if it is the next one. Two targets can't overlap (`a` and `a.b`, or `a` under both `$set` and `$inc`), since the result would depend on which went first. An update is checked even if nothing matches it.
- **`sort` with a `limit`** on an indexed field is read straight off the index.
- **Indexes:** `createIndex` takes `field`, or `fields` for a compound index (two or more paths), and `"unique": true`. A unique index refuses an insert, update or upsert that would give a second document the same key, with the code `duplicate_key`, and a missing field counts as null. Creating one over duplicates fails. A compound index serves equality on its leading fields and a range on the next one, and a sort on the fields after the fixed ones. It can't hold arrays in two of its fields in one document. `dropIndex` takes the same fields and replies `dropped`, `listIndexes` replies `indexes`, a list of `{"fields": [...], "unique": bool}`, and needs only the `read` role.
- **`limit`** (at least 1) works on `find`, `update` and `delete`. Without it they act on every match. Which documents a limit picks is not defined unless the `find` has a `sort`.
- **`sort`** is `{"age": -1}` for one field, or `[["age", -1], ["name", 1]]` for several, since the fields of a document have no order. 1 is ascending. Values sort as null, numbers, strings, documents, arrays, ids, then bools, and a missing field counts as null. An array sorts by its smallest element going up and its largest going down, and an empty one comes before null going up. Equal values go by id, so `skip` and `limit` pages never overlap.
- **`aggregate`** takes a `pipeline` list and replies with `docs`, cut off at the same reply size as `find`. A leading `$match` (and a `$sort`, `$skip` and `$limit` right after it) is run as a `find`, so indexes are used. `$group` takes `_id` as `null`, a path, an expression or a document of expressions, with `$sum`, `$avg`, `$min`, `$max`, `$first`, `$last`, `$push`, `$addToSet` and `$count`. `$lookup` takes `from`, `localField`, `foreignField` and `as`, and is quick with an index on `foreignField`. `$sort` with more than one field is a list, as in `find`. A stage that has to hold documents (`$sort`, `$group`, and what comes before a `$lookup`) holds at most 100 MiB. Whole numbers stay whole in `$add`, `$subtract`, `$multiply` and `$sum`, and become floats if they would overflow.
- **Field names** can't be empty, contain a `.`, or start with `$`.
- **`delete`** takes an `id` or a `filter`, not both. An empty filter `{}` deletes everything in the collection.
- **`insert`** takes `docs`, a list, instead of `doc`: one request, one log write, all or nothing, and the reply has `ids`.
- **`distinct`** (`field`, optional `filter`) replies with `values`: each value once, in sort order, the elements of an array each.
- **`findOneAndUpdate`** (`filter`, `update`, optional `sort`, `upsert`, `arrayFilters`, `projection`, `"return": "before"|"after"`, default before) and **`findOneAndDelete`** (`filter`, optional `sort`, `projection`) reply with `doc`, or `null` if nothing matched. The find and the change happen under one lock. With `upsert` and no match, `before` gives `null`.
- **`replace`** (`filter`, `doc`, optional `sort`, `upsert`) replaces the first match with `doc` and keeps its `_id`. A `doc` with another `_id` is an error, and so are field names that start with `$`. The reply is as for `update`: `count` and, for an upsert, `upserted`.
- **`listCollections`** replies with the sorted `collections` that hold a document or an index. **`drop`** (`collection`) replies `dropped` true or false and removes the collection and its indexes. **`dropDatabase`** closes the selected database, deletes its log file and replies with how many collections it had.
- **Databases.** Every request takes a `db`, or the connection has one from `use` (`{"cmd":"use","db":"shop"}`), which a `db` in a request overrides. With neither the request is a `bad_request`. A name is 1 to 64 letters, digits, `_` or `-`, and `admin`, `local` and `_users` can't be used. A database is made by the first write to it, a read of one that isn't there finds it empty, and **`listDatabases`** replies with the `databases` there are. Users are not in a database, they are for the whole server.
- **`watch`** (optional `collection`, `pipeline` of `$match` stages run on each event, `resumeAfter`) turns the connection into a stream. The reply is `{"ok":true,"watching":true,"token":...}`, then one event per change, `{"op","db","coll","id","doc","token"}`, where `op` is `insert`, `update`, `replace`, `delete`, `drop`, `dropDatabase`, `createIndex` or `dropIndex`, and `doc` is the whole document after an insert, update or replace. It needs read on the collection, or on the database without one, and the database has to exist. `resumeAfter` takes a `token` and replays what the server still has after it (the last 10,000 changes or 64 MiB of them, kept while someone watches and for a minute after); tokens do not survive a restart. A client that falls 10,000 events or 64 MiB behind gets an error and is closed, and when one write (an `$out` or `$merge`) would put over 32 MiB of documents in events, the events after that leave out `doc` and have `"truncated":true`, and so does one that sends anything. Close the socket to stop.
- **Transactions** on one database: `{"cmd":"begin"}`, then ordinary `insert`, `update`, `delete`, `replace`, `findOneAnd...`, `find`, `get`, `count`, `distinct` and `aggregate` (without `$out` or `$merge`) on the same connection, then `{"cmd":"commit"}` or `{"cmd":"abort"}`. The reads see the transaction's own writes and nobody else sees them until the commit. They are checked as usual, one by one. The commit is optimistic: the transaction works on copies of the collections it uses, and if any of them was written to by someone else since the transaction first used it (even by a write that changed nothing), the commit fails with the code `conflict` and nothing is applied, so retry from `begin`. Otherwise all the writes go into the log as one record, so after a crash the log has all of them or none, and they are published to `watch` after that, in order. A failed write, a limit, or a collection that can't be copied ends the transaction (the reply has `"aborted":true`), a failed read does not. One transaction at a time on a connection. `createIndex`, `dropIndex`, `drop`, `compact`, `dropDatabase`, `$out`, `$merge`, `use`, `watch`, `listCollections` and the user commands are refused inside one. A transaction holds no lock between requests. It is aborted if the connection closes, or if it waits 30 seconds for its next request. It can have 10,000 writes and 64 MiB of requests, and can't use a collection of more than a million documents, or copy more than two million documents or use more than 100 collections in all (each over the limit ends it with `limit`). At the memory limit a commit that adds anything is refused.

Replies look like `{"ok":true,...}` or `{"ok":false,"error":"..."}`. The server listens on `127.0.0.1:7878`. Set `FERRITE_ADDR` or pass an address as the first argument to change that (`cargo run -- 0.0.0.0:9000`), and the argument wins if both are given. Data is in the directory named by `FERRITE_DATA` (default `ferrite_data` in the directory the server runs in): one log, `<name>.log`, for each database and `_users.log` for the users. A `ferrite.log` (or the file `FERRITE_LOG` names) from before there were databases is moved there on the first start as the database `default`, with its users, and kept as `ferrite.log.old`.

The second argument, or `FERRITE_SYNC` (which is what `/etc/ferrite/ferrite.conf` can set, and the argument wins if both are given), sets how the log reaches the disk:

- A number of milliseconds between fsyncs, 100 by default. A crash of the process loses nothing, but a power cut can lose the last 100 ms of writes.
- `group`: a write is only answered once it is on disk, and writes from different clients share one fsync. No acknowledged write is lost, and it gets faster the more clients write at once.
- `0`: fsync on every write. The same guarantee as `group`, but about 1.7k writes a second however many clients there are.

```
cargo run -- 127.0.0.1:7878 group
```

## Errors

A failed request gets `{"ok":false,"code":"...","error":"..."}`. The code says whose mistake it is, so a client doesn't have to read the message:

| code | meaning |
|---|---|
| `bad_request` | not valid JSON, or not shaped like a request: a missing field, an unknown command |
| `invalid` | well formed but can't be done: a bad operator, a field name with a `.`, `$inc` on a string |
| `duplicate` | an `_id` that is already taken |
| `unauthorized` | not logged in, or the wrong token |
| `limit` | too long, too deeply nested, or too many connections |
| `conflict` | a transaction found that someone else wrote to what it used, retry it from `begin` |
| `read_only` | a write sent to a follower, send it to the leader |
| `storage` | the disk or the log, not the client's doing. The reply doesn't say more, the cause is printed by the server |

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

A wrong token gets an error and the connection is closed. A client that doesn't log in within 10 seconds is dropped. An address that gets 5 logins wrong (a token or a password), each within a minute of the one before, can't log in for a minute after the last of them. Without TLS the token is sent as plain text, see below. The token logs in as an admin.

## Users

Users have a name, a password and a list of grants, and log in with SCRAM-SHA-256, so the password never goes over the connection and the server only keeps what it needs to check a proof of it. A grant is a database and a role, `{"db":"shop","role":"readWrite"}`, and `"db":"*"` is every database. Roles: `read` (find, get, count, aggregate, distinct, listCollections), `readWrite` (also insert, update, delete, createIndex, findOneAndUpdate, findOneAndDelete, replace, drop) and `admin` (also dropDatabase and compact). A request is checked against the database it is for: the strongest grant on that database, or on `*`, has to be at least what the request takes. `use` on a database with no grant is `unauthorized`, and `listDatabases` only lists the ones with a grant. The commands for the users (`createUser`, `updateUser`, `dropUser`, `users`) are for the whole server and take an `admin` grant on `*`, so an admin of one database can't make users. A user name is 1 to 64 letters, digits or `_ . - @`, a password 8 to 256 characters of ASCII (letters, digits, punctuation and spaces).

An admin on `*`, the token for the first one, manages them:

```
{"cmd":"createUser","user":"alice","password":"correct horse","grants":[{"db":"shop","role":"readWrite"},{"db":"logs","role":"read"}]}
{"cmd":"updateUser","user":"alice","password":"another one","grants":[{"db":"shop","role":"read"}]}
{"cmd":"dropUser","user":"alice"}
{"cmd":"users"}
```

A database in a grant follows the rules for database names, each can be there once, and the list can't be empty. `"role":"admin"` instead of `grants` is the shorthand for one grant on `*`, which is what a user was before grants, so older clients keep working. `users` lists the `grants` of each user, and also the `role` for a user whose only grant is on `*`. `updateUser` takes a password, grants (or a role) or both, and the grants it is given replace the old ones. The password of `createUser` and `updateUser` does cross the connection, so use TLS. The first user has to be an admin on `*`, and the last one can't lose that. Once there has been a user, every new connection has to log in, with the token or as a user, even if all the users are dropped again. A connection that was open before the first user was made has to log in at its next request. A connection of a user who is dropped, or given other grants, is closed at its next request, and the user logs in again to get the new ones. The token is not tied to a user, so it is not affected. A users log from before grants is read as one grant on `*` for each user, and is written in the new form when it is next rewritten.

A login is the two messages of SCRAM, in the `payload` of a command, the same strings as in RFC 5802 and RFC 7677 (no channel binding):

```
{"cmd":"scramStart","payload":"n,,n=alice,r=<client nonce>"}
{"cmd":"scramFinish","payload":"c=biws,r=<server nonce>,p=<proof>"}
```

The reply to the second one holds `v=<server signature>`, which a client should check. A wrong password, an unknown name and a wrong token all get `authentication failed` and the connection is closed. Passwords are ASCII only, so no SASLprep normalization is needed.

## TLS

Set a certificate and its key, both PEM files, and every connection has to use TLS:

```
export FERRITE_TLS_CERT=cert.pem
export FERRITE_TLS_KEY=key.pem
cargo run -- 0.0.0.0:7878
```

The key can't have a passphrase. Both variables have to be set together. Only TLS 1.3 is accepted, and a plain-text client gets an error from the TLS handshake and nothing else. A TLS failure that is not a plain-text client, such as a client certificate that is refused, is printed by the server, at most once a second. Clients check the certificate as usual, so it has to be for the name they connect to. To try it with a self-signed one:

```
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout key.pem -out cert.pem -days 30 -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost,IP:127.0.0.1"
openssl s_client -connect localhost:7878 -CAfile cert.pem -quiet
```

To require a certificate from clients too, give a PEM file of the authorities that sign them:

```
export FERRITE_TLS_CLIENT_CA=ca.pem
```

A client without a certificate from one of them is refused in the handshake. The token or the login is still needed after it. To refuse certificates that were revoked, also give a PEM file of certificate revocation lists (CRLs) from those authorities. Every client certificate then has to be covered by one of the lists, or it is refused:

```
export FERRITE_TLS_CRL=crl.pem
```

The files (certificate, key, client authorities and revocation lists) are looked at every 10 seconds, and when one changes, in its modified time or its length, they are all read again and used for new connections, so a renewal needs no restart. Connections that are open keep what they started with. If the files don't load together, which can be a renewal caught half way, the server tries once more after half a second, and then prints what is wrong and keeps using what it had loaded before.

The server prints a warning when a token is set, the address isn't a loopback one and there is no TLS, since the token then travels as plain text. 

## Binary wire

A connection can speak binary instead of JSON lines. It is the same requests and replies as documents, without the text. It isn't BSON, it is the encoding of the log, so a server can decode a request without parsing text. The client sends these four bytes first, once: `FE 66 72 31`. `FE` is never in UTF-8, so the server tells the two apart by the first byte. After that, every message in both directions is the length of the document as a `u32`, and then the document. All numbers are little endian.

A document is its count of fields as a `u32`, and then for each field its name and a value. A name and a string are their length as a `u32` and then their UTF-8 bytes. A value is a tag byte and then:

| tag | type | after the tag |
|---|---|---|
| 0 | null | nothing |
| 1, 2 | false, true | nothing |
| 3 | int | `i64` |
| 4 | float | `f64` |
| 5 | string | length, bytes |
| 6 | ObjectId | 12 bytes |
| 7 | array | count as a `u32`, then the values |
| 8 | document | a document |
| 9 | date | `i64`, milliseconds |

The commands and the replies are the ones in the examples above, as documents: `{"cmd": "find", "collection": "users", "filter": {...}}` is a document with those fields. A number is an int or a float as it is sent, so `limit` and `skip` have to be ints. The limits are the same as for JSON (a message of at most 16 MiB, and a million values, and 100 levels), and NaN and infinity are refused as they can't be written in JSON. The login with a token or with SCRAM is the same two or three messages. `nc` can't talk to it, but the same server takes JSON clients on the same port.

## Memory limit

The whole database lives in RAM. To keep it from growing until the system kills the process there is always a limit. Unless `FERRITE_MAX_MEMORY` says otherwise it is 70% of the memory of the machine (or of the cgroup limit, when the server runs under one, such as a container or a unit with `MemoryMax`), and never under 64 MB. It is printed at start (`memory limit 1433 MB`). To set it yourself, in megabytes, where `0` means no limit:

```
FERRITE_MAX_MEMORY=3000 cargo run
```

Where the memory can't be read (not Linux) there is no limit unless you give one. The size of the whole process is looked at every 100 ms (Linux only, it reads `/proc`). At the limit, `insert`, `update`, upserts and `createIndex` are refused with a `limit` error, and deletes still work. Writes are allowed again once the process is under nine tenths of the limit. A burst of writes can pass the limit by what it adds in 100 ms, so leave some room under what the machine has.

## Replication

One server can follow another: a copy that serves reads and takes no writes. Start it with the address of the leader and a login for it:

```
FERRITE_REPLICATE_FROM=leader.example.com:7878 \
FERRITE_REPLICATE_TOKEN=<the leader's token> \
FERRITE_DATA=/var/lib/ferrite cargo run
```

Instead of the token, `FERRITE_REPLICATE_USER` and `FERRITE_REPLICATE_PASSWORD` log in as a user, which has to have `admin` on `*` since it reads the users log as well. With no login the leader has to be open. If the leader uses TLS, `FERRITE_REPLICATE_TLS_CA` is the PEM file of the authority that signed its certificate (the host in `FERRITE_REPLICATE_FROM` has to be a name in the certificate), and `FERRITE_REPLICATE_TLS_CERT` and `FERRITE_REPLICATE_TLS_KEY` are the certificate the follower shows if the leader asks for client certificates.

The follower keeps its own data directory the same as the leader's, byte for byte. It asks the leader for every log (each database and `_users.log`) from where its own file ends, applies the records the leader sends the way a restart replays them, and appends them to its own log. So it is durable and restartable: after a restart or a lost connection it goes on from the end of its own files, and it tries again after 1 s, 2 s, 4 s and so on up to 30 s. Users and grants follow too, so the logins of the leader work on the follower. A transaction is one record in the log and arrives whole or not at all. A database dropped on the leader is dropped on the follower. A follower throws away what the leader doesn't have, so don't point one at the wrong server: databases and users it had of its own are deleted when it connects.

The follower answers reads (`find`, `get`, `count`, `aggregate` without `$out` or `$merge`, `watch`) and refuses everything else with `read_only`: writes, `compact`, `dropDatabase`, transactions and the user commands. It never compacts, since that would change its log. When the leader compacts a database the leader's log is a new file and the follower's place in it means nothing, so the follower starts that database again from the whole new log. The leader notices this two ways. While a follower is connected the log of a database has a generation that goes up with every compaction. When a follower reconnects, it sends the length of its log and the checksum of its last record, and the leader sends from there only if the same checksum ends a record at that length in its own file (one in 2^32 of rewritten logs could pass, and the follower throws out a log it can't apply and fetches it again). The same goes for a follower that is ahead of its leader, which happens when the leader lost the end of its log in a power cut. While the follower starts again, reads of that database see it empty or half there.

A leader keeps nothing for a follower in memory: it reads the log files up to what has been written, a megabyte at a time, with no lock on a collection, so a slow follower only slows itself down. A follower that doesn't read for 60 seconds is cut off, and it comes back from where it was. The leader sends a beat every second, and a follower that hears nothing for 10 seconds drops the connection and reconnects. The follower prints `following`, `caught up with`, `behind` (every 10 s while it has bytes to go) and `lost the leader` lines.

There is no failover. To promote a follower, stop it, remove `FERRITE_REPLICATE_FROM` from its environment and start it again: it opens the same data directory and is a leader, with whatever it had received. Anything the old leader wrote after that was not sent is not there. The other followers (and the old leader, if it comes back) have to be pointed at the new one, and they will start every log again that differs from it.

`{"cmd":"replicationStatus"}` (admin on `*`) gives `role`. On a leader it lists `followers` with `address`, `positions` (how far into each log it has been sent), `lagBytes` and `seconds` connected. On a follower it gives `leader`, `connected`, `lagBytes` (what the leader had that it has not applied, as of the last message) and `positions` (the length of each of its own logs). `{"cmd":"replicate","logs":{...}}` is what the follower sends, after it a binary stream that is not for clients to read.

## Limits

A request line can be at most 16 MiB, hold at most a million values, and nest at most 100 levels. A reply can be at most 64 MiB, and a `find` that is already over that stops and says so, so use `limit` to get fewer documents. The server takes at most 1000 connections at a time, and 100 from one IP address (an IPv6 address counts by its first 64 bits).

Time limits are deadlines, not timeouts that start over with every byte: a request has to arrive whole within 60 seconds of the last one being answered, and with a token the login has 10 seconds in all, however many lines or bytes are sent in them. Blank lines don't count as a request. A client that is too slow, or sends a line that is too long, is cut off. Anything else over a limit gets an error reply.

The first line on a connection has to start with `{`, or it has to be the four bytes that start the binary wire, or the connection is closed. That keeps a web page that is made to send HTTP to the port from having the body of its request run as commands.

## Dependencies

Three dependencies: `rustls` for TLS, `ring` for its crypto, which SCRAM also uses, and `regex` for `$regex`, which matches in time proportional to the text so no pattern can hang the server (patterns are limited to 4096 bytes and a compiled size of 1 MiB). The JSON parser and the log are written by hand. `rcgen` is used by the tests only, to make certificates.

## Development

```
cargo test
cargo run
```

## License

MIT
