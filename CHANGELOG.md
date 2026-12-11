# Changelog

All notable changes to this project are documented in this file.

## Unreleased

### Added

- Disk page manager and an LRU buffer pool with pin counts
  (`mateodb::buffer`), the foundation for the on-disk storage engine.
- Page-chained blob storage with reusable pages (`mateodb::pager`).
- Checkpoints are now stored in disk pages through the buffer pool, with a
  manifest and copy-on-write rotation, while the in-memory map stays as cache.
- Persistent secondary indexes: index B-trees are serialized into checkpoints,
  loaded on open, kept in sync during WAL replay, and updated incrementally on
  writes instead of being rebuilt after every change.
- Versioned storage format (`SNAPSHOT_FORMAT_VERSION`): manifests and
  snapshots record their format, legacy unversioned snapshots still load and
  newer formats are rejected with a clear error.
- `StorageOptions` (buffer pool pages, checkpoint and WAL segment thresholds)
  with `MateoDB::open_with_options`, and `MateoDB::storage_stats` reporting
  WAL and snapshot sizes.
- Incremental checkpoints: when the WAL threshold is reached the log is folded
  into a delta appended to the active snapshot instead of rewriting the whole
  snapshot. Deltas are replayed on open and collapsed by a full compaction
  every 16 checkpoints.
- Crash-recovery hardening: page chains detect loops and invalid lengths,
  stale checkpoint temporary files are removed on open, and manifest sequence
  numbers saturate instead of overflowing.
- Deterministic corruption fuzzing and crash-recovery tests (torn checkpoint,
  double-applied records, missing snapshot files).
- MVCC: keys keep version chains resolved by commit sequence, so starting a
  transaction no longer deep-copies the whole database. Transactions commit
  atomically at one sequence and obsolete versions are garbage collected
  (VACUUM).
- Serializable isolation with optimistic read validation
  (`MateoDBError::SerializationConflict`) and SQL
  `BEGIN [TRANSACTION] ISOLATION LEVEL ...` syntax.
- PostgreSQL wire protocol server (simple query, text format, optional
  cleartext password auth) on `--pg-addr`, sharing the database and
  transaction gate with the HTTP server (`mateodb::pgwire`).

- Savepoints: `MateoDB::savepoint`, `rollback_to_savepoint` and
  `release_savepoint`, plus SQL `BEGIN`, `COMMIT`, `ROLLBACK`,
  `SAVEPOINT`, `RELEASE SAVEPOINT` and `ROLLBACK TO SAVEPOINT`.
- SQL `HAVING` for aggregate filters (`HAVING SUM(amount) > 10`).
- Configurable isolation levels: `ReadCommitted` and `Snapshot`
  (`MateoDB::begin_with`).
- SQL `LIKE` (with `%` and `_`) and `IN (...)`, including `NOT` variants.
- SQL `BETWEEN ... AND ...`, `DISTINCT` and `OFFSET`.
- DDL: `DROP TABLE`, `DROP INDEX`, `ALTER TABLE ... ADD COLUMN` and
  `TRUNCATE`.
- Declared indexes: `CREATE [UNIQUE] INDEX` (unique indexes are enforced on
  insert and update) and `EXPLAIN` to inspect the query plan.
- The planner now uses an index only when one is declared for the column.
- Set operations: `UNION`, `UNION ALL`, `INTERSECT` and `EXCEPT`.
- Subqueries in `WHERE`: `IN (SELECT ...)` and `[NOT] EXISTS (SELECT ...)`.
- Column aliases with `AS` for plain and aggregate projections.
- Common table expressions: `WITH name AS (SELECT ...) SELECT ...`.
- `INSERT INTO ... SELECT ...`.
- `RETURNING` clause on `INSERT`, `UPDATE` and `DELETE`.
- Multi-row `INSERT ... VALUES (...), (...)`.
- SQL `VACUUM` (checkpoints the WAL into a snapshot).
- `SHOW INDEXES` and `SHOW VIEWS`.
- `ALTER TABLE ... ALTER COLUMN ... SET/DROP NOT NULL`.
- `ALTER TABLE ... ALTER COLUMN ... TYPE <type>` (validates existing rows).
- Renaming a column now updates the metadata of indexes that use it.
- `DESCRIBE view` returns the view definition.
- `EXPLAIN` reports write plans (`Insert`, `UpdateScan`, `DeleteScan`).
- Table aliases and aggregate `FILTER (WHERE ...)`.
- `UPDATE ... FROM`, `DELETE ... USING` and column-to-column comparisons in
  `WHERE`.
- Column `DEFAULT` values, applied on insert, `INSERT ... DEFAULT VALUES` and
  `ALTER TABLE ... ALTER COLUMN ... SET/DROP DEFAULT`.
- `SELECT` without `FROM` and literal projections (`SELECT 1 AS one`).
- `MateoDB::execute_script` for multiple ';'-separated statements.
- `EXPLAIN ANALYZE` with row count and elapsed time.
- Additional column types: `DECIMAL`, `DATE`, `TIMESTAMP`, `JSONB`, `ARRAY`.
- `CURRENT_DATE`, `CURRENT_TIMESTAMP` and `NOW()` scalar functions.
- `RIGHT JOIN` and `FULL JOIN` (with optional `OUTER`).
- Segmented WAL: the log rotates into `wal-NNNNNN.log` files and every
  segment is replayed on open; checkpoints collapse them back into one.
