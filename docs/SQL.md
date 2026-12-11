# MateoDB SQL Reference

MateoDB exposes a small SQL layer on top of its document store. A **table** is a
collection and a **row** is a JSON document. SQL is executed through
`MateoDB::execute` (one statement) or `MateoDB::execute_script` (every
`;`-separated statement).

This document describes the dialect implemented in `src/sql.rs`.

---

## 1. Result shapes

Every statement returns one of three results:

| Result | JSON form | Produced by |
| --- | --- | --- |
| Rows | `{"rows": [ ... ]}` | `SELECT`, `RETURNING`, `SHOW TABLES`, `DESCRIBE`, `EXPLAIN` |
| Affected | `{"affected": n}` | `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `CREATE TABLE AS`, `INSERT ... SELECT` |
| Ok | `{"ok": true}` | DDL and transaction control |

Errors come in two kinds: **parse errors** (reported with the token position) and
**execution errors** (constraint violations, missing tables, and so on).

---

## 2. Lexical rules

- **Keywords** are case-insensitive (`select` and `SELECT` are the same).
- **Identifiers** start with a letter or `_` and continue with letters, digits or
  `_`. They keep the case you write them in: `Users` and `users` are different
  names. Identifiers are never quoted.
- **String literals** use single quotes. A quote inside a string is written twice:
  `'it''s'`.
- **Numeric literals** are digits with an optional leading `-` and an optional decimal
  point (`42`, `-3`, `2.5`). Exponents are not supported.
- **Other literals**: `true`, `false` and `null` (case-insensitive).
- `;` separates statements. `.` qualifies names (`table.column`) and `*` is used
  in projections and aggregate calls.
- There is **no comment syntax** (`--` and `/* */` are not supported).

Qualified references (`users.id`) work in projections, filters, joins, `GROUP BY`,
`ORDER BY` and assignments. Every row is also exposed under both its bare column
name and its qualified name (`id` and `users.id`).

---

## 3. Data types

A column type is optional; if omitted the column is `JSON`. Types are checked when a
row is inserted or updated. `NULL` is always accepted unless the column is
`NOT NULL`.

| Type (aliases) | Accepted values |
| --- | --- |
| `JSON` | Any JSON value (the default) |
| `INTEGER` (`INT`) | JSON integers |
| `REAL` (`FLOAT`, `DOUBLE`) | Any JSON number |
| `DECIMAL` (`NUMERIC`) | Any JSON number |
| `TEXT` (`STRING`, `VARCHAR`) | Strings |
| `BOOLEAN` (`BOOL`) | `true` / `false` |
| `DATE` | String `YYYY-MM-DD` (month 1-12, day 1-31) |
| `TIMESTAMP` (`DATETIME`) | `YYYY-MM-DDTHH:MM:SS` (or a space instead of `T`) |
| `JSONB` | A JSON object or array, or a string that parses to one |
| `ARRAY` | A JSON array, or a string that parses to one |

Dates and timestamps are stored as plain strings; the type only validates their
shape.

---

## 4. Statements

### 4.1 CREATE TABLE

```sql
CREATE TABLE [IF NOT EXISTS] name (
    column_name [type] [constraint ...],
    ...
);
```

Each column may combine any of these constraints, in any order:

| Constraint | Meaning |
| --- | --- |
| `PRIMARY KEY` | Implies `NOT NULL` and `UNIQUE` |
| `NOT NULL` | The value must be present and non-null |
| `UNIQUE` | No other row may have the same non-null value |
| `CHECK (condition)` | The row must satisfy the condition |
| `DEFAULT literal` | Value used when the column is omitted on insert |
| `REFERENCES table(column)` | The value must exist in the referenced table |

```sql
CREATE TABLE users (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    age INTEGER,
    active BOOLEAN DEFAULT true,
    balance INTEGER CHECK (balance >= 0),
    team_id TEXT REFERENCES teams(id)
);
```

`IF NOT EXISTS` makes the statement a no-op when the table already exists.

### 4.2 CREATE TABLE AS

```sql
CREATE TABLE adults AS
SELECT id, name FROM users WHERE age >= 18;
```

The new table takes its column names from the first result row (all typed
`JSON`) and is filled with the query's rows. It fails if the table already exists.
The `IF NOT EXISTS` form is parsed but not honored for this variant.

### 4.3 ALTER TABLE

```sql
ALTER TABLE t ADD [COLUMN] column_name [type] [constraints ...];
ALTER TABLE t DROP [COLUMN] column_name;
ALTER TABLE t RENAME [COLUMN] old_name TO new_name;
ALTER TABLE t RENAME TO new_table_name;
ALTER TABLE t ALTER [COLUMN] column_name SET DEFAULT literal;
ALTER TABLE t ALTER [COLUMN] column_name DROP DEFAULT;
```

`ADD COLUMN` only changes the schema; existing rows are not backfilled.
`DROP COLUMN` removes the field from every stored row. `RENAME COLUMN` and
`RENAME TO` rewrite the stored rows and schema (indexes follow a table rename).

### 4.4 DROP TABLE / TRUNCATE

```sql
DROP TABLE [IF EXISTS] name;
TRUNCATE [TABLE] name;
```

`DROP TABLE` removes the rows, the schema and all indexes on the table.
`TRUNCATE` deletes all rows but keeps the schema; it reports the number of rows
removed.

### 4.5 CREATE INDEX / DROP INDEX

```sql
CREATE [UNIQUE] INDEX [IF NOT EXISTS] index_name ON table_name (column [, ...]);
DROP INDEX [IF EXISTS] index_name;
```

A `UNIQUE` index is checked against existing rows when created and enforced on
later inserts and updates (rows where any indexed column is `NULL` are skipped).
Indexes are stored as metadata and are rebuilt on demand.

### 4.6 Views

```sql
CREATE VIEW view_name AS SELECT ...;
DROP VIEW [IF EXISTS] view_name;
```

A view stores the query text; selecting from it re-runs the query. Views may be
used anywhere a table is used, including joins. Defining a view that refers to
itself is rejected, and `CREATE VIEW` fails if the name already exists.

### 4.7 SHOW TABLES / DESCRIBE

```sql
SHOW TABLES;
DESCRIBE table_name;   -- DESC table_name also works
```

`SHOW TABLES` returns `{"table": name, "kind": "table" | "view"}` rows.
`DESCRIBE` returns one row per column with `name`, `type`, `primary_key`,
`not_null`, `unique` and `default`.

### 4.8 INSERT

```sql
INSERT INTO t (column [, ...])
VALUES (literal [, ...]) [, (literal [, ...]) ...]
[ON CONFLICT [(column)] DO NOTHING | DO UPDATE SET column = literal [, ...]]
[RETURNING * | column [AS alias] [, ...]];

