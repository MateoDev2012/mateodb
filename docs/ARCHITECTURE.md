# MateoDB Architecture

MateoDB is a small embedded JSON-document database written in Rust, with a SQL
front end and an HTTP/JSON server. It is organised as three cooperating layers
that share one storage engine:

```
+---------------------------------------------------------------+
|  Server layer      src/server.rs                              |
|  HTTP/1.1 + JSON, auth, transaction gate, metrics              |
+---------------------------------------------------------------+
|  SQL layer         src/sql.rs, src/index.rs                   |
|  tokenizer -> parser -> AST -> executor -> query planner       |
+---------------------------------------------------------------+
|  Storage layer     src/store.rs, src/pager.rs, src/buffer.rs   |
|  collections, WAL, snapshots, page store, buffer pool          |
+---------------------------------------------------------------+
```

The storage layer is independent of SQL and HTTP. The SQL layer is a thin
interpreter over the storage API, and the server layer serialises access to a
single `MateoDB` instance behind a read/write lock.

---

## 1. Storage layer

### 1.1 Pages and the buffer pool (`src/buffer.rs`)

The data file is an array of fixed-size pages:

- `PAGE_SIZE = 4096` bytes.
- `PageId(u64)` identifies a page by its index in the file.

`DiskManager` owns the file handle and the page count. It reads and writes
whole pages with `seek` + `read_exact`/`write_all`, and fsyncs after every page
write. New pages are appended as zeroed pages.

`BufferPool` caches up to `capacity` pages in memory:

```
BufferPool
  disk   : DiskManager
  frames : [ Frame; capacity ]
  clock  : u64                      // logical timestamp for LRU
Frame
  page_id   : Option<PageId>
  data      : [u8; 4096]
  dirty     : bool
  pin_count : usize
  last_used : u64
```

- `fetch_page` loads a page (if needed) and increments its pin count.
- `fetch_page_mut` does the same but also marks the frame dirty.
- `unpin_page` decrements the pin count and optionally marks dirty.
- `flush_page` / `flush_all` write dirty frames back to disk.
- `evict` prefers an empty frame; otherwise it picks the unpinned frame with the
  smallest `last_used` value (least recently used), writing it back first if it
  is dirty. If every frame is pinned, allocation fails with an I/O error.

Pinning guarantees that a page in use is never evicted, which is what makes
the page-chain traversal in the next layer safe.

### 1.2 Page-chained blob storage (`src/pager.rs`)

`PageStore` stores variable-length byte blobs (snapshots) across a chain of
pages on top of the buffer pool.

Each page has a 12-byte header followed by payload:

```
 0        8        12                     4096
 +--------+--------+----------------------+
 | next   | length | payload ...          |
 | u64 LE | u32 LE | up to 4084 bytes     |
 +--------+--------+----------------------+
   next = u64::MAX ("NONE_PAGE") ends the chain
```

- `write_blob` splits the input into `PAGE_SIZE - 12` byte chunks, allocates one
  page per chunk (at least one page, even for an empty blob), links them, and
  returns the head page id.
- `read_blob` walks the chain, validating the stored length against the chunk
  capacity, and concatenates the payloads.
- `free_blob` walks the chain and pushes every page onto an in-session free
  list, which `allocate_page` reuses before asking the buffer pool for new
  pages.

The free list is not persisted: it only speeds up reuse within one process.

### 1.3 Collections and the durable store (`src/store.rs`)

`MateoDB` is a map of collections, each a map from string key to arbitrary
JSON value:

```
collections : HashMap<String, HashMap<String, Value>>
```

A collection behaves like a table of documents keyed by a string. Values are
untyped JSON at this layer; typing is imposed by the SQL layer.

#### Write-ahead log

Every mutation is appended to a WAL before it is applied in memory. Durability
comes from `write_all` followed by `sync_data` (fsync).