- Pagination on collection listings (`?limit=&offset=`), key prefix filtering
  (`?prefix=`), `Client::keys_page` and `Client::keys_prefix`.
- One-line request logging on the server (method, path, status, duration).
- Client transaction helpers: `begin`, `commit`, `rollback`, `get_in`,
  `put_in` and `delete_in`.
- `mateodb-cli check` and `mateodb-cli compact`.
- End-to-end integration tests in `tests/integration.rs`.
- Scalar functions: `LOWER`, `UPPER`, `LENGTH`, `COALESCE`, `NULLIF`, `ABS`, `ROUND`.
- `CASE WHEN ... THEN ... ELSE ... END` in projections.
- Multi-column `GROUP BY` and multi-column `ORDER BY` with `NULLS FIRST/LAST`.
- `DISTINCT` inside aggregate functions (`COUNT(DISTINCT col)`, ...).
- `CREATE TABLE ... AS SELECT ...` and `ALTER TABLE ... RENAME TO ...`.
- `examples/sql_demo.rs`.
- Upserts: `INSERT ... ON CONFLICT (column) DO NOTHING` and
  `DO UPDATE SET ...`.
- Window functions: `ROW_NUMBER`, `RANK`, `DENSE_RANK` and aggregate
  functions with `OVER (PARTITION BY ... ORDER BY ...)`.
- Views: `CREATE VIEW name AS SELECT ...` and `DROP VIEW`, usable in
  `FROM` and `JOIN`.
- `CREATE TABLE/INDEX IF NOT EXISTS`, `DROP TABLE/INDEX IF EXISTS`,
  `ALTER TABLE ... DROP COLUMN`, `ALTER TABLE ... RENAME COLUMN`,
  `SHOW TABLES` and `DESCRIBE table`.

## 0.4.0 - 2026-12-10

Final release of the 0.4 line. Same feature set as 0.3.5; the public API is
declared stable for the 0.4 series.

## 0.3.5 - 2026-12-10

### Added

- Automatic WAL checkpoint once the log grows past 4 MiB.
- Crash recovery: unterminated trailing WAL records are ignored, corrupt
  records are reported with line numbers.
- Composite B-tree indexes, index statistics and duplicate detection.
- `INNER JOIN` and `LEFT JOIN` with equality predicates.
- `GROUP BY` and `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`.
- Typed columns (INTEGER, REAL, TEXT, BOOLEAN, JSON) and `PRIMARY KEY`,
  `NOT NULL`, `UNIQUE`, `CHECK` and `REFERENCES` constraints.
- `/metrics` endpoint with Prometheus counters.
- `mateodb-cli` with `info`, `backup` and `restore`.
- Official Python and JavaScript clients under `clients/`.

### Changed

- `Response` now carries its content type, so `/metrics` can return text.

### Added (continued)

- Encryption at rest with ChaCha20-Poly1305 and gzip-compressed snapshots
  (`MATEODB_KEY`, `MateoDB::open_with_key`, `MateoDB::open_from_env`).
- TLS support via PKCS#12 identities (`MATEODB_TLS_P12`).
- Multi-token authentication with per-collection read/write permissions
  (`MATEODB_USERS`).

### Added

- Per-session transactions over HTTP: `POST /v1/tx/begin`, `/v1/tx/commit`
  and `/v1/tx/rollback`, with the `X-Transaction-Id` header.
- A transaction gate that keeps other sessions from observing uncommitted
  writes (they wait, with a timeout).

## 0.3.0 - 2026-12-10

Final release of the 0.3 line. Consolidates 0.2.5 as the stable baseline for
the transaction, SQL and client APIs. No breaking changes since 0.2.5.

## 0.2.5 - 2026-12-10

### Added

- Snapshot-isolation transactions with write-conflict detection (`Conflict` error).
- SQL layer: `CREATE TABLE`, `INSERT`, `SELECT` (`WHERE`, `ORDER BY`, `LIMIT`),
  `UPDATE` and `DELETE`.
- B-tree secondary indexes and a query planner that uses them for simple
  comparisons, falling back to a scan otherwise.
- `POST /v1/sql` endpoint on the HTTP server.
- `Client` for the HTTP server, with `get`, `put`, `delete`, `keys`,
  `collections`, `sql` and `health`.
- Server hardening: connection limit, read/write timeouts and a maximum request
  body size.
- `examples/bench.rs` micro-benchmark.


### Added

- Transactions: `begin`, `commit`, `rollback` and `in_transaction`.
- Atomic WAL framing (`tx_begin` / `tx_commit`) with crash-safe replay.
- New errors: `TransactionAlreadyActive`, `NoActiveTransaction` and `TransactionOpen`.

## 0.2.0 - 2026-12-10

### Added

- Durable storage backed by a write-ahead log and JSON snapshots.
- `MateoDB::open`, `flush` and `compact`.
- Collections of JSON documents with `keys`, `entries`, `collections` and `total_len`.
- HTTP/JSON server binary (`mateodb-server`) with optional bearer-token authentication.
- Typed error handling through `MateoDBError` and `Result`.
- MIT and Apache-2.0 license files, CI workflow, Dockerfile and examples.

### Changed

- **Breaking:** `MateoDB` is now organised in collections; `set`, `get` and `delete`
  take a collection name and a key, and values are `serde_json::Value`.
- `MateoDB::in_memory` replaces the previous in-memory-only struct.

## 0.1.0

- Initial in-memory key-value store.