INSERT INTO t DEFAULT VALUES [RETURNING ...];
```

- Multiple `VALUES` rows are allowed; the column count must match each row.
- Omitted columns receive their `DEFAULT` (when defined).
- `ON CONFLICT` is triggered when a row with the same **row key** already exists.
  The optional `(column)` target is accepted but ignored; `DO UPDATE` assignments
  take literals only.
- `RETURNING` returns the inserted (or updated) rows.

```sql
INSERT INTO users (id, name, age) VALUES
    ('1', 'Mateo', 20),
    ('2', 'Ada', 36)
RETURNING *;

INSERT INTO users (id, name) VALUES ('1', 'Mateo R.')
ON CONFLICT (id) DO UPDATE SET name = 'Mateo R.'
RETURNING id, name AS username;
```

### 4.9 INSERT ... SELECT

```sql
INSERT INTO t (column [, ...])
SELECT ...;
```

Values are taken from the query result **by output column name**; missing
columns become `NULL`. This form supports neither `ON CONFLICT` nor
`RETURNING`.

```sql
INSERT INTO adults (id, name)
SELECT id, name FROM users WHERE age >= 18;
```

### 4.10 SELECT

```sql
SELECT [DISTINCT] * | item [, item ...]
[FROM table [alias]]
[  [INNER] JOIN table2 [alias2] ON left = right
 | LEFT [OUTER] JOIN ...
 | RIGHT [OUTER] JOIN ...
 | FULL [OUTER] JOIN ... ]
