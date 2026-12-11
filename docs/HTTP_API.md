# MateoDB HTTP API

Complete reference for the HTTP/JSON interface exposed by the MateoDB server
(`src/server.rs`, `src/client.rs`, `src/bin/mateodb-server.rs`).

- [Running the server](#running-the-server)
- [Authentication](#authentication)
- [TLS](#tls)
- [Conventions](#conventions)
- [Endpoints](#endpoints)
  - [GET /health](#get-health)
  - [GET /metrics](#get-metrics)
  - [GET /](#get-)
  - [GET /v1](#get-v1)
  - [GET /v1/{collection}](#get-v1collection)
  - [GET /v1/{collection}/{key}](#get-v1collectionkey)
  - [PUT /v1/{collection}/{key}](#put-v1collectionkey)
  - [DELETE /v1/{collection}/{key}](#delete-v1collectionkey)
  - [POST /v1/sql](#post-v1sql)
  - [POST /v1/tx/begin](#post-v1txbegin)
  - [POST /v1/tx/commit](#post-v1txcommit)
  - [POST /v1/tx/rollback](#post-v1txrollback)
- [Transaction sessions](#transaction-sessions)
- [Error responses](#error-responses)
- [Limits and timeouts](#limits-and-timeouts)
- [Rust client](#rust-client)

## Running the server

The binary is `mateodb-server`.

```text
mateodb-server [--addr ADDR] [--data DIR] [--token TOKEN]
```

| Flag | Meaning | Default |
| --- | --- | --- |
| `--addr ADDR` | Address to bind, for example `127.0.0.1:7700` | `127.0.0.1:7700` |
| `--data DIR` | Directory holding the durable database files | `mateodb-data` |
| `--token TOKEN` | Bearer token required on every request | none (open server) |
| `--help`, `-h` | Print usage and exit | |

Unknown arguments print `unknown argument: <arg>` and exit with a failure code.

### Environment variables

| Variable | Meaning |
| --- | --- |
| `MATEODB_ADDR` | Same as `--addr` |
| `MATEODB_DATA` | Same as `--data` |
| `MATEODB_TOKEN` | Same as `--token` |
| `MATEODB_USERS` | Path to a JSON permission file (see [Authentication](#authentication)) |
| `MATEODB_TLS_P12` | Path to a PKCS#12 (`.p12`/`.pfx`) file with certificate and key |
| `MATEODB_TLS_PASSWORD` | Password for the PKCS#12 file (default: empty) |

Environment variables are read first and command-line flags override
`MATEODB_ADDR`, `MATEODB_DATA` and `MATEODB_TOKEN`. `MATEODB_USERS` and the
TLS variables have no flags and are read when the server starts.

Example:

```bash
MATEODB_TOKEN=secret mateodb-server --addr 0.0.0.0:7700 --data ./mateodb-data
```

At startup the server prints the listening address, the data directory, and
whether bearer-token authentication is enabled.

## Authentication

Every request may be protected by a bearer token sent in the header:

```http
Authorization: Bearer <token>
```

There are two modes.

### 1. Single token

Set `--token` or `MATEODB_TOKEN`. Every request must send that exact token,
including `/health` and `/metrics`. A missing or wrong token gets
`401 {"error":"unauthorized"}`.

```bash
curl -H "Authorization: Bearer secret" http://127.0.0.1:7700/health
```

### 2. Permission file (`MATEODB_USERS`)

`MATEODB_USERS` points to a JSON file describing multiple tokens and their
permissions:

```json
{
  "tokens": {
    "admin-token": { "admin": true },
    "bot-token": { "read": ["users"], "write": ["users", "guilds"] }
  }
}
```

- `admin: true` grants full access to every endpoint and collection.
- `read` lists collections that may be read.
- `write` lists collections that may be read and written.
- A token that is not listed, or no token at all, gets `401`.
- Accessing a collection without permission gets `403 {"error":"forbidden"}`.

Permission checks apply to document routes (`/v1/{collection}[/{key}]`) and
distinguish reads (`GET`) from writes (`PUT`, `POST`, `DELETE`). The `/health`,
`/metrics`, `/`, `/v1`, `/v1/sql` and `/v1/tx/*` routes require a valid token but
are not restricted per collection.

If `MATEODB_USERS` contains a non-empty `tokens` object it takes precedence over
a single `--token`/`MATEODB_TOKEN` value. If the file contains no tokens, the
single-token mode applies.

## TLS

Set `MATEODB_TLS_P12` to a PKCS#12 identity file (certificate plus private key)
and `MATEODB_TLS_PASSWORD` to its password. The server then serves HTTPS on the
same address; use `https://` in clients and `curl` (with `--cacert` for a
self-signed certificate). If the identity cannot be loaded the server exits with
an error.

## Conventions

- HTTP/1.1 over TCP, one request per connection. Responses send
  `Connection: close`.
- Request bodies must be sent with `Content-Length`; chunked transfer encoding
  is not supported.
- Path segments and query values are percent-decoded (`%XX`); encode
  collection names, keys and prefixes that contain `/`, spaces or other special
  characters.
- JSON request bodies are expected for `PUT /v1/{collection}/{key}` and
  `POST /v1/sql`.
- Base URL in the examples: `http://127.0.0.1:7700`.

## Endpoints

### GET /health

Liveness check. Returns `200`:

```bash
curl http://127.0.0.1:7700/health
```

```json
{ "status": "ok" }
```

### GET /metrics

Prometheus text exposition (`Content-Type: text/plain; version=0.0.4`),
status `200`:

```bash
curl http://127.0.0.1:7700/metrics
```

```text
# HELP mateodb_requests_total Total HTTP requests.
# TYPE mateodb_requests_total counter
mateodb_requests_total 12
# HELP mateodb_errors_total HTTP responses with status >= 400.
# TYPE mateodb_errors_total counter
mateodb_errors_total 1
# HELP mateodb_sql_queries_total SQL statements executed.
# TYPE mateodb_sql_queries_total counter
mateodb_sql_queries_total 3
# HELP mateodb_open_transactions Whether a transaction is open.
# TYPE mateodb_open_transactions gauge
mateodb_open_transactions 0
```

### GET /

Server information, status `200`:

```bash
curl http://127.0.0.1:7700/
```

```json
{ "name": "MateoDB", "version": "0.1.0" }
```

### GET /v1

List all collections, status `200`:

```bash
curl http://127.0.0.1:7700/v1
```

```json
{ "collections": ["users", "guilds"] }
```

### GET /v1/{collection}

List the keys of a collection, status `200`.

Query parameters:

| Parameter | Meaning |
| --- | --- |
| `prefix` | Keep only keys starting with this string |
| `limit` | Maximum number of keys returned |
| `offset` | Number of keys to skip (default `0`) |

`total` is the number of keys after the `prefix` filter and before
`offset`/`limit` are applied.

```bash
curl "http://127.0.0.1:7700/v1/users?prefix=user:&limit=2&offset=1"
```

```json
{ "collection": "users", "keys": ["user:2", "user:3"], "total": 5 }
```

### GET /v1/{collection}/{key}

Read one document, status `200` with the stored JSON:

```bash
curl http://127.0.0.1:7700/v1/users/1
```

```json
{ "name": "Mateo" }
```

Missing key: `404 {"error":"not found"}`.

### PUT /v1/{collection}/{key}

Create or replace a document. The body is any JSON value.

```bash
curl -X PUT http://127.0.0.1:7700/v1/users/1 \
  -H "Content-Type: application/json" \
  -d '{"name":"Mateo"}'
```

```json
{ "ok": true }
```

- `400 {"error":"invalid JSON: ..."}` when the body is not valid JSON.
- `500` when the storage layer fails.

### DELETE /v1/{collection}/{key}

Delete a document.

```bash
curl -X DELETE http://127.0.0.1:7700/v1/users/1
```

```json
{ "deleted": true }
```

`deleted` is `false` when the key did not exist. `500` on storage errors.

### POST /v1/sql

Execute one SQL statement. Body:

```json
{ "query": "SELECT name FROM users WHERE id = '1'" }
```

```bash
curl -X POST http://127.0.0.1:7700/v1/sql \
  -H "Content-Type: application/json" \
  -d '{"query":"SELECT name FROM users WHERE id = '"'"'1'"'"'"}'
```

```json
{ "rows": [{ "name": "Mateo" }] }
```

The response is the JSON form of the statement result (for example `rows` for
`SELECT`). Errors:

- `400 {"error":"invalid JSON: ..."}` for a malformed body.
- `400 {"error":"missing query field"}` when `query` is absent.
- `400 {"error":"<SQL error>"}` when the statement is rejected.

Each request counts toward `mateodb_sql_queries_total`.

### POST /v1/tx/begin

Start a transaction, status `200`:

```bash
curl -X POST http://127.0.0.1:7700/v1/tx/begin
```

```json
{ "transaction": "tx-12345-1700000000000000000" }
```

- `409 {"error":"a transaction is already in progress"}` if one is already open.
- `500` if the storage layer cannot begin.

### POST /v1/tx/commit

Commit the open transaction. Send its id in `X-Transaction-Id`:

```bash
curl -X POST http://127.0.0.1:7700/v1/tx/commit \
  -H "X-Transaction-Id: tx-12345-1700000000000000000"
```

```json
{ "ok": true }
```

- `409 {"error":"no transaction for this session"}` when the id does not own the open transaction.
- `409 {"error":"<message>"}` when the commit itself fails (the transaction stays open).

### POST /v1/tx/rollback

Discard the open transaction. Send its id in `X-Transaction-Id`:

```bash
curl -X POST http://127.0.0.1:7700/v1/tx/rollback \
  -H "X-Transaction-Id: tx-12345-1700000000000000000"
```

```json
{ "ok": true }
```

`409` when the id does not own the open transaction or the rollback fails.

## Transaction sessions

Only one transaction can be open at a time for the whole server.

1. `POST /v1/tx/begin` returns a transaction id.
2. Send `X-Transaction-Id: <id>` on document requests (`GET`, `PUT`,
   `DELETE` on `/v1/{collection}/{key}`) to read and write inside the
   transaction. Uncommitted writes are visible only to requests carrying the
   same id.
3. Finish with `POST /v1/tx/commit` or `POST /v1/tx/rollback`, again with the
   same header.

While a transaction is open, a request **without** the matching
`X-Transaction-Id` waits until the transaction finishes. If it does not finish
within 30 seconds it gets `409 {"error":"another transaction is in progress"}`.
Requests with the matching id run concurrently.

```bash
TX=$(curl -s -X POST http://127.0.0.1:7700/v1/tx/begin | sed 's/.*"transaction":"\([^"]*\)".*/\1/')

curl -X PUT http://127.0.0.1:7700/v1/users/1 \
  -H "X-Transaction-Id: $TX" -d '{"name":"Mateo"}'

curl -X POST http://127.0.0.1:7700/v1/tx/commit -H "X-Transaction-Id: $TX"
```

## Error responses

Errors are JSON with a single `error` field:

```json
{ "error": "not found" }
```

| Status | When |
| --- | --- |
| 400 | Invalid JSON body, missing `query`, or SQL error |
| 401 | Missing or invalid bearer token |
| 403 | Token lacks permission for the collection |
| 404 | Unknown route, or document key does not exist |
| 409 | Transaction conflict (already open, wrong session, commit/rollback failure, wait timeout) |
| 413 | Request body larger than 8 MiB |
| 500 | Storage-layer failure |
| 503 | More than 256 concurrent connections (`{"error":"server busy"}`) |

## Limits and timeouts

| Limit | Value |
| --- | --- |
| Maximum request body | 8 MiB (`8 * 1024 * 1024` bytes); larger bodies get `413` before being read |
| Maximum concurrent connections | 256; extra connections get `503` |
| Socket read timeout | 30 seconds per connection |
| Socket write timeout | 30 seconds per connection |
| Transaction wait | 30 seconds before `409` |
| HTTP version | HTTP/1.1, `Connection: close` (no keep-alive) |
| Transfer encoding | `Content-Length` only, no chunked bodies |

## Rust client

`mateodb::Client` in `src/client.rs` wraps the API:

```rust
use mateodb::Client;
use serde_json::json;

let client = Client::new("127.0.0.1:7700").with_token("secret");
client.health()?;
client.put("users", "1", &json!({ "name": "Mateo" }))?;
let doc = client.get("users", "1")?;
client.sql("SELECT name FROM users WHERE id = '1'")?;

let tx = client.begin()?;
let id = tx["transaction"].as_str().unwrap();
client.put_in(id, "users", "2", &json!({ "name": "Ana" }))?;
client.commit(id)?;
```

Methods: `health`, `collections`, `keys`, `keys_page`, `keys_prefix`,
`get`, `put`, `delete`, `sql`, `begin`, `commit`, `rollback`, `get_in`,
`put_in`, `delete_in`. HTTP errors are returned as `MateoDBError::Remote`
with the status code and the server's `error` message.
