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

## HTTP server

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

### HTTP API

| Method | Path | Description |
| --- | --- | --- |
| `GET` | `/health` | Health check |
| `GET` | `/v1` | List collections |
| `GET` | `/v1/{collection}` | List keys of a collection |
| `GET` | `/v1/{collection}/{key}` | Read a document |
| `PUT` | `/v1/{collection}/{key}` | Write a JSON document |
| `DELETE` | `/v1/{collection}/{key}` | Delete a document |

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

## Architecture

- `wal.log`: append-only log of every mutation, fsynced before it is applied.
- `snapshot.json`: compacted state written by `compact()`.
- On `open`, the snapshot is loaded and the WAL replayed on top of it.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

Licensed under either of:

- MIT License ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option.