[WHERE condition]
[GROUP BY column [, ...]]
[HAVING aggregate_or_column op literal]
[ORDER BY column [ASC | DESC] [NULLS FIRST | NULLS LAST] [, ...]]
[LIMIT n]
[OFFSET n];
```

A `SELECT` item may be:

- a column reference, optionally aliased: `name AS username`;
- an aggregate: `COUNT(*)`, `SUM(amount)`, `AVG(amount)`, `MIN(x)`, `MAX(x)`,
  with optional `DISTINCT` and `FILTER (WHERE condition)`;
- a window function: `ROW_NUMBER()`, `RANK()`, `DENSE_RANK()` or an aggregate,
  followed by `OVER (PARTITION BY column ORDER BY column [ASC|DESC])`;
- a scalar function call (see section 6);
- a `CASE` expression: `CASE WHEN condition THEN literal ... [ELSE literal] END`;
- a literal: `SELECT 1 AS one, 'hello' AS greeting`.

Without `FROM` the query produces exactly one row.

**Aliases.** Select items are aliased with `AS`. Table aliases may be written with
or without `AS`. Without an alias, a table's columns are qualified by its name.

**Joins.** Joins are equality joins only (`ON a = b`). `INNER`, `LEFT`, `RIGHT`
and `FULL` (with optional `OUTER`) are supported. Unmatched sides of outer joins
keep their rows.

```sql
SELECT u.name, o.total
FROM users AS u
JOIN orders AS o ON u.id = o.user_id
WHERE o.total > 10
ORDER BY o.total DESC;
```

**GROUP BY / HAVING.** `GROUP BY` groups rows by one or more column values.
`HAVING` filters groups and supports a single comparison:
`SUM(amount) > 10` or `region = 'north'`. An aggregate without `GROUP BY`
produces one row for the whole table (even when it is empty).

```sql
SELECT region, SUM(amount) AS total, COUNT(*)
FROM sales
GROUP BY region
HAVING SUM(amount) > 10
ORDER BY total DESC;
```

**Window functions** are computed after grouping and before `ORDER BY`.

```sql
SELECT name,
       ROW_NUMBER() OVER (ORDER BY age DESC) AS position
FROM users;

SELECT region,
       SUM(amount) OVER (PARTITION BY region) AS region_total
FROM sales;
```

**DISTINCT, ORDER BY, LIMIT, OFFSET.** `DISTINCT` removes duplicate result rows.
`ORDER BY` sorts by one or more columns; ascending is the default, and nulls
are first for `ASC` and last for `DESC` unless `NULLS FIRST` / `NULLS LAST` says
otherwise. For grouped queries the aggregate alias can be used in `ORDER BY`.
`LIMIT` and `OFFSET` take non-negative integer literals.

```sql
SELECT DISTINCT region FROM sales ORDER BY region LIMIT 10 OFFSET 5;
```

### 4.11 Common table expressions (WITH)

```sql
WITH name AS (SELECT ...) [, name2 AS (SELECT ...)]
SELECT ...;
```

Each CTE must be a `SELECT`; later CTEs may refer to earlier ones, and the final
query may be a `SELECT` only.

```sql
WITH adults AS (
    SELECT id, name FROM users WHERE age >= 18
)
SELECT name FROM adults ORDER BY name;
```

### 4.12 Set operations

```sql
SELECT ... UNION [ALL] SELECT ...;
SELECT ... INTERSECT SELECT ...;
SELECT ... EXCEPT SELECT ...;
```

Rows are compared as complete JSON documents. `UNION` removes duplicates,
`UNION ALL` keeps everything, `INTERSECT` keeps distinct rows present on both
sides, and `EXCEPT` keeps distinct rows only on the left. Operations chain
left to right.

```sql
SELECT id FROM t WHERE id = '1'
UNION
SELECT id FROM t WHERE id = '2';
```

### 4.13 Subqueries in conditions

```sql
column IN (SELECT ...)
column NOT IN (SELECT ...)
EXISTS (SELECT ...)
NOT EXISTS (SELECT ...)
```

The `IN` subquery must return single-column rows. Subqueries are evaluated
independently before the outer rows, so they are **not correlated** and cannot
reference columns of the outer query.

```sql
SELECT name FROM users
WHERE id IN (SELECT user_id FROM orders);