- WAL files are named `wal-000001.log`, `wal-000002.log`, ...
- `wal_segment_bytes` (default 1 MiB): when the active segment reaches this
  size, `maybe_rotate` opens the next numbered segment and switches to it.
- Records are one JSON object per line. A mutation record is
  `{"op":"set"|"delete","collection":...,"key":...,"value":...}`.
- A transaction is written as `tx_begin`, the buffered records, and
  `tx_commit` in a single write followed by one fsync.
- `checkpoint_bytes` (default 8 MiB): after a write, if the total size of
  all WAL segments reaches this threshold, `maybe_checkpoint` triggers
  `compact`. `wal_segment_bytes`, `checkpoint_bytes` and the checkpoint page
  pool size are configurable through [`StorageOptions`] (see
  `MateoDB::open_with_options`), and `MateoDB::storage_stats` reports the
  current WAL and snapshot sizes.

On open, `replay` reads the segments in sorted order:

- `tx_begin` starts a pending buffer; following records are collected;
  `tx_commit` applies them atomically.
- Records outside a transaction are applied immediately.
- An unterminated transaction at the end of the log is discarded.
- A partial trailing line (a crash during a write) is ignored.
- A malformed complete line is reported as `MateoDBError::Corrupt`, including
  the file and line number.

```
open(dir)
  -> read snapshot manifest, load base blob, decode snapshot
  -> apply every checkpoint delta listed in the manifest, in order
  -> find WAL segments (sorted), open the last one for append
  -> replay every segment on top of the snapshot + deltas
```

#### Snapshots, manifest and copy-on-write rotation

`compact()` folds the in-memory state into a new snapshot and truncates the
WAL. It is rejected while a transaction is open.

1. Read the previous manifest to obtain `seq` (default 1, else `seq + 1`).
2. Encode `{"collections": ..., "indexes": [...]}` (see section 1.4):
   the built secondary indexes travel with the snapshot.
3. Write the blob into `snapshot-{seq}.pages.tmp` through a `PageStore`.
4. `fs::rename` the temporary file to `snapshot-{seq}.pages` (atomic on the same
   filesystem).
5. Write `snapshot.meta.tmp` containing
   `{"file":..., "head":..., "seq":..., "format":3, "deltas":[]}` and rename
   it to `snapshot.meta`.
6. Delete every other `snapshot-*.pages` file.
7. Close the WAL, delete all WAL segments, and open a fresh `wal-000001.log`.

Because the data file and the manifest are each published with a rename, a
crash leaves either the old or the new snapshot visible, never a half-written
one. The old snapshot is only deleted after the new manifest is in place. This
is the copy-on-write rotation of the durable state.

On open, the manifest is authoritative: it provides the snapshot file name and
the head page. A legacy `snapshot.json` is still read when no manifest exists.
Leftover `snapshot.meta.tmp` / `snapshot-*.pages.tmp` files from an interrupted
checkpoint are deleted: the manifest never references them. Page chains are
validated while reading (length bounds and loop detection), so a corrupted
snapshot fails with `MateoDBError::Io` instead of hanging or panicking.

#### Incremental checkpoints

When the WAL reaches `checkpoint_bytes` and a base snapshot already exists,
`maybe_checkpoint` folds the log into a **delta** instead of rewriting the
whole snapshot:

1. Read the WAL segments and flatten committed transactions into their
   mutation records (`wal_records`).
2. Encode `{"format":3,"records":[...]}` (compressed/encrypted like any
   snapshot) and append it to the **active snapshot file** through a
   `PageStore`.
3. Atomically rewrite `snapshot.meta` keeping the base `head` and appending
   the new delta page id to `deltas`.
4. Truncate the WAL.

On open, the base snapshot is loaded and every delta is replayed in order
before the remaining WAL, so the state is exactly the same as a full replay.
Re-applying a record is harmless (sets and deletes are idempotent), which makes
the sequence crash safe: if the process dies after step 3 but before step 4,
the WAL records are simply applied twice on the next open.

