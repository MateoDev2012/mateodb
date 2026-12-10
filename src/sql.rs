//! A small SQL layer on top of collections.
//!
//! Supported statements:
//!
//! - CREATE TABLE name (column, ...)
//! - INSERT INTO name (column, ...) VALUES (literal, ...)
//! - SELECT * | column, ... FROM name [WHERE ...] [ORDER BY column [ASC|DESC]] [LIMIT n]
//! - UPDATE name SET column = literal, ... [WHERE ...]
//! - DELETE FROM name [WHERE ...]
//!
//! Tables are collections and rows are JSON documents. A row is keyed by its
//! id column when present, otherwise by a generated key.

use std::cmp::Ordering;
use std::fmt;

use serde_json::{json, Map, Value};

use crate::error::MateoDBError;
use crate::index::IndexKey;
use crate::store::MateoDB;

const SCHEMA_COLLECTION: &str = "_schema";
const META_COLLECTION: &str = "_meta";

/// Error produced while parsing or running SQL.
#[derive(Debug)]
pub enum SqlError {
    /// The statement could not be parsed.
    Parse {
        /// Description of the problem.
        message: String,
        /// Token position where parsing failed.
        position: usize,
    },
    /// The statement parsed but could not be executed.
    Execution(String),
}

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { message, position } => {
                write!(f, "SQL parse error at token {position}: {message}")
            }
            Self::Execution(message) => write!(f, "SQL execution error: {message}"),
        }
    }
}

impl std::error::Error for SqlError {}

impl From<MateoDBError> for SqlError {
    fn from(value: MateoDBError) -> Self {
        Self::Execution(value.to_string())
    }
}

/// Result of a SQL statement.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
    /// Rows returned by a SELECT.
    Rows(Vec<Value>),
    /// Number of rows changed by INSERT, UPDATE or DELETE.
    Affected(usize),
    /// Statement completed without rows (CREATE TABLE).
    Ok,
}

impl QueryResult {
    /// Converts the result into a JSON value suitable for an HTTP response.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Rows(rows) => json!({ "rows": rows }),
            Self::Affected(count) => json!({ "affected": count }),
            Self::Ok => json!({ "ok": true }),
        }
    }
}

impl MateoDB {
    /// Parses and executes one SQL statement.
    ///
    /// # Errors
    ///
    /// Returns [SqlError] when the statement is invalid or fails to run.
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult, SqlError> {
        execute(self, sql)
    }
}

/// Parses and executes one SQL statement against a database.
///
/// # Errors
///
/// Returns [SqlError] when the statement is invalid or fails to run.
pub fn execute(db: &mut MateoDB, sql: &str) -> Result<QueryResult, SqlError> {
    let tokens = tokenize(sql)?;
    let statement = Parser::new(tokens).parse_statement()?;
    run(db, statement)
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Number(f64),
    Str(String),
    Symbol(char),
    Op(String),
}

fn tokenize(input: &str) -> Result<Vec<Token>, SqlError> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_whitespace() {
            index += 1;
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let start = index;
            while index < chars.len() && (chars[index].is_alphanumeric() || chars[index] == '_') {
                index += 1;
            }
            tokens.push(Token::Word(chars[start..index].iter().collect()));
            continue;
        }
        if ch.is_ascii_digit()
            || (ch == '-' && index + 1 < chars.len() && chars[index + 1].is_ascii_digit())
        {
            let start = index;
            index += 1;
            while index < chars.len() && (chars[index].is_ascii_digit() || chars[index] == '.') {
                index += 1;
            }
            let text: String = chars[start..index].iter().collect();
            let number = text.parse::<f64>().map_err(|_| SqlError::Parse {
                message: format!("invalid number {text}"),
                position: start,
            })?;
            tokens.push(Token::Number(number));
            continue;
        }
        if ch == '\'' {
            index += 1;
            let mut value = String::new();
            loop {
                if index >= chars.len() {
                    return Err(SqlError::Parse {
                        message: "unterminated string".to_string(),
                        position: index,
                    });
                }
                let current = chars[index];
                if current == '\'' {
                    if index + 1 < chars.len() && chars[index + 1] == '\'' {
                        value.push('\'');
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                value.push(current);
                index += 1;
            }
            tokens.push(Token::Str(value));
            continue;
        }
        match ch {
            '(' | ')' | ',' | ';' | '*' => {
                tokens.push(Token::Symbol(ch));
                index += 1;
            }
            '=' | '<' | '>' | '!' => {
                let mut op = ch.to_string();
                if index + 1 < chars.len() && chars[index + 1] == '=' {
                    op.push('=');
                    index += 1;
                }
                tokens.push(Token::Op(op));
                index += 1;
            }
            other => {
                return Err(SqlError::Parse {
                    message: format!("unexpected character {other}"),
                    position: index,
                });
            }
        }
    }
    Ok(tokens)
}

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Statement {
    CreateTable {
        name: String,
        columns: Vec<String>,
    },
    Insert {
        table: String,
        columns: Vec<String>,
        values: Vec<Value>,
    },
    Select {
        table: String,
        projection: Projection,
        filter: Option<Condition>,
        order_by: Option<(String, bool)>,
        limit: Option<usize>,
    },
    Update {
        table: String,
        assignments: Vec<(String, Value)>,
        filter: Option<Condition>,
    },
    Delete {
        table: String,
        filter: Option<Condition>,
    },
}