SELECT name FROM users
WHERE EXISTS (SELECT id FROM orders WHERE user_id = '1');
```

### 4.14 UPDATE

```sql
UPDATE t
SET column = literal_or_column [, ...]
[FROM other_table]
[WHERE condition]
[RETURNING * | column [AS alias] [, ...]];
```

With `FROM`, each target row is matched against the source rows; the filter sees
columns qualified by both table names, and the first matching source row is
used for the assignments. Each target row is updated at most once.

```sql
UPDATE users SET age = 18 WHERE id = '3';

UPDATE users SET balance = bonuses.amount
FROM bonuses
WHERE users.id = bonuses.user_id;
```

Without `WHERE` every row is updated (with `FROM`, every row is matched against
the first source row).

### 4.15 DELETE

```sql
DELETE FROM t
[USING other_table]
[WHERE condition]
[RETURNING * | column [AS alias] [, ...]];
```

`USING` deletes target rows that match at least one source row under the filter.

```sql
DELETE FROM users WHERE age < 18 RETURNING *;

DELETE FROM users USING bonuses
WHERE users.id = bonuses.user_id;
```

### 4.16 EXPLAIN

```sql
EXPLAIN statement;
EXPLAIN ANALYZE statement;
```

`EXPLAIN` returns one row describing the plan:

- `{"plan": "SeqScan", "table": ...}`
- `{"plan": "IndexScan", "table": ..., "column": ..., "operator": "="}`
- `{"plan": "JoinScan", "table": ...}`
- `{"plan": "NonQueryStatement"}` for anything that is not a plain `SELECT`

`EXPLAIN ANALYZE` also runs the statement and returns
`{"plan": ..., "analyze": true, "rows": n, "elapsed_ms": ...}`.

```sql
EXPLAIN SELECT * FROM users WHERE age = 20;
EXPLAIN ANALYZE SELECT * FROM users WHERE age = 20;
```

### 4.17 Transactions

```sql
BEGIN [TRANSACTION] [ISOLATION LEVEL
      SERIALIZABLE | REPEATABLE READ | READ COMMITTED | READ UNCOMMITTED];
COMMIT [TRANSACTION];
ROLLBACK [TRANSACTION];
SAVEPOINT name;
RELEASE [SAVEPOINT] name;
ROLLBACK TO [SAVEPOINT] name;
```

```sql
BEGIN;
INSERT INTO t (id, v) VALUES ('1', 'a');
SAVEPOINT s1;
INSERT INTO t (id, v) VALUES ('2', 'b');
ROLLBACK TO SAVEPOINT s1;
COMMIT;
```

The default isolation level is Snapshot (repeatable read). `SERIALIZABLE`
additionally aborts the commit when a collection read by the transaction was
modified by another committed transaction. `READ UNCOMMITTED` is treated as
`READ COMMITTED`.

Index-based planning is disabled inside a transaction (the planner falls back
to a sequential scan).

### 4.18 Multiple statements

`execute_script` runs every `;`-separated statement and returns one result per
statement. A trailing `;` is optional.

```sql
CREATE TABLE t (id);
INSERT INTO t (id) VALUES ('1');
SELECT id FROM t ORDER BY id;
```

---

## 5. Operators and conditions

Conditions appear in `WHERE`, `HAVING`, `JOIN ... ON` (equality only), `CHECK`,
`CASE WHEN` and `FILTER (WHERE ...)`.

| Operator | Meaning |
| --- | --- |
| `=`, `!=`, `<`, `<=`, `>`, `>=` | Comparison |
| `AND`, `OR` | Logical combination (`AND` binds tighter) |
| `NOT` | Negates `IN`, `LIKE`, `BETWEEN` and `EXISTS` |
| `IN (...)` / `NOT IN (...)` | Membership in a literal list |
| `LIKE` / `NOT LIKE` | Pattern match (`%` any sequence, `_` one character) |
| `BETWEEN low AND high` / `NOT BETWEEN` | Inclusive range |

The right-hand side of a comparison may be a literal or another column
(`WHERE a = b`).

Notes and limitations:

- There are no arithmetic operators and no string concatenation.
- There is no `IS NULL` / `IS NOT NULL`; `column = NULL` matches rows whose value is
  JSON null.
- `LIKE` only matches string values and is case-sensitive; there is no `ESCAPE`.
- Missing columns make a predicate false.
- Comparisons order values as: numbers numerically, strings lexicographically,
  booleans, then `NULL` (which sorts lowest).

---

## 6. Functions

### Scalar functions

| Function | Description |
| --- | --- |
| `LOWER(text)` | Lowercase a string |
| `UPPER(text)` | Uppercase a string |
| `LENGTH(value)` | Characters in a string, or elements in an array |
| `COALESCE(a, b, ...)` | First non-null argument |
| `NULLIF(a, b)` | `NULL` when `a = b`, otherwise `a` |
| `ABS(number)` | Absolute value |
| `ROUND(number [, digits])` | Round to `digits` decimal places (default 0) |
| `CURRENT_DATE` | Today as `YYYY-MM-DD` (parentheses optional) |
| `CURRENT_TIMESTAMP` | Current UTC time (parentheses optional) |
| `NOW()` | Current UTC time, e.g. `2026-12-11T10:30:00Z` |

Arguments are column references or literals; nested function calls are not
supported. Scalar functions are only allowed in `SELECT` items, not in
`WHERE`.

```sql
SELECT LOWER(name) AS lower,
       LENGTH(name) AS len,
       COALESCE(nickname, name) AS display