Deltas accumulate in the same file until `MAX_CHECKPOINT_DELTAS` (16) is
reached; the next checkpoint then runs a full `compact()`, which rewrites the
base, resets `deltas`, rotates the file and reclaims the space of the old
pages.

#### Format versioning

`SNAPSHOT_FORMAT_VERSION` is the format written by this build (currently
`3`: an explicit `format` field, persisted secondary indexes and checkpoint
deltas). The manifest, the base snapshot and each delta carry it. A payload or
manifest without a `format` field is treated as version 1 and still loads; a
version newer than the supported one is rejected with `MateoDBError::Format`
instead of being misread.

#### Snapshot encode/decode

`encode_snapshot`:

- Without a key: the raw JSON bytes of the snapshot.
- With a key: `"MDB1" || hex(ChaCha20Poly1305(gzip(JSON)))`.

`decode_snapshot` checks the `MDB1` magic. If present it hex-decodes,
decrypts (12-byte random nonce prepended to the ciphertext) and gunzips; if not,
it returns the bytes unchanged and they are parsed as JSON.

When a key is configured, WAL records are also sealed: each line becomes
`{"enc":"<hex nonce || ciphertext>"}` instead of plaintext JSON. Replay
decrypts each record before interpreting it. A wrong key or corrupted data
fails with `MateoDBError::Crypto`. Keys are 32 bytes, supplied directly or as
64 hex characters via `MATEODB_KEY`.

---

## 2. Transactions

Transactions are managed inside `MateoDB` and are available to SQL
(`BEGIN`, `COMMIT`, `ROLLBACK`, savepoint statements) and HTTP
(`/v1/tx/*`).

Multi-version concurrency control (MVCC) backs both isolation levels and the
durable state:

```
collections : HashMap<collection, HashMap<key, Vec<Version>>>
Version     : { seq: u64, value: Option<Value> }   // None = deletion tombstone

ActiveTransaction
  start_seq : commit sequence visible at begin   (Snapshot / Serializable)
  writes    : HashMap<collection, HashMap<key, Option<Value>>>
  records   : Vec<Value>                 // WAL records in order
  savepoints: Vec<Savepoint>
  level     : IsolationLevel
```

Version chains are sorted by `seq`. Every committed change (a single write or
a whole transaction, which commits at one sequence) appends a version, and
readers resolve the newest version with `seq <= read_seq`. No collection is
copied when a transaction starts.

Two isolation levels exist:

- **Snapshot** (default): `begin` remembers `commit_seq` as `start_seq`.
  Reads resolve at `start_seq`, so they see the state at begin plus the
  transaction's own writes (repeatable read).
- **ReadCommitted**: reads resolve at the latest `commit_seq` plus the
  transaction's own writes.
- **Serializable**: like Snapshot, but the transaction also records every
  collection it reads and the commit fails with
  `MateoDBError::SerializationConflict` if another transaction wrote one of
  them after `start_seq` (optimistic serializable isolation, including
  phantom protection at collection granularity).

During a transaction, `set`/`delete` only update `writes` and `records`;
nothing touches the WAL or the committed collections. Reads (`get`, `keys`,
`entries`, `len`, `collections`) merge the visible base with the pending
writes, so the transaction sees its own changes.

**Write-conflict detection** happens at commit for Snapshot isolation: for
every key the transaction touched, the value at `commit_seq` must equal the
value at `start_seq`. If another writer changed it in the meantime, commit
fails with `MateoDBError::Conflict { collection, key }`.

Commit then:

1. Writes `tx_begin`, all buffered records, and `tx_commit` to the WAL in one
   write, followed by fsync.
2. Appends one version per written key at the next sequence, then advances
   `commit_seq` (all changes become visible atomically).
3. Updates every cached secondary index of the touched rows (remove the old
   entry, insert the new one).