#[derive(Debug)]
enum Projection {
    All,
    Columns(Vec<String>),
}

#[derive(Debug)]
enum Condition {
    Compare {
        column: String,
        op: Comparison,
        value: Value,
    },
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Comparison {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct Parser {
    tokens: Vec<Token>,
    position: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            position: 0,
        }
    }

    fn parse_statement(&mut self) -> Result<Statement, SqlError> {
        let keyword = self.next_word()?;
        let statement = match keyword.to_ascii_uppercase().as_str() {
            "CREATE" => self.parse_create()?,
            "INSERT" => self.parse_insert()?,
            "SELECT" => self.parse_select()?,
            "UPDATE" => self.parse_update()?,
            "DELETE" => self.parse_delete()?,
            other => return Err(self.error(format!("unsupported statement {other}"))),
        };
        self.eat_symbol(';');
        if self.position < self.tokens.len() {
            return Err(self.error("unexpected tokens after statement"));
        }
        Ok(statement)
    }

    fn parse_create(&mut self) -> Result<Statement, SqlError> {
        self.expect_keyword("TABLE")?;
        let name = self.ident()?;
        self.expect_symbol('(')?;
        let mut columns = vec![self.ident()?];
        while self.eat_symbol(',') {
            columns.push(self.ident()?);
        }
        self.expect_symbol(')')?;
        Ok(Statement::CreateTable { name, columns })
    }

    fn parse_insert(&mut self) -> Result<Statement, SqlError> {
        self.expect_keyword("INTO")?;
        let table = self.ident()?;
        self.expect_symbol('(')?;
        let mut columns = vec![self.ident()?];
        while self.eat_symbol(',') {
            columns.push(self.ident()?);
        }
        self.expect_symbol(')')?;
        self.expect_keyword("VALUES")?;
        self.expect_symbol('(')?;
        let mut values = vec![self.literal()?];
        while self.eat_symbol(',') {
            values.push(self.literal()?);
        }
        self.expect_symbol(')')?;
        if columns.len() != values.len() {
            return Err(self.error("column/value count mismatch"));
        }
        Ok(Statement::Insert {
            table,
            columns,
            values,
        })
    }

    fn parse_select(&mut self) -> Result<Statement, SqlError> {
        let projection = if self.eat_symbol('*') {
            Projection::All
        } else {
            let mut columns = vec![self.ident()?];
            while self.eat_symbol(',') {
                columns.push(self.ident()?);
            }
            Projection::Columns(columns)
        };
        self.expect_keyword("FROM")?;
        let table = self.ident()?;
        let filter = if self.eat_keyword("WHERE") {
            Some(self.parse_condition()?)
        } else {
            None
        };
        let order_by = if self.eat_keyword("ORDER") {
            self.expect_keyword("BY")?;
            let column = self.ident()?;
            let ascending = if self.eat_keyword("DESC") {
                false
            } else {
                self.eat_keyword("ASC");
                true
            };
            Some((column, ascending))
        } else {
            None
        };
        let limit = if self.eat_keyword("LIMIT") {
            match self.next() {
                Some(Token::Number(number)) if number >= 0.0 => Some(number as usize),
                _ => return Err(self.error("expected a number after LIMIT")),
            }
        } else {
            None
        };
        Ok(Statement::Select {
            table,
            projection,
            filter,
            order_by,
            limit,
        })
    }

