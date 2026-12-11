![MateoDB Banner](./assets/banner.png)

# MateoDB

A fast, modern, embeddable key-value database engine written in Rust, with durable
storage, JSON documents and an optional HTTP/JSON server.

[![Crates.io](https://img.shields.io/crates/v/mateodb.svg)](https://crates.io/crates/mateodb)
[![docs.rs](https://docs.rs/mateodb/badge.svg)](https://docs.rs/mateodb)
[![CI](https://github.com/MateoDev2012/mateodb/actions/workflows/ci.yml/badge.svg)](https://github.com/MateoDev2012/mateodb/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

## Overview

MateoDB is a lightweight database engine built around a simple, predictable API.
It stores JSON documents inside named collections and can run either embedded in
your process or as a small HTTP server that any language can talk to.

Highlights:

- **Durable storage**: every write is appended to a write-ahead log and fsynced.
- **Snapshots**: `compact()` folds the log into a snapshot and truncates the WAL.
- **JSON documents**: values are arbitrary JSON, organised in collections.
- **HTTP/JSON server**: optional bearer-token authentication.
- **Transactions**: snapshot, read-committed and serializable isolation with
  conflict detection.
- **SQL**: CREATE, INSERT, SELECT, UPDATE and DELETE over collections.
- **Secondary indexes**: B-tree indexes for SQL filters, persisted with
  checkpoints and maintained incrementally on writes.
- **Joins and aggregates**: INNER/LEFT JOIN, GROUP BY, COUNT/SUM/AVG/MIN/MAX.
- **Typed schemas**: INTEGER, REAL, TEXT, BOOLEAN and JSON columns with
  NOT NULL, UNIQUE, PRIMARY KEY, CHECK and REFERENCES constraints.
- **Rust client**: `Client` for the HTTP server.
- **Encryption at rest**: optional ChaCha20-Poly1305 with compressed snapshots.
- **TLS and permissions**: TLS termination and per-collection token permissions.
- **Thread-safe**: designed to be shared behind a read-write lock.
- **Zero unsafe code** and no external services required.

It is a good fit for Discord bots, small services, prototypes, local tools and
anything that needs simple persistent storage without running a full database.

## Installation

```sh
cargo add mateodb
```

Or manually in your `Cargo.toml`:

```toml
[dependencies]
mateodb = "0.2"
```

## Quick start (embedded)

```rust
use mateodb::MateoDB;
use serde_json::json;

fn main() -> mateodb::Result<()> {
    // Open (or create) a durable database in ./data.
    let mut db = MateoDB::open("./data")?;

    // Store a document.
    db.set("users", "123", json!({ "name": "Mateo", "balance": 100 }))?;

    // Read it back.
    if let Some(user) = db.get("users", "123") {
        println!("user: {user}");
    }

    // List keys and delete.
    println!("keys: {:?}", db.keys("users"));
    db.delete("users", "123")?;

    // Fold the WAL into a snapshot.
    db.compact()?;
    Ok(())
}
```

Need something ephemeral? Use `MateoDB::in_memory()`.

## Transactions

Writes can be grouped in a transaction. Nothing reaches the WAL until you commit,
and `rollback()` restores the previous state:

```rust
db.begin()?;
db.set("users", "1", json!({ "balance": 50 }))?;
db.delete("users", "2")?;

if everything_ok {
    db.commit()?;    // durably written as one atomic block
} else {
    db.rollback()?;  // discarded
}
```

The WAL frames each transaction between `tx_begin` and `tx_commit` records, so a
crash in the middle never leaves a half-applied transaction: on the next open,
unterminated transactions are ignored.

## SQL

MateoDB ships a small SQL layer over collections:

```rust
use mateodb::MateoDB;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = MateoDB::open("./data")?;
    db.execute("CREATE TABLE users (id, name, age)")?;
    db.execute("INSERT INTO users (id, name, age) VALUES ('1', 'Mateo', 20)")?;

    let result = db.execute(
        "SELECT name, age FROM users WHERE age >= 18 ORDER BY age DESC LIMIT 10",
    )?;
    println!("{result:?}");

    db.execute("UPDATE users SET age = 21 WHERE id = '1'")?;
    db.execute("DELETE FROM users WHERE age < 18")?;
    Ok(())
}
```

Supported: `CREATE TABLE` (typed columns and constraints), `INSERT INTO ...
VALUES`, `SELECT` with `WHERE`/`AND`/`OR`, `INNER JOIN`, `LEFT JOIN`, `RIGHT JOIN`, `FULL JOIN`,
`GROUP BY`, `HAVING`, aggregate functions (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`),
`ORDER BY`, `LIMIT`/`OFFSET`, `BETWEEN`, `LIKE`, `IN`, `DISTINCT`,
`UPDATE ... SET` and `DELETE FROM`.

Multi-row `INSERT INTO ... VALUES (...), (...)` and
`INSERT INTO ... SELECT ...` for copying rows between tables.

`RETURNING` on `INSERT`, `UPDATE` and `DELETE` to get the affected rows back.

Table aliases (`FROM users u`, `JOIN orders o ON ...`) and aggregate
`FILTER (WHERE ...)`.

Column `DEFAULT` values, `INSERT ... DEFAULT VALUES` and
`ALTER TABLE ... ALTER COLUMN ... SET/DROP DEFAULT`.

`SELECT` without `FROM` for constant expressions (`SELECT 1 AS one`).

`execute_script` runs multiple ';'-separated statements, and
`EXPLAIN ANALYZE` executes a statement and reports rows plus elapsed time.

Column types: `INTEGER`, `REAL`, `TEXT`, `BOOLEAN`, `JSON`, `DECIMAL`,
`DATE`, `TIMESTAMP`, `JSONB` and `ARRAY`.

Scalar functions (plus `CURRENT_DATE`, `CURRENT_TIMESTAMP` and `NOW()`): `LOWER`, `UPPER`, `LENGTH`, `COALESCE`, `NULLIF`, `ABS` and `ROUND`.

`CASE WHEN ... THEN ... ELSE ... END` expressions in projections.

`UPDATE ... SET col = other.col FROM other WHERE ...` and
`DELETE FROM t USING other WHERE ...`, plus column-to-column comparisons.

Multi-column `GROUP BY a, b`, multi-column `ORDER BY a, b [NULLS FIRST|LAST]`,
`COUNT(DISTINCT col)` and other aggregate `DISTINCT` modifiers,
`CREATE TABLE ... AS SELECT ...` and `ALTER TABLE ... RENAME TO ...`.

Upserts: `INSERT ... ON CONFLICT (col) DO NOTHING | DO UPDATE SET ...`.

Set operations: `UNION`, `UNION ALL`, `INTERSECT` and `EXCEPT`.

Subqueries in `WHERE`: `IN (SELECT ...)` and `[NOT] EXISTS (SELECT ...)`.

Common table expressions (`WITH name AS (SELECT ...)`, including chained CTEs).

Window functions: `ROW_NUMBER`, `RANK`, `DENSE_RANK` and aggregates with
`OVER (PARTITION BY ... ORDER BY ...)`.

Views: `CREATE VIEW name AS SELECT ...`, usable in `FROM`/`JOIN`, and `DROP VIEW`.

Column aliases with `AS` (`SELECT name AS username, SUM(amount) AS total`).

`VACUUM` to checkpoint the store, and DDL/indexes with `IF [NOT] EXISTS`, `ALTER TABLE ... DROP/RENAME COLUMN`,
`SHOW TABLES/INDEXES/VIEWS`, `DESCRIBE table`): `DROP TABLE`, `ALTER TABLE ... ADD COLUMN`, `TRUNCATE`,
`CREATE [UNIQUE] INDEX name ON table (column, ...)`, `DROP INDEX` and
`EXPLAIN <statement>` to see the chosen plan.

Transaction control is available in SQL too: `BEGIN`, `COMMIT`, `ROLLBACK`,
`SAVEPOINT name`, `RELEASE SAVEPOINT name` and `ROLLBACK TO SAVEPOINT name`.

```sql
CREATE TABLE users (id TEXT PRIMARY KEY, age INTEGER NOT NULL CHECK (age >= 0));
CREATE TABLE orders (id TEXT PRIMARY KEY, user_id TEXT REFERENCES users(id), total REAL);

SELECT users.id, COUNT(*), SUM(orders.total)
FROM users LEFT JOIN orders ON users.id = orders.user_id
GROUP BY users.id
ORDER BY users.id;
```

Filters on a single indexed column are answered through a B-tree index; more
complex filters fall back to a scan.

## Rust client

```rust
use mateodb::Client;
use serde_json::json;

fn main() -> mateodb::Result<()> {
    let client = Client::new("127.0.0.1:7700").with_token("secret");
    client.put("users", "1", &json!({ "name": "Mateo" }))?;
    let user = client.get("users", "1")?;
    let rows = client.sql("SELECT * FROM users")?;
    println!("{user} {rows}");
    Ok(())
}
```

## HTTP server

The crate ships the `mateodb-server` binary:

```sh
cargo run --bin mateodb-server -- --data ./data --addr 127.0.0.1:7700 --token secret
```

| Flag | Environment variable | Default |
| --- | --- | --- |
| `--addr` | `MATEODB_ADDR` | `127.0.0.1:7700` |
| `--data` | `MATEODB_DATA` | `mateodb-data` |
| `--token` | `MATEODB_TOKEN` | none (auth disabled) |
| `--pg-addr` | `MATEODB_PG_ADDR` | none (PostgreSQL protocol disabled) |

### PostgreSQL wire protocol

With `--pg-addr 127.0.0.1:5432` the server also speaks the PostgreSQL simple
query protocol, so standard clients can connect (`psql -h 127.0.0.1 -p 5432`).
Supported today: startup, optional cleartext password authentication (the
`--token` value), `Query`, `Sync`/`Flush` and `Terminate`; results are
returned in text format. The extended query protocol, binary formats and
prepared statements are not implemented yet.

### HTTP API

| Method | Path | Description |
| --- | --- | --- |
| `GET` | `/health` | Health check |
| `GET` | `/v1` | List collections |
| `GET` | `/v1/{collection}?prefix=&limit=&offset=` | List keys of a collection (filtered and paginated) |
| `GET` | `/v1/{collection}/{key}` | Read a document |
| `PUT` | `/v1/{collection}/{key}` | Write a JSON document |
| `DELETE` | `/v1/{collection}/{key}` | Delete a document |
| `POST` | `/v1/sql` | Run one SQL statement (`{"query": "..."}`) |
| `POST` | `/v1/tx/begin` | Start a session transaction |
| `POST` | `/v1/tx/commit` | Commit the session transaction |
| `POST` | `/v1/tx/rollback` | Roll back the session transaction |

Session transactions: `begin` returns a transaction id. Send it as
`X-Transaction-Id` on every request that belongs to the transaction. While one
transaction is open, other sessions wait (up to 30 seconds) instead of seeing
uncommitted data.

When a token is configured, every request must include
`Authorization: Bearer <token>`.

```sh
curl -X PUT http://127.0.0.1:7700/v1/users/123 \
  -H "Authorization: Bearer secret" \
  -H "Content-Type: application/json" \
  -d '{"name": "Mateo", "balance": 100}'

curl http://127.0.0.1:7700/v1/users/123 -H "Authorization: Bearer secret"
curl http://127.0.0.1:7700/v1/users -H "Authorization: Bearer secret"
curl -X DELETE http://127.0.0.1:7700/v1/users/123 -H "Authorization: Bearer secret"
```

## Storing Discord bot data

Because the server speaks plain HTTP/JSON, any bot can use it. Example in Python:

```python
import requests

API = "http://127.0.0.1:7700"
HEADERS = {"Authorization": "Bearer secret"}

def save_user(user_id: str, data: dict) -> None:
    requests.put(f"{API}/v1/users/{user_id}", json=data, headers=HEADERS)

def get_user(user_id: str) -> dict | None:
    response = requests.get(f"{API}/v1/users/{user_id}", headers=HEADERS)
    return response.json() if response.ok else None

save_user("42", {"discord_id": "42", "balance": 100, "warnings": 0})
print(get_user("42"))
```

A Rust example is included: `cargo run --example discord_bot`.

## Encryption at rest

Set a 32-byte key as 64 hex characters and every WAL record and snapshot is
sealed with ChaCha20-Poly1305; snapshots are gzip-compressed before encryption.

```sh
$env:MATEODB_KEY = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
```

From Rust use `MateoDB::open_with_key("./data", key)` or
`MateoDB::open_from_env("./data")`. The server and CLI honour `MATEODB_KEY`.

## TLS and permissions

```sh
$env:MATEODB_TLS_P12 = "server.p12"      # PKCS#12 certificate + key
$env:MATEODB_TLS_PASSWORD = "change-me"
$env:MATEODB_USERS = "users.json"
```

`users.json`:

```json
{
  "tokens": {
    "admin-token": { "admin": true },
    "bot-token": { "read": ["users", "guilds"], "write": ["users"] }
  }
}
```

A token can only touch the collections it is granted; `admin` bypasses the
check. Without `MATEODB_USERS`, the single `--token` mode is used.

## Metrics

The server exposes Prometheus-style counters:

```sh
curl http://127.0.0.1:7700/metrics -H "Authorization: Bearer secret"
```

Includes requests, errors, SQL queries and whether a transaction is open.

## Admin CLI

```sh
mateodb-cli info    --data ./data
mateodb-cli check   --data ./data
mateodb-cli compact --data ./data
mateodb-cli backup  --data ./data --out backup.json
mateodb-cli restore --data ./data --from backup.json
```

## Clients

- Rust: `mateodb::Client` (in this crate), with transaction helpers
  (`begin`, `commit`, `rollback`, `get_in`, `put_in`, `delete_in`).
- Python: `clients/python/mateodb.py` (standard library only).
- JavaScript: `clients/js/mateodb.js` (fetch-based, ESM).

## Architecture

- `wal.log`: append-only log of every mutation, fsynced before it is applied.
- `snapshot.json`: compacted state written by `compact()`.
- On `open`, the snapshot is loaded and the WAL replayed on top of it.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo run --release --example bench
```

## License

Licensed under either of:

- MIT License ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option.