4. Vacuums obsolete versions and runs the checkpoint check.

Rollback drops the transaction and vacuums obsolete versions.

**VACUUM / version garbage collection.** `vacuum_versions` keeps, per key, the
newest version at or below the oldest sequence any reader can need (the open
Snapshot transaction's `start_seq`, or the latest commit when there is none)
plus every newer version; older history and leading tombstones are dropped.
Without an open transaction only the latest version survives. Writes made while
no transaction is open prune their own key immediately. The SQL `VACUUM`
statement runs `compact`, which vacuums and rewrites the snapshot; snapshots
store only the latest committed value of every key.

**Savepoints** store the current `writes` map and the length of `records`:

- `savepoint(name)` pushes a snapshot of that state.
- `rollback_to_savepoint(name)` restores the most recent savepoint with that
  name and truncates later savepoints.
- `release_savepoint(name)` discards the named savepoint and any created after
  it.

---

## 3. Secondary indexes (`src/index.rs`)

`SecondaryIndex` is a B-tree index used by the query planner:

```
entries : BTreeMap<Vec<IndexKey>, BTreeSet<String>>
```

- `IndexKey` is an orderable scalar: `Null`, `Bool`, `Number(OrderedF64)`, or
  `String`. Arrays and objects are not indexed. `OrderedF64` gives floats a
  total order so they can live in a B-tree.
- `insert(row_key, row, columns)` indexes rows only when every column exists
  and is a scalar; `remove(row_key, row, columns)` undoes it and drops keys
  that become empty.
- `exact(values)` returns row keys matching every value in column order.
- `less_than` / `greater_than` build prefix-range queries on the first column,
  optionally inclusive.
- `stats()` reports row and distinct counts; `has_duplicates()` is used to
  enforce UNIQUE indexes.

Indexes are cached per `(collection, column)` in `MateoDB::indexes` and built
lazily by `ensure_index` from the stored rows (using the full column list when
a declared index starts with that column). Writes update the cached trees
incrementally instead of dropping them. Changing index metadata in
`_indexes` clears the cache, and the affected trees are rebuilt on next use.

**Persistence.** `SecondaryIndex` implements `Serialize`/`Deserialize` as a
list of `(key, row keys)` pairs (`IndexKey` round-trips as a plain JSON
scalar). `compact()` embeds the cached indexes in the snapshot payload, so a
reopened database starts with them already built. WAL replay applies each
record to both the collections and the cached indexes, keeping them in sync
with data written after the checkpoint. Indexes that were never built are
simply rebuilt lazily when first queried.

---

## 4. SQL layer (`src/sql.rs`)

### 4.1 Pipeline

```
SQL text
  -> tokenize        words, numbers, strings, symbols, operators
  -> Parser          recursive-descent parser -> Statement AST
  -> run_with        execute the AST against MateoDB
       (select/insert/update/delete/DDL/transactions/...)
```

`execute` handles one statement; `execute_script` splits on `;` and runs each
one. Errors are `SqlError::Parse { message, position }` or
`SqlError::Execution(String)`; results are `Rows(Vec<Value>)`,
`Affected(usize)` or `Ok`, with `to_json` for the HTTP response.

### 4.2 Catalogs

SQL metadata lives in ordinary collections:

| Collection | Contents |
| --- | --- |
| `_schema` | table name -> column definitions |
| `_indexes` | index name -> table, columns, unique |
| `_views` | view name -> stored SELECT text |
| `_meta` | sequence counter for generated row keys |

Tables are collections; rows are JSON objects. A row is keyed by its `id`
column when present (string or number), otherwise by a generated `row-N` key.

### 4.3 Supported language

The parser covers a broad subset of SQL, including:

- `CREATE TABLE` (types, `PRIMARY KEY`, `NOT NULL`, `UNIQUE`, `CHECK`,
  `REFERENCES`, `DEFAULT`, `IF NOT EXISTS`), `DROP TABLE`, `ALTER TABLE`
  (add/drop/rename column, rename table, change default), `TRUNCATE`,
  `CREATE TABLE AS`.
- `INSERT ... VALUES` (multi-row, `ON CONFLICT DO NOTHING / DO UPDATE`,
  `RETURNING`), `INSERT ... SELECT`.
- `SELECT` with projection and aliases, `WHERE`, inner/left/right/full joins,
  `GROUP BY`, aggregates (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`), `HAVING`,
  `DISTINCT`, window functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, aggregate
  `OVER` with `PARTITION BY` / `ORDER BY`), `ORDER BY` (ASC/DESC, nulls),
  `LIMIT`, `OFFSET`.
- Scalar functions (`lower`, `upper`, `length`, `coalesce`, `nullif`, `abs`,
  `round`, `current_date`, `current_timestamp`, `now`), `CASE`.
- `UNION` / `UNION ALL` / `INTERSECT` / `EXCEPT`.
- Subqueries (`IN (SELECT ...)`, `EXISTS`), `WITH` common table expressions.
- `CREATE INDEX` / `DROP INDEX`, `CREATE VIEW` / `DROP VIEW`,
  `SHOW TABLES`, `DESCRIBE`, `EXPLAIN`, `EXPLAIN ANALYZE`.
- `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE SAVEPOINT`,
  `ROLLBACK TO SAVEPOINT`.

### 4.4 SELECT execution

`select` executes in stages:

1. Resolve the table: CTE, view (re-execute its stored SQL), or real table.
2. Resolve subquery conditions into plain values / constants.
3. Choose the base rows:
   - index scan if the planner selects an index, else a sequential scan of
     `db.entries(table)`.
4. Qualify rows with `table.column` aliases, then perform joins
   (nested-loop, tracking right-side matches for outer joins).
5. Apply the `WHERE` filter.
6. Group and aggregate (or aggregate the whole input), apply `HAVING`.
7. Compute window functions per partition.
8. Sort by `ORDER BY`, then apply `OFFSET` and `LIMIT`.
9. Project columns, then apply `DISTINCT`.

### 4.5 Query planner

`plan(filter, in_transaction, indexed)` is deliberately small:

```
if in_transaction or no declared index on the filter column -> SeqScan
if filter is column <op> literal with op in {=,<,<=,>,>=}
   and the literal is indexable                          -> IndexScan
otherwise                                                -> SeqScan
```

Inside a transaction the planner always scans, because the cached indexes
reflect committed state, not the transaction's pending writes. `EXPLAIN`
renders the same decision as `IndexScan`, `SeqScan` or `JoinScan`;
`EXPLAIN ANALYZE` also runs the statement and reports row count and elapsed
milliseconds.

### 4.6 Constraints

`validate_row` enforces NOT NULL, column type matching, CHECK conditions,
UNIQUE / PRIMARY KEY and foreign keys. `validate_unique_indexes` enforces
declared UNIQUE indexes. All of this happens before a row is written.

---

## 5. Server layer (`src/server.rs`)

### 5.1 HTTP handling

`run` opens the database (honouring `MATEODB_KEY`), binds a `TcpListener`
(default `127.0.0.1:7700`), optionally loads TLS material and user tokens, and
calls `serve`.

`serve` accepts connections in a loop and spawns one thread per connection:

- `MAX_CONNECTIONS = 256`: excess connections receive `503 server busy`.
- `CONNECTION_TIMEOUT = 30s` read/write timeouts.
- `MAX_BODY_BYTES = 8 MiB`: larger bodies receive `413`.
- Optional TLS via `native_tls`, configured with a PKCS#12 identity
  (`MATEODB_TLS_P12`, `MATEODB_TLS_PASSWORD`).

The HTTP implementation is minimal HTTP/1.1: parse the request line and
headers, read `Content-Length` bytes, route, write a response with
`Connection: close`.

```
TcpListener
   | accept
   v
thread per connection  ->  handle_connection  ->  handle_request
                                                   |
                          RwLock<MateoDB>  <-------+
                          TransactionGate  <-------+
```

### 5.2 Routes

| Method | Path | Effect |
| --- | --- | --- |
| GET | `/health` | health check |
| GET | `/metrics` | Prometheus text counters |
| GET | `/` | name and version |
| GET | `/v1` | list collections |
| GET | `/v1/{collection}` | list keys (`prefix`, `limit`, `offset`) |
| GET | `/v1/{collection}/{key}` | read a document |
| PUT | `/v1/{collection}/{key}` | write a JSON document |
| DELETE | `/v1/{collection}/{key}` | delete a document |
| POST | `/v1/sql` | execute `{"query": "..."}` |
| POST | `/v1/tx/begin` | begin a transaction |
| POST | `/v1/tx/commit` | commit |
| POST | `/v1/tx/rollback` | roll back |

### 5.3 Authentication and authorisation

Two modes, checked by `authenticate`:

- A single bearer token (`Authorization: Bearer <token>`).
- A token table (`MATEODB_USERS` JSON) granting `admin` or per-collection
  `read` / `write` permissions. Missing or unknown tokens get `401`;
  disallowed collections get `403`.

### 5.4 The transaction gate

`MateoDB` holds at most one active transaction, so the server serialises
transactional work with `TransactionGate`:

```
GateState
  owner : Option<String>   // transaction id
  busy  : usize            // requests currently in flight
```

- Every request calls `enter(session)`. If a transaction is owned by a
  different session, the request waits on a condition variable (up to the
  connection timeout) and then gets `409`.
- `begin(id)` waits until `busy == 0`, then claims the owner slot; it fails if
  a transaction is already open.
- `commit` / `rollback` require the caller's `X-Transaction-Id` header to match
  the owner, then call `finish()`, which releases the slot and wakes waiters.
- `leave()` is called when a request completes.

This guarantees that no other request can observe a transaction's uncommitted
writes, and that only one transaction exists at a time. The gate also owns the
`Metrics` counters (requests, errors, SQL queries, open transactions) exposed
at `/metrics`.

### 5.5 PostgreSQL wire protocol (`src/pgwire.rs`)

When the server is started with `--pg-addr`, a second listener speaks the
PostgreSQL simple query protocol:

- Startup: `SSLRequest` / `GSSENCRequest` are declined with `N`,
  `CancelRequest` closes the connection, and protocol 3.0 is answered with
  `AuthenticationOk` (or a cleartext password request when a token is
  configured), `ParameterStatus`, `BackendKeyData` and `ReadyForQuery`.
- `Query` ('Q') runs the SQL through `sql::execute` and answers with
  `RowDescription` / `DataRow` / `CommandComplete` in text format, or
  `ErrorResponse`.
- `Sync`/`Flush` answer `ReadyForQuery`; `Terminate` closes.
- The connection reuses the same `TransactionGate` as HTTP, so a transaction
  opened from `psql` is exclusive exactly like an HTTP one, and an unclean
  disconnect rolls it back.

The extended query protocol, binary result formats and prepared statements are
not implemented.

---

## 6. Durability summary

```
write path:
  set/delete
    -> (in transaction) buffer in memory
    -> (outside) append to WAL segment, fsync
    -> apply in memory
    -> rotate segment at 1 MiB
    -> checkpoint (snapshot + WAL truncate) at checkpoint_bytes (8 MiB default)

recovery path:
  manifest -> snapshot pages -> decode (gunzip, decrypt)
    -> replay WAL segments (tx_begin ... tx_commit atomically)
    -> ignore partial trailing record, discard unterminated transaction
```

The result is a crash-safe store where committed data survives, uncommitted
work is discarded, and the durable state is periodically folded into a
page-backed, optionally compressed and encrypted snapshot.