    fn parse_update(&mut self) -> Result<Statement, SqlError> {
        let table = self.ident()?;
        self.expect_keyword("SET")?;
        let mut assignments = Vec::new();
        loop {
            let column = self.ident()?;
            let op = self.next_op()?;
            if op != "=" {
                return Err(self.error("expected = in SET"));
            }
            let value = self.literal()?;
            assignments.push((column, value));
            if !self.eat_symbol(',') {
                break;
            }
        }
        let filter = if self.eat_keyword("WHERE") {
            Some(self.parse_condition()?)
        } else {
            None
        };
        Ok(Statement::Update {
            table,
            assignments,
            filter,
        })
    }

    fn parse_delete(&mut self) -> Result<Statement, SqlError> {
        self.expect_keyword("FROM")?;
        let table = self.ident()?;
        let filter = if self.eat_keyword("WHERE") {
            Some(self.parse_condition()?)
        } else {
            None
        };
        Ok(Statement::Delete { table, filter })
    }

    fn parse_condition(&mut self) -> Result<Condition, SqlError> {
        let mut left = self.parse_and()?;
        while self.eat_keyword("OR") {
            let right = self.parse_and()?;
            left = Condition::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Condition, SqlError> {
        let mut left = self.parse_comparison()?;
        while self.eat_keyword("AND") {
            let right = self.parse_comparison()?;
            left = Condition::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_comparison(&mut self) -> Result<Condition, SqlError> {
        let column = self.ident()?;
        let op = match self.next_op()?.as_str() {
            "=" => Comparison::Eq,
            "!=" => Comparison::NotEq,
            "<" => Comparison::Lt,
            "<=" => Comparison::LtEq,
            ">" => Comparison::Gt,
            ">=" => Comparison::GtEq,
            other => return Err(self.error(format!("unsupported operator {other}"))),
        };
        let value = self.literal()?;
        Ok(Condition::Compare { column, op, value })
    }

    fn literal(&mut self) -> Result<Value, SqlError> {
        match self.next() {
            Some(Token::Str(value)) => Ok(Value::String(value)),
            Some(Token::Number(number)) => Ok(number_value(number)),
            Some(Token::Word(word)) if word.eq_ignore_ascii_case("true") => Ok(json!(true)),
            Some(Token::Word(word)) if word.eq_ignore_ascii_case("false") => Ok(json!(false)),
            Some(Token::Word(word)) if word.eq_ignore_ascii_case("null") => Ok(Value::Null),
            _ => Err(self.error("expected a literal value")),
        }
    }

    fn ident(&mut self) -> Result<String, SqlError> {
        match self.next() {
            Some(Token::Word(word)) => Ok(word),
            _ => Err(self.error("expected an identifier")),
        }
    }

    fn next_word(&mut self) -> Result<String, SqlError> {
        match self.next() {
            Some(Token::Word(word)) => Ok(word),
            _ => Err(self.error("expected a keyword")),
        }
    }

    fn next_op(&mut self) -> Result<String, SqlError> {
        match self.next() {
            Some(Token::Op(op)) => Ok(op),
            _ => Err(self.error("expected an operator")),
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.position).cloned();
        if token.is_some() {
            self.position += 1;
        }
        token
    }

    fn is_keyword(&self, keyword: &str) -> bool {
        matches!(self.peek(), Some(Token::Word(word)) if word.eq_ignore_ascii_case(keyword))
    }

    fn eat_keyword(&mut self, keyword: &str) -> bool {
        if self.is_keyword(keyword) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, keyword: &str) -> Result<(), SqlError> {
        if self.eat_keyword(keyword) {
            Ok(())
        } else {
            Err(self.error(format!("expected {keyword}")))
        }
    }

    fn eat_symbol(&mut self, symbol: char) -> bool {
        if matches!(self.peek(), Some(Token::Symbol(found)) if *found == symbol) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn expect_symbol(&mut self, symbol: char) -> Result<(), SqlError> {
        if self.eat_symbol(symbol) {
            Ok(())
        } else {
            Err(self.error(format!("expected {symbol}")))
        }
    }

    fn error(&self, message: impl Into<String>) -> SqlError {
        SqlError::Parse {
            message: message.into(),
            position: self.position,
        }
    }
}

fn number_value(number: f64) -> Value {
    if number.fract() == 0.0 && number >= i64::MIN as f64 && number <= i64::MAX as f64 {
        json!(number as i64)
    } else {
        json!(number)
    }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

fn run(db: &mut MateoDB, statement: Statement) -> Result<QueryResult, SqlError> {
    match statement {
        Statement::CreateTable { name, columns } => create_table(db, &name, &columns),
        Statement::Insert {
            table,
            columns,
            values,
        } => insert(db, &table, columns, values),
        Statement::Select {
            table,
            projection,
            filter,
            order_by,
            limit,
        } => select(db, &table, &projection, filter.as_ref(), order_by, limit),
        Statement::Update {
            table,
            assignments,
            filter,
        } => update(db, &table, assignments, filter.as_ref()),
        Statement::Delete { table, filter } => delete(db, &table, filter.as_ref()),
    }
}

fn ensure_table(db: &MateoDB, table: &str) -> Result<(), SqlError> {
    if db.get(SCHEMA_COLLECTION, table).is_none() {
        return Err(SqlError::Execution(format!("table {table} does not exist")));
    }
    Ok(())
}

fn create_table(db: &mut MateoDB, name: &str, columns: &[String]) -> Result<QueryResult, SqlError> {
    if db.get(SCHEMA_COLLECTION, name).is_some() {
        return Err(SqlError::Execution(format!("table {name} already exists")));
    }
    db.set(SCHEMA_COLLECTION, name, json!({ "columns": columns }))?;
    Ok(QueryResult::Ok)
}

fn insert(
    db: &mut MateoDB,
    table: &str,
    columns: Vec<String>,
    values: Vec<Value>,
) -> Result<QueryResult, SqlError> {
    ensure_table(db, table)?;
    let mut row = Map::new();
    for (column, value) in columns.into_iter().zip(values) {
        row.insert(column, value);
    }
    let row = Value::Object(row);
    let key = match row.get("id") {
        Some(Value::String(id)) => id.clone(),
        Some(Value::Number(id)) => id.to_string(),
        Some(_) => return Err(SqlError::Execution("id must be a string or number".into())),
        None => next_row_key(db)?,
    };
    if db.get(table, &key).is_some() {
        return Err(SqlError::Execution(format!("duplicate key {key}")));
    }
    db.set(table, &key, row)?;
    Ok(QueryResult::Affected(1))
}

fn next_row_key(db: &mut MateoDB) -> Result<String, SqlError> {
    let current = db
        .get(META_COLLECTION, "row_seq")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let next = current + 1;
    db.set(META_COLLECTION, "row_seq", json!(next))?;
    Ok(format!("row-{next}"))
}

#[derive(Debug, PartialEq)]
enum Plan {
    Index {
        column: String,
        op: Comparison,
        value: Value,
    },
    Scan,
}

fn plan(filter: Option<&Condition>, in_transaction: bool) -> Plan {
    if in_transaction {
        return Plan::Scan;
    }
    if let Some(Condition::Compare { column, op, value }) = filter {
        let indexable = matches!(
            op,
            Comparison::Eq | Comparison::Lt | Comparison::LtEq | Comparison::Gt | Comparison::GtEq
        );
        if indexable && IndexKey::from_value(value).is_some() {
            return Plan::Index {
                column: column.clone(),
                op: *op,
                value: value.clone(),
            };
        }
    }
    Plan::Scan
}

fn select(
    db: &mut MateoDB,
    table: &str,
    projection: &Projection,
    filter: Option<&Condition>,
    order_by: Option<(String, bool)>,
    limit: Option<usize>,
) -> Result<QueryResult, SqlError> {
    ensure_table(db, table)?;
    let mut rows: Vec<Value> = match plan(filter, db.in_transaction()) {
        Plan::Index { column, op, value } => {
            let keys: Vec<String> = {
                let index = db.ensure_index(table, &column);
                match op {
                    Comparison::Eq => index.exact(&value),
                    Comparison::Lt => index.less_than(&value, false),
                    Comparison::LtEq => index.less_than(&value, true),
                    Comparison::Gt => index.greater_than(&value, false),
                    Comparison::GtEq => index.greater_than(&value, true),
                    Comparison::NotEq => Vec::new(),
                }
            };
            keys.iter()
                .filter_map(|key| db.get(table, key).cloned())
                .collect()
        }
        Plan::Scan => db
            .entries(table)
            .into_iter()
            .map(|(_, value)| value.clone())
            .collect(),
    };
    if let Some(condition) = filter {
        rows.retain(|row| row_matches(row, condition));
    }
    if let Some((column, ascending)) = order_by {
        rows.sort_by(|left, right| {
            let ordering = compare_values(
                left.get(&column).unwrap_or(&Value::Null),
                right.get(&column).unwrap_or(&Value::Null),
            );
            if ascending {
                ordering
            } else {
                ordering.reverse()
            }
        });
    }
    if let Some(limit) = limit {
        rows.truncate(limit);
    }
    let rows = rows
        .iter()
        .map(|row| project(row, projection))
        .collect::<Vec<_>>();
    Ok(QueryResult::Rows(rows))
}

fn project(row: &Value, projection: &Projection) -> Value {
    match projection {
        Projection::All => row.clone(),
        Projection::Columns(columns) => {
            let mut out = Map::new();
            for column in columns {
                if let Some(value) = row.get(column) {
                    out.insert(column.clone(), value.clone());
                }
            }
            Value::Object(out)
        }
    }
}

fn update(
    db: &mut MateoDB,
    table: &str,
    assignments: Vec<(String, Value)>,
    filter: Option<&Condition>,
) -> Result<QueryResult, SqlError> {
    ensure_table(db, table)?;
    let keys: Vec<String> = db
        .entries(table)
        .into_iter()
        .filter(|(_, row)| filter.is_none_or(|condition| row_matches(row, condition)))
        .map(|(key, _)| key.to_string())
        .collect();
    for key in &keys {
        let Some(mut row) = db.get(table, key).cloned() else {
            continue;
        };
        for (column, value) in &assignments {
            if let Some(object) = row.as_object_mut() {
                object.insert(column.clone(), value.clone());
            }
        }
        db.set(table, key, row)?;
    }
    Ok(QueryResult::Affected(keys.len()))
}

fn delete(
    db: &mut MateoDB,
    table: &str,
    filter: Option<&Condition>,
) -> Result<QueryResult, SqlError> {
    ensure_table(db, table)?;
    let keys: Vec<String> = db
        .entries(table)
        .into_iter()
        .filter(|(_, row)| filter.is_none_or(|condition| row_matches(row, condition)))
        .map(|(key, _)| key.to_string())
        .collect();
    for key in &keys {
        db.delete(table, key)?;
    }
    Ok(QueryResult::Affected(keys.len()))
}

fn row_matches(row: &Value, condition: &Condition) -> bool {
    match condition {
        Condition::Compare { column, op, value } => {
            let Some(actual) = row.get(column) else {
                return false;
            };
            let ordering = compare_values(actual, value);
            match op {
                Comparison::Eq => ordering == Ordering::Equal,
                Comparison::NotEq => ordering != Ordering::Equal,
                Comparison::Lt => ordering == Ordering::Less,
                Comparison::LtEq => ordering != Ordering::Greater,
                Comparison::Gt => ordering == Ordering::Greater,
                Comparison::GtEq => ordering != Ordering::Less,
            }
        }
        Condition::And(left, right) => row_matches(row, left) && row_matches(row, right),
        Condition::Or(left, right) => row_matches(row, left) || row_matches(row, right),
    }
}

fn compare_values(left: &Value, right: &Value) -> Ordering {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a
            .as_f64()
            .partial_cmp(&b.as_f64())
            .unwrap_or(Ordering::Equal),
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        _ => left.to_string().cmp(&right.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> MateoDB {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE users (id, name, age)").unwrap();
        db.execute("INSERT INTO users (id, name, age) VALUES ('1', 'Mateo', 20)")
            .unwrap();
        db.execute("INSERT INTO users (id, name, age) VALUES ('2', 'Ada', 36)")
            .unwrap();
        db.execute("INSERT INTO users (id, name, age) VALUES ('3', 'Linus', 17)")
            .unwrap();
        db
    }

    #[test]
    fn select_all() {
        let mut db = database();
        let result = db.execute("SELECT * FROM users").unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows.len(), 3),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn select_with_where_order_and_limit() {
        let mut db = database();
        let result = db
            .execute("SELECT name, age FROM users WHERE age >= 18 ORDER BY age DESC LIMIT 1")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0], json!({ "name": "Ada", "age": 36 }));
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn update_rows() {
        let mut db = database();
        let result = db
            .execute("UPDATE users SET age = 18 WHERE id = '3'")
            .unwrap();
        assert_eq!(result, QueryResult::Affected(1));
        let row = db.get("users", "3").unwrap();
        assert_eq!(row.get("age"), Some(&json!(18)));
    }

    #[test]
    fn delete_rows() {
        let mut db = database();
        let result = db.execute("DELETE FROM users WHERE age < 18").unwrap();
        assert_eq!(result, QueryResult::Affected(1));
        assert_eq!(db.len("users"), 2);
    }

    #[test]
    fn and_or_conditions() {
        let mut db = database();
        let result = db
            .execute("SELECT id FROM users WHERE age > 30 OR name = 'Linus'")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows.len(), 2),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn generated_keys_when_no_id() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE logs (message)").unwrap();
        db.execute("INSERT INTO logs (message) VALUES ('hello')")
            .unwrap();
        db.execute("INSERT INTO logs (message) VALUES ('world')")
            .unwrap();
        assert_eq!(db.keys("logs"), vec!["row-1", "row-2"]);
    }

    #[test]
    fn planner_picks_index_for_equality() {
        let condition = Condition::Compare {
            column: "id".into(),
            op: Comparison::Eq,
            value: json!("1"),
        };
        assert_eq!(
            plan(Some(&condition), false),
            Plan::Index {
                column: "id".into(),
                op: Comparison::Eq,
                value: json!("1"),
            }
        );
    }

    #[test]
    fn planner_falls_back_to_scan() {
        let condition = Condition::Compare {
            column: "id".into(),
            op: Comparison::Eq,
            value: json!("1"),
        };
        assert_eq!(plan(Some(&condition), true), Plan::Scan);
        let compound = Condition::And(
            Box::new(condition),
            Box::new(Condition::Compare {
                column: "age".into(),
                op: Comparison::Gt,
                value: json!(1),
            }),
        );
        assert_eq!(plan(Some(&compound), false), Plan::Scan);
    }

    #[test]
    fn indexed_select_matches_scan() {
        let mut db = database();
        let indexed = db
            .execute("SELECT id FROM users WHERE age > 18 ORDER BY id")
            .unwrap();
        let mut scan_db = database();
        let scanned = scan_db
            .execute("SELECT id FROM users WHERE age > 18 AND age != 0 ORDER BY id")
            .unwrap();
        assert_eq!(indexed, scanned);
    }

    #[test]
    fn index_is_invalidated_on_write() {
        let mut db = database();
        let first = db.execute("SELECT id FROM users WHERE age = 20").unwrap();
        db.execute("UPDATE users SET age = 21 WHERE id = '1'")
            .unwrap();
        let second = db.execute("SELECT id FROM users WHERE age = 20").unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn errors_are_reported() {
        let mut db = MateoDB::in_memory();
        assert!(matches!(
            db.execute("SELECT * FROM missing"),
            Err(SqlError::Execution(_))
        ));
        assert!(matches!(
            db.execute("SELEC * FROM users"),
            Err(SqlError::Parse { .. })
        ));
        db.execute("CREATE TABLE t (id)").unwrap();
        db.execute("INSERT INTO t (id) VALUES ('1')").unwrap();
        assert!(matches!(
            db.execute("INSERT INTO t (id) VALUES ('1')"),
            Err(SqlError::Execution(_))
        ));
    }
}