FROM users;
```

### Aggregate functions

`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`.

- `COUNT(*)` counts rows; `COUNT(column)` counts non-null values.
- `SUM` and `AVG` ignore non-numeric values; `AVG` returns `NULL` when there are
  no numbers.
- `MIN` and `MAX` ignore nulls.
- `DISTINCT` de-duplicates values before aggregation.
- `FILTER (WHERE condition)` aggregates only matching rows.

```sql
SELECT COUNT(DISTINCT region) AS regions, COUNT(*) AS rows FROM sales;
SELECT COUNT(*) FILTER (WHERE age >= 18) AS adults FROM users;
```

### Window functions

`ROW_NUMBER()`, `RANK()`, `DENSE_RANK()` and the aggregate functions, each
followed by `OVER (...)`:

```sql
OVER ( [PARTITION BY column] [ORDER BY column [ASC | DESC]] )
```

`ROW_NUMBER` numbers rows, `RANK` leaves gaps after ties and `DENSE_RANK` does
not. Aggregate windows compute over the whole partition. `FILTER` cannot be
combined with `OVER`, and frame clauses (`ROWS BETWEEN ...`) are not supported.

---

## 7. Constraints and row keys

Constraints are validated when a row is inserted or updated:

- `NOT NULL` - the column must be present and non-null.
- Type checking - non-null values must match the declared type.
- `CHECK` - the condition must be true for the row.
- `UNIQUE` / `PRIMARY KEY` - no other row may have the same non-null value.
- `REFERENCES` - the value must exist in the referenced table/column.
- Unique indexes - enforced in addition to column constraints.

`PRIMARY KEY` also makes a column the row key when it is named `id`:

- If a row has an `id` column with a string or number value, that value is the
  row key (numbers are stringified).
- Otherwise a key `row-1`, `row-2`, ... is generated.
- Inserting an existing key fails with a duplicate-key error unless
  `ON CONFLICT` handles it.

---

## 8. Indexes and query planning

A `SELECT` uses an index when all of the following hold:

- the `WHERE` clause is a single comparison (`=`, `<`, `<=`, `>` or `>=`) on a
  literal value;
- a declared index exists whose **first** column is that column;
- the statement is not inside a transaction;
- the query has no joins.

Otherwise the table is scanned sequentially. `EXPLAIN` shows which plan was
chosen.

---

## 9. Limitations at a glance

- No `ALTER TABLE ... ADD CONSTRAINT`, `DROP CONSTRAINT` or `CREATE OR REPLACE VIEW`.
- No `INSERT ... ON CONFLICT` for `INSERT ... SELECT`.
- No derived tables in `FROM` (use a CTE), no `CROSS JOIN`, `NATURAL JOIN` or
  `JOIN ... USING`.
- No correlated subqueries.
- No arithmetic, `IS NULL`, `CAST`, parameters, comments or quoted identifiers.
- `HAVING` supports one comparison; joins support equality only.
