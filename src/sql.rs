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
use std::collections::HashMap;
use std::fmt;

use serde_json::{json, Map, Value};

use crate::error::MateoDBError;
use crate::index::IndexKey;
use crate::store::{IsolationLevel, MateoDB, INDEX_COLLECTION};

const SCHEMA_COLLECTION: &str = "_schema";
const VIEW_COLLECTION: &str = "_views";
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
    /// Parses and executes every ';'-separated statement in sql.
    ///
    /// # Errors
    ///
    /// Returns [SqlError] when any statement is invalid or fails.
    pub fn execute_script(&mut self, sql: &str) -> Result<Vec<QueryResult>, SqlError> {
        execute_script(self, sql)
    }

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

/// Parses and executes every ';'-separated statement in sql.
///
/// # Errors
///
/// Returns [SqlError] when any statement is invalid or fails.
pub fn execute_script(db: &mut MateoDB, sql: &str) -> Result<Vec<QueryResult>, SqlError> {
    let tokens = tokenize(sql)?;
    let mut results = Vec::new();
    let mut current = Vec::new();
    for token in tokens {
        if token == Token::Symbol(';') {
            if !current.is_empty() {
                let statement = Parser::new(std::mem::take(&mut current)).parse_statement()?;
                results.push(run(db, statement)?);
            }
        } else {
            current.push(token);
        }
    }
    if !current.is_empty() {
        let statement = Parser::new(current).parse_statement()?;
        results.push(run(db, statement)?);
    }
    Ok(results)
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
            '(' | ')' | ',' | ';' | '*' | '.' => {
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

fn render_tokens(tokens: &[Token]) -> String {
    tokens
        .iter()
        .map(|token| match token {
            Token::Word(word) => word.clone(),
            Token::Number(number) => number_value(*number).to_string(),
            Token::Str(value) => format!("'{}'", value.replace('\'', "''")),
            Token::Symbol(symbol) => symbol.to_string(),
            Token::Op(op) => op.clone(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Statement {
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
        if_not_exists: bool,
    },
    Insert {
        table: String,
        columns: Vec<String>,
        values: Vec<Vec<Value>>,
        conflict: Option<ConflictAction>,
        returning: Option<Projection>,
    },
    InsertSelect {
        table: String,
        columns: Vec<String>,
        query: Box<Statement>,
    },
    Select {
        table: String,
        alias: Option<String>,
        projection: Projection,
        filter: Option<Condition>,
        joins: Vec<Join>,
        group_by: Vec<String>,
        having: Option<Condition>,
        distinct: bool,
        order_by: Vec<OrderSpec>,
        limit: Option<usize>,
        offset: Option<usize>,
    },
    Update {
        table: String,
        assignments: Vec<(String, AssignmentValue)>,
        from: Option<String>,
        filter: Option<Condition>,
        returning: Option<Projection>,
    },
    Delete {
        table: String,
        using: Option<String>,
        filter: Option<Condition>,
        returning: Option<Projection>,
    },
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
        if_not_exists: bool,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    DropIndex {
        name: String,
        if_exists: bool,
    },
    AlterTableAddColumn {
        table: String,
        column: ColumnDef,
    },
    AlterTableDropColumn {
        table: String,
        column: String,
    },
    AlterTableRenameColumn {
        table: String,
        from: String,
        to: String,
    },
    AlterColumnDefault {
        table: String,
        column: String,
        value: Option<Value>,
    },
    AlterColumnNotNull {
        table: String,
        column: String,
        not_null: bool,
    },
    AlterColumnType {
        table: String,
        column: String,
        column_type: ColumnType,
    },
    ShowTables,
    ShowIndexes,
    ShowViews,
    Describe {
        table: String,
    },
    Truncate {
        table: String,
    },
    Vacuum,
    Explain(Box<Statement>),
    ExplainAnalyze(Box<Statement>),
    Compound {
        left: Box<Statement>,
        op: SetOp,
        right: Box<Statement>,
    },
    CreateTableAs {
        name: String,
        query: Box<Statement>,
    },
    AlterTableRename {
        table: String,
        to: String,
    },
    With {
        ctes: Vec<(String, Statement)>,
        query: Box<Statement>,
    },
    CreateView {
        name: String,
        sql: String,
    },
    DropView {
        name: String,
        if_exists: bool,
    },
    Begin(Option<IsolationLevel>),
    Commit,
    Rollback,
    Savepoint(String),
    ReleaseSavepoint(String),
    RollbackToSavepoint(String),
}

#[derive(Debug, Clone)]
enum AssignmentValue {
    Literal(Value),
    Column(String),
}

#[derive(Debug, Clone)]
enum ConflictAction {
    DoNothing,
    DoUpdate(Vec<(String, Value)>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SetOp {
    Union,
    UnionAll,
    Intersect,
    Except,
}

#[derive(Debug, Clone)]
enum Projection {
    All,
    Items(Vec<SelectItem>),
}

#[derive(Debug, Clone)]
enum SelectItem {
    Column {
        name: String,
        alias: Option<String>,
    },
    Aggregate {
        function: AggregateFn,
        column: Option<String>,
        distinct: bool,
        filter: Option<Condition>,
        alias: Option<String>,
    },
    Window {
        function: WindowFn,
        column: Option<String>,
        distinct: bool,
        partition_by: Option<String>,
        order: Option<(String, bool)>,
        alias: Option<String>,
    },
    Case {
        whens: Vec<(Condition, Value)>,
        else_value: Option<Value>,
        alias: Option<String>,
    },
    Function {
        function: ScalarFn,
        args: Vec<Argument>,
        alias: Option<String>,
    },
    Literal {
        value: Value,
        alias: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ScalarFn {
    Lower,
    Upper,
    Length,
    Coalesce,
    NullIf,
    Abs,
    Round,
    CurrentDate,
    CurrentTimestamp,
    Now,
}

impl ScalarFn {
    fn parse(word: &str) -> Option<Self> {
        match word.to_ascii_uppercase().as_str() {
            "LOWER" => Some(Self::Lower),
            "UPPER" => Some(Self::Upper),
            "LENGTH" => Some(Self::Length),
            "COALESCE" => Some(Self::Coalesce),
            "NULLIF" => Some(Self::NullIf),
            "ABS" => Some(Self::Abs),
            "ROUND" => Some(Self::Round),
            "CURRENT_DATE" => Some(Self::CurrentDate),
            "CURRENT_TIMESTAMP" => Some(Self::CurrentTimestamp),
            "NOW" => Some(Self::Now),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Lower => "lower",
            Self::Upper => "upper",
            Self::Length => "length",
            Self::Coalesce => "coalesce",
            Self::NullIf => "nullif",
            Self::Abs => "abs",
            Self::Round => "round",
            Self::CurrentDate => "current_date",
            Self::CurrentTimestamp => "current_timestamp",
            Self::Now => "now",
        }
    }
}

#[derive(Debug, Clone)]
enum Argument {
    Column(String),
    Literal(Value),
}

type WindowSpec = (Option<String>, Option<(String, bool)>);

#[derive(Debug, Clone)]
struct OrderSpec {
    column: String,
    ascending: bool,
    nulls_first: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum WindowFn {
    RowNumber,
    Rank,
    DenseRank,
    Aggregate(AggregateFn),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum AggregateFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[derive(Debug, Clone)]
struct Join {
    table: String,
    alias: Option<String>,
    left: String,
    right: String,
    kind: JoinKind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ColumnType {
    Json,
    Integer,
    Real,
    Text,
    Boolean,
    Decimal,
    Date,
    Timestamp,
    Jsonb,
    Array,
}

impl ColumnType {
    fn parse(word: &str) -> Option<Self> {
        match word.to_ascii_uppercase().as_str() {
            "INTEGER" | "INT" => Some(Self::Integer),
            "REAL" | "FLOAT" | "DOUBLE" => Some(Self::Real),
            "TEXT" | "STRING" | "VARCHAR" => Some(Self::Text),
            "BOOLEAN" | "BOOL" => Some(Self::Boolean),
            "JSON" => Some(Self::Json),
            "DECIMAL" | "NUMERIC" => Some(Self::Decimal),
            "DATE" => Some(Self::Date),
            "TIMESTAMP" | "DATETIME" => Some(Self::Timestamp),
            "JSONB" => Some(Self::Jsonb),
            "ARRAY" => Some(Self::Array),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Integer => "integer",
            Self::Real => "real",
            Self::Text => "text",
            Self::Boolean => "boolean",
            Self::Decimal => "decimal",
            Self::Date => "date",
            Self::Timestamp => "timestamp",
            Self::Jsonb => "jsonb",
            Self::Array => "array",
        }
    }

    fn from_str(value: &str) -> Self {
        match value {
            "integer" => Self::Integer,
            "real" => Self::Real,
            "text" => Self::Text,
            "boolean" => Self::Boolean,
            "decimal" => Self::Decimal,
            "date" => Self::Date,
            "timestamp" => Self::Timestamp,
            "jsonb" => Self::Jsonb,
            "array" => Self::Array,
            _ => Self::Json,
        }
    }

    fn matches(self, value: &Value) -> bool {
        match self {
            Self::Json => true,
            Self::Integer => value.is_i64() || value.is_u64(),
            Self::Real => value.is_number(),
            Self::Text => value.is_string(),
            Self::Boolean => value.is_boolean(),
            Self::Decimal => value.is_number(),
            Self::Date => value.as_str().is_some_and(is_date),
            Self::Timestamp => value.as_str().is_some_and(is_timestamp),
            Self::Jsonb => {
                value.is_object()
                    || value.is_array()
                    || value.as_str().is_some_and(|text| {
                        serde_json::from_str::<Value>(text)
                            .is_ok_and(|parsed| parsed.is_object() || parsed.is_array())
                    })
            }
            Self::Array => {
                value.is_array()
                    || value.as_str().is_some_and(|text| {
                        serde_json::from_str::<Value>(text).is_ok_and(|parsed| parsed.is_array())
                    })
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ColumnDef {
    name: String,
    column_type: ColumnType,
    primary_key: bool,
    not_null: bool,
    unique: bool,
    check: Option<Condition>,
    references: Option<(String, String)>,
    default: Option<Value>,
}

#[derive(Debug, Clone)]
struct Schema {
    columns: Vec<ColumnDef>,
}

impl Schema {
    fn to_json(&self) -> Value {
        let columns: Vec<Value> = self
            .columns
            .iter()
            .map(|column| {
                json!({
                    "name": column.name,
                    "type": column.column_type.as_str(),
                    "primary_key": column.primary_key,
                    "not_null": column.not_null,
                    "unique": column.unique,
                    "check": column.check.as_ref().map(condition_to_json),
                    "references": column.references.as_ref().map(|(table, column)| json!({ "table": table, "column": column })),
                    "default": column.default,
                })
            })
            .collect();
        json!({ "columns": columns })
    }

    fn from_json(value: &Value) -> Self {
        let columns = value
            .get("columns")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| match entry {
                        Value::String(name) => Some(ColumnDef {
                            name: name.clone(),
                            column_type: ColumnType::Json,
                            primary_key: false,
                            not_null: false,
                            unique: false,
                            check: None,
                            references: None,
                            default: None,
                        }),
                        Value::Object(_) => Some(ColumnDef {
                            name: entry.get("name").and_then(Value::as_str)?.to_string(),
                            column_type: ColumnType::from_str(
                                entry.get("type").and_then(Value::as_str).unwrap_or("json"),
                            ),
                            primary_key: entry
                                .get("primary_key")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            not_null: entry
                                .get("not_null")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            unique: entry
                                .get("unique")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            check: entry.get("check").and_then(condition_from_json),
                            references: entry.get("references").and_then(|reference| {
                                Some((
                                    reference.get("table")?.as_str()?.to_string(),
                                    reference.get("column")?.as_str()?.to_string(),
                                ))
                            }),
                            default: entry
                                .get("default")
                                .filter(|value| !value.is_null())
                                .cloned(),
                        }),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self { columns }
    }
}

fn condition_to_json(condition: &Condition) -> Value {
    match condition {
        Condition::Compare { column, op, value } => json!({
            "kind": "compare",
            "column": column,
            "op": op.as_str(),
            "value": value,
        }),
        Condition::In {
            column,
            values,
            negated,
        } => json!({
            "kind": "in",
            "column": column,
            "values": values,
            "negated": negated,
        }),
        Condition::Like {
            column,
            pattern,
            negated,
        } => json!({
            "kind": "like",
            "column": column,
            "pattern": pattern,
            "negated": negated,
        }),
        Condition::ColumnCompare { left, op, right } => json!({
            "kind": "column_compare",
            "left": left,
            "op": op.as_str(),
            "right": right,
        }),
        Condition::Constant(value) => json!({ "kind": "constant", "value": value }),
        Condition::InSubquery { .. } | Condition::Exists { .. } => Value::Null,
        Condition::And(left, right) => json!({
            "kind": "and",
            "left": condition_to_json(left),
            "right": condition_to_json(right),
        }),
        Condition::Or(left, right) => json!({
            "kind": "or",
            "left": condition_to_json(left),
            "right": condition_to_json(right),
        }),
    }
}

fn condition_from_json(value: &Value) -> Option<Condition> {
    match value.get("kind")?.as_str()? {
        "compare" => Some(Condition::Compare {
            column: value.get("column")?.as_str()?.to_string(),
            op: Comparison::from_str(value.get("op")?.as_str()?)?,
            value: value.get("value")?.clone(),
        }),
        "in" => Some(Condition::In {
            column: value.get("column")?.as_str()?.to_string(),
            values: value.get("values")?.as_array()?.clone(),
            negated: value
                .get("negated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "like" => Some(Condition::Like {
            column: value.get("column")?.as_str()?.to_string(),
            pattern: value.get("pattern")?.as_str()?.to_string(),
            negated: value
                .get("negated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "column_compare" => Some(Condition::ColumnCompare {
            left: value.get("left")?.as_str()?.to_string(),
            op: Comparison::from_str(value.get("op")?.as_str()?)?,
            right: value.get("right")?.as_str()?.to_string(),
        }),
        "constant" => Some(Condition::Constant(value.get("value")?.as_bool()?)),
        "and" => Some(Condition::And(
            Box::new(condition_from_json(value.get("left")?)?),
            Box::new(condition_from_json(value.get("right")?)?),
        )),
        "or" => Some(Condition::Or(
            Box::new(condition_from_json(value.get("left")?)?),
            Box::new(condition_from_json(value.get("right")?)?),
        )),
        _ => None,
    }
}

#[derive(Debug, Clone)]
enum Condition {
    Compare {
        column: String,
        op: Comparison,
        value: Value,
    },
    ColumnCompare {
        left: String,
        op: Comparison,
        right: String,
    },
    In {
        column: String,
        values: Vec<Value>,
        negated: bool,
    },
    Like {
        column: String,
        pattern: String,
        negated: bool,
    },
    InSubquery {
        column: String,
        statement: Box<Statement>,
        negated: bool,
    },
    Exists {
        statement: Box<Statement>,
        negated: bool,
    },
    Constant(bool),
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

impl Comparison {
    fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::NotEq => "!=",
            Self::Lt => "<",
            Self::LtEq => "<=",
            Self::Gt => ">",
            Self::GtEq => ">=",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "=" => Some(Self::Eq),
            "!=" => Some(Self::NotEq),
            "<" => Some(Self::Lt),
            "<=" => Some(Self::LtEq),
            ">" => Some(Self::Gt),
            ">=" => Some(Self::GtEq),
            _ => None,
        }
    }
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
            "SELECT" => self.parse_query()?,
            "WITH" => {
                let mut ctes = Vec::new();
                loop {
                    let name = self.ident()?;
                    self.expect_keyword("AS")?;
                    self.expect_symbol('(')?;
                    self.expect_keyword("SELECT")?;
                    let query = self.parse_query()?;
                    self.expect_symbol(')')?;
                    ctes.push((name, query));
                    if !self.eat_symbol(',') {
                        break;
                    }
                }
                self.expect_keyword("SELECT")?;
                let query = self.parse_query()?;
                Statement::With {
                    ctes,
                    query: Box::new(query),
                }
            }
            "UPDATE" => self.parse_update()?,
            "DELETE" => self.parse_delete()?,
            "DROP" => self.parse_drop()?,
            "ALTER" => self.parse_alter()?,
            "TRUNCATE" => {
                self.eat_keyword("TABLE");
                Statement::Truncate {
                    table: self.ident()?,
                }
            }
            "VACUUM" => {
                self.eat_keyword("TABLE");
                if !matches!(self.peek(), None | Some(Token::Symbol(';'))) {
                    self.ident()?;
                }
                Statement::Vacuum
            }
            "EXPLAIN" => {
                let analyze = self.eat_keyword("ANALYZE");
                let statement = Box::new(self.parse_statement()?);
                if analyze {
                    Statement::ExplainAnalyze(statement)
                } else {
                    Statement::Explain(statement)
                }
            }
            "SHOW" => {
                if self.eat_keyword("TABLES") {
                    Statement::ShowTables
                } else if self.eat_keyword("INDEXES") {
                    Statement::ShowIndexes
                } else if self.eat_keyword("VIEWS") {
                    Statement::ShowViews
                } else {
                    return Err(self.error("expected TABLES, INDEXES or VIEWS after SHOW"));
                }
            }
            "DESCRIBE" | "DESC" => Statement::Describe {
                table: self.ident()?,
            },
            "BEGIN" | "START" => {
                self.eat_keyword("TRANSACTION");
                let mut level = None;
                if self.eat_keyword("ISOLATION") {
                    self.expect_keyword("LEVEL")?;
                    level = Some(if self.eat_keyword("SERIALIZABLE") {
                        IsolationLevel::Serializable
                    } else if self.eat_keyword("REPEATABLE") {
                        self.expect_keyword("READ")?;
                        IsolationLevel::Snapshot
                    } else if self.eat_keyword("READ") {
                        if self.eat_keyword("COMMITTED") || self.eat_keyword("UNCOMMITTED") {
                            IsolationLevel::ReadCommitted
                        } else {
                            return Err(self.error("expected COMMITTED or UNCOMMITTED"));
                        }
                    } else {
                        return Err(
                            self.error("expected SERIALIZABLE, REPEATABLE READ or READ COMMITTED")
                        );
                    });
                }
                Statement::Begin(level)
            }
            "COMMIT" => {
                self.eat_keyword("TRANSACTION");
                Statement::Commit
            }
            "ROLLBACK" => {
                if self.eat_keyword("TO") {
                    self.eat_keyword("SAVEPOINT");
                    Statement::RollbackToSavepoint(self.ident()?)
                } else {
                    self.eat_keyword("TRANSACTION");
                    Statement::Rollback
                }
            }
            "SAVEPOINT" => Statement::Savepoint(self.ident()?),
            "RELEASE" => {
                self.eat_keyword("SAVEPOINT");
                Statement::ReleaseSavepoint(self.ident()?)
            }
            other => return Err(self.error(format!("unsupported statement {other}"))),
        };
        self.eat_symbol(';');
        if self.position < self.tokens.len() {
            return Err(self.error("unexpected tokens after statement"));
        }
        Ok(statement)
    }

    fn parse_query(&mut self) -> Result<Statement, SqlError> {
        let mut left = self.parse_select()?;
        loop {
            let op = if self.eat_keyword("UNION") {
                if self.eat_keyword("ALL") {
                    SetOp::UnionAll
                } else {
                    SetOp::Union
                }
            } else if self.eat_keyword("INTERSECT") {
                SetOp::Intersect
            } else if self.eat_keyword("EXCEPT") {
                SetOp::Except
            } else {
                break;
            };
            self.expect_keyword("SELECT")?;
            let right = self.parse_select()?;
            left = Statement::Compound {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_create(&mut self) -> Result<Statement, SqlError> {
        if self.eat_keyword("INDEX") {
            return self.parse_create_index(false);
        }
        if self.eat_keyword("UNIQUE") {
            self.expect_keyword("INDEX")?;
            return self.parse_create_index(true);
        }
        if self.eat_keyword("VIEW") {
            let name = self.ident()?;
            self.expect_keyword("AS")?;
            if self.tokens[self.position..]
                .iter()
                .any(|token| matches!(token, Token::Word(word) if word.eq_ignore_ascii_case(&name)))
            {
                return Err(self.error("recursive views are not supported"));
            }
            let sql = render_tokens(&self.tokens[self.position..]);
            self.position = self.tokens.len();
            return Ok(Statement::CreateView { name, sql });
        }
        self.expect_keyword("TABLE")?;
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.ident()?;
        if self.eat_keyword("AS") {
            self.expect_keyword("SELECT")?;
            let query = self.parse_query()?;
            return Ok(Statement::CreateTableAs {
                name,
                query: Box::new(query),
            });
        }
        self.expect_symbol('(')?;
        let mut columns = vec![self.parse_column_def()?];
        while self.eat_symbol(',') {
            columns.push(self.parse_column_def()?);
        }
        self.expect_symbol(')')?;
        Ok(Statement::CreateTable {
            name,
            columns,
            if_not_exists,
        })
    }

    fn parse_create_index(&mut self, unique: bool) -> Result<Statement, SqlError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.ident()?;
        self.expect_keyword("ON")?;
        let table = self.ident()?;
        self.expect_symbol('(')?;
        let mut columns = vec![self.ident()?];
        while self.eat_symbol(',') {
            columns.push(self.ident()?);
        }
        self.expect_symbol(')')?;
        Ok(Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        })
    }

    fn parse_alter_type(&mut self, table: String, column: String) -> Result<Statement, SqlError> {
        let word = self.ident()?;
        let column_type =
            ColumnType::parse(&word).ok_or_else(|| self.error(format!("unknown type {word}")))?;
        Ok(Statement::AlterColumnType {
            table,
            column,
            column_type,
        })
    }

    fn parse_if_not_exists(&mut self) -> Result<bool, SqlError> {
        if self.eat_keyword("IF") {
            self.expect_keyword("NOT")?;
            self.expect_keyword("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_if_exists(&mut self) -> Result<bool, SqlError> {
        if self.eat_keyword("IF") {
            self.expect_keyword("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_drop(&mut self) -> Result<Statement, SqlError> {
        if self.eat_keyword("TABLE") {
            let if_exists = self.parse_if_exists()?;
            return Ok(Statement::DropTable {
                name: self.ident()?,
                if_exists,
            });
        }
        if self.eat_keyword("INDEX") {
            let if_exists = self.parse_if_exists()?;
            return Ok(Statement::DropIndex {
                name: self.ident()?,
                if_exists,
            });
        }
        if self.eat_keyword("VIEW") {
            let if_exists = self.parse_if_exists()?;
            return Ok(Statement::DropView {
                name: self.ident()?,
                if_exists,
            });
        }
        Err(self.error("expected TABLE, INDEX or VIEW after DROP"))
    }

    fn parse_alter(&mut self) -> Result<Statement, SqlError> {
        self.expect_keyword("TABLE")?;
        let table = self.ident()?;
        if self.eat_keyword("ADD") {
            self.eat_keyword("COLUMN");
            let column = self.parse_column_def()?;
            return Ok(Statement::AlterTableAddColumn { table, column });
        }
        if self.eat_keyword("DROP") {
            self.eat_keyword("COLUMN");
            return Ok(Statement::AlterTableDropColumn {
                table,
                column: self.ident()?,
            });
        }
        if self.eat_keyword("ALTER") {
            self.eat_keyword("COLUMN");
            let column = self.ident()?;
            if self.eat_keyword("TYPE") {
                return self.parse_alter_type(table, column);
            }
            if self.eat_keyword("SET") {
                if self.eat_keyword("DATA") {
                    self.expect_keyword("TYPE")?;
                    return self.parse_alter_type(table, column);
                }
                if self.eat_keyword("DEFAULT") {
                    let value = self.literal()?;
                    return Ok(Statement::AlterColumnDefault {
                        table,
                        column,
                        value: Some(value),
                    });
                }
                self.expect_keyword("NOT")?;
                self.expect_keyword("NULL")?;
                return Ok(Statement::AlterColumnNotNull {
                    table,
                    column,
                    not_null: true,
                });
            }
            self.expect_keyword("DROP")?;
            if self.eat_keyword("DEFAULT") {
                return Ok(Statement::AlterColumnDefault {
                    table,
                    column,
                    value: None,
                });
            }
            self.expect_keyword("NOT")?;
            self.expect_keyword("NULL")?;
            return Ok(Statement::AlterColumnNotNull {
                table,
                column,
                not_null: false,
            });
        }
        if self.eat_keyword("RENAME") {
            if self.eat_keyword("TO") {
                return Ok(Statement::AlterTableRename {
                    table,
                    to: self.ident()?,
                });
            }
            self.eat_keyword("COLUMN");
            let from = self.ident()?;
            self.expect_keyword("TO")?;
            let to = self.ident()?;
            return Ok(Statement::AlterTableRenameColumn { table, from, to });
        }
        Err(self.error("expected ADD, DROP or RENAME after ALTER TABLE"))
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef, SqlError> {
        let name = self.ident()?;
        let mut column = ColumnDef {
            name,
            column_type: ColumnType::Json,
            primary_key: false,
            not_null: false,
            unique: false,
            check: None,
            references: None,
            default: None,
        };
        if let Some(Token::Word(word)) = self.peek() {
            if let Some(column_type) = ColumnType::parse(word) {
                self.position += 1;
                column.column_type = column_type;
            }
        }
        loop {
            if self.eat_keyword("PRIMARY") {
                self.expect_keyword("KEY")?;
                column.primary_key = true;
                column.not_null = true;
                column.unique = true;
            } else if self.eat_keyword("NOT") {
                self.expect_keyword("NULL")?;
                column.not_null = true;
            } else if self.eat_keyword("UNIQUE") {
                column.unique = true;
            } else if self.eat_keyword("CHECK") {
                self.expect_symbol('(')?;
                column.check = Some(self.parse_condition()?);
                self.expect_symbol(')')?;
            } else if self.eat_keyword("DEFAULT") {
                column.default = Some(self.literal()?);
            } else if self.eat_keyword("REFERENCES") {
                let table = self.ident()?;
                self.expect_symbol('(')?;
                let referenced = self.ident()?;
                self.expect_symbol(')')?;
                column.references = Some((table, referenced));
            } else {
                break;
            }
        }
        Ok(column)
    }

    fn parse_insert(&mut self) -> Result<Statement, SqlError> {
        self.expect_keyword("INTO")?;
        let table = self.ident()?;
        if self.eat_keyword("DEFAULT") {
            self.expect_keyword("VALUES")?;
            let returning = self.parse_returning()?;
            return Ok(Statement::Insert {
                table,
                columns: Vec::new(),
                values: vec![Vec::new()],
                conflict: None,
                returning,
            });
        }
        self.expect_symbol('(')?;
        let mut columns = vec![self.ident()?];
        while self.eat_symbol(',') {
            columns.push(self.ident()?);
        }
        self.expect_symbol(')')?;
        if self.is_keyword("SELECT") {
            self.position += 1;
            let query = self.parse_query()?;
            return Ok(Statement::InsertSelect {
                table,
                columns,
                query: Box::new(query),
            });
        }
        self.expect_keyword("VALUES")?;
        let mut rows = Vec::new();
        loop {
            self.expect_symbol('(')?;
            let mut values = vec![self.literal()?];
            while self.eat_symbol(',') {
                values.push(self.literal()?);
            }
            self.expect_symbol(')')?;
            if columns.len() != values.len() {
                return Err(self.error("column/value count mismatch"));
            }
            rows.push(values);
            if !self.eat_symbol(',') {
                break;
            }
        }

        let mut conflict = None;
        if self.eat_keyword("ON") {
            self.expect_keyword("CONFLICT")?;
            if self.eat_symbol('(') {
                self.ident()?;
                self.expect_symbol(')')?;
            }
            self.expect_keyword("DO")?;
            if self.eat_keyword("NOTHING") {
                conflict = Some(ConflictAction::DoNothing);
            } else {
                self.expect_keyword("UPDATE")?;
                self.expect_keyword("SET")?;
                let mut assignments = Vec::new();
                loop {
                    let column = self.ident()?;
                    let op = self.next_op()?;
                    if op != "=" {
                        return Err(self.error("expected = in ON CONFLICT DO UPDATE"));
                    }
                    assignments.push((column, self.literal()?));
                    if !self.eat_symbol(',') {
                        break;
                    }
                }
                conflict = Some(ConflictAction::DoUpdate(assignments));
            }
        }

        let returning = self.parse_returning()?;
        Ok(Statement::Insert {
            table,
            columns,
            values: rows,
            conflict,
            returning,
        })
    }

    fn parse_returning(&mut self) -> Result<Option<Projection>, SqlError> {
        if !self.eat_keyword("RETURNING") {
            return Ok(None);
        }
        let projection = if self.eat_symbol('*') {
            Projection::All
        } else {
            let mut items = vec![SelectItem::Column {
                name: self.column_ref()?,
                alias: self.parse_alias()?,
            }];
            while self.eat_symbol(',') {
                items.push(SelectItem::Column {
                    name: self.column_ref()?,
                    alias: self.parse_alias()?,
                });
            }
            Projection::Items(items)
        };
        Ok(Some(projection))
    }

    fn parse_select(&mut self) -> Result<Statement, SqlError> {
        let distinct = self.eat_keyword("DISTINCT");
        let projection = if self.eat_symbol('*') {
            Projection::All
        } else {
            let mut items = vec![self.parse_select_item()?];
            while self.eat_symbol(',') {
                items.push(self.parse_select_item()?);
            }
            Projection::Items(items)
        };
        let (table, alias) = if self.eat_keyword("FROM") {
            let table = self.ident()?;
            let alias = self.parse_table_alias()?;
            (table, alias)
        } else {
            (String::new(), None)
        };

        let mut joins = Vec::new();
        loop {
            let kind = if self.eat_keyword("INNER") {
                self.expect_keyword("JOIN")?;
                JoinKind::Inner
            } else if self.eat_keyword("LEFT") {
                self.eat_keyword("OUTER");
                self.expect_keyword("JOIN")?;
                JoinKind::Left
            } else if self.eat_keyword("RIGHT") {
                self.eat_keyword("OUTER");
                self.expect_keyword("JOIN")?;
                JoinKind::Right
            } else if self.eat_keyword("FULL") {
                self.eat_keyword("OUTER");
                self.expect_keyword("JOIN")?;
                JoinKind::Full
            } else if self.eat_keyword("JOIN") {
                JoinKind::Inner
            } else {
                break;
            };
            let join_table = self.ident()?;
            let join_alias = self.parse_table_alias()?;
            self.expect_keyword("ON")?;
            let left = self.column_ref()?;
            let op = self.next_op()?;
            if op != "=" {
                return Err(self.error("only equality joins are supported"));
            }
            let right = self.column_ref()?;
            joins.push(Join {
                table: join_table,
                alias: join_alias,
                left,
                right,
                kind,
            });
        }

        let filter = if self.eat_keyword("WHERE") {
            Some(self.parse_condition()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.eat_keyword("GROUP") {
            self.expect_keyword("BY")?;
            loop {
                group_by.push(self.column_ref()?);
                if !self.eat_symbol(',') {
                    break;
                }
            }
        }
        let having = if self.eat_keyword("HAVING") {
            Some(self.parse_having_condition()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_keyword("ORDER") {
            self.expect_keyword("BY")?;
            loop {
                let column = self.column_ref()?;
                let ascending = if self.eat_keyword("DESC") {
                    false
                } else {
                    self.eat_keyword("ASC");
                    true
                };
                let nulls_first = if self.eat_keyword("NULLS") {
                    if self.eat_keyword("FIRST") {
                        Some(true)
                    } else {
                        self.expect_keyword("LAST")?;
                        Some(false)
                    }
                } else {
                    None
                };
                order_by.push(OrderSpec {
                    column,
                    ascending,
                    nulls_first,
                });
                if !self.eat_symbol(',') {
                    break;
                }
            }
        }
        let limit = if self.eat_keyword("LIMIT") {
            Some(self.unsigned_number()?)
        } else {
            None
        };
        let offset = if self.eat_keyword("OFFSET") {
            Some(self.unsigned_number()?)
        } else {
            None
        };
        Ok(Statement::Select {
            table,
            alias,
            projection,
            filter,
            joins,
            group_by,
            having,
            distinct,
            order_by,
            limit,
            offset,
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
            let value = self.parse_assignment_value()?;
            assignments.push((column, value));
            if !self.eat_symbol(',') {
                break;
            }
        }
        let from = if self.eat_keyword("FROM") {
            Some(self.ident()?)
        } else {
            None
        };
        let filter = if self.eat_keyword("WHERE") {
            Some(self.parse_condition()?)
        } else {
            None
        };
        let returning = self.parse_returning()?;
        Ok(Statement::Update {
            table,
            assignments,
            from,
            filter,
            returning,
        })
    }

    fn parse_assignment_value(&mut self) -> Result<AssignmentValue, SqlError> {
        match self.peek() {
            Some(Token::Str(_)) | Some(Token::Number(_)) => {
                Ok(AssignmentValue::Literal(self.literal()?))
            }
            Some(Token::Word(word))
                if matches!(
                    word.to_ascii_uppercase().as_str(),
                    "TRUE" | "FALSE" | "NULL"
                ) =>
            {
                Ok(AssignmentValue::Literal(self.literal()?))
            }
            _ => Ok(AssignmentValue::Column(self.column_ref()?)),
        }
    }

    fn parse_delete(&mut self) -> Result<Statement, SqlError> {
        self.expect_keyword("FROM")?;
        let table = self.ident()?;
        let using = if self.eat_keyword("USING") {
            Some(self.ident()?)
        } else {
            None
        };
        let filter = if self.eat_keyword("WHERE") {
            Some(self.parse_condition()?)
        } else {
            None
        };
        let returning = self.parse_returning()?;
        Ok(Statement::Delete {
            table,
            using,
            filter,
            returning,
        })
    }

    fn parse_select_item(&mut self) -> Result<SelectItem, SqlError> {
        if self.eat_keyword("CASE") {
            let mut whens = Vec::new();
            while self.eat_keyword("WHEN") {
                let condition = self.parse_condition()?;
                self.expect_keyword("THEN")?;
                whens.push((condition, self.literal()?));
            }
            if whens.is_empty() {
                return Err(self.error("CASE requires at least one WHEN"));
            }
            let else_value = if self.eat_keyword("ELSE") {
                Some(self.literal()?)
            } else {
                None
            };
            self.expect_keyword("END")?;
            let alias = self.parse_alias()?;
            return Ok(SelectItem::Case {
                whens,
                else_value,
                alias,
            });
        }
        match self.peek() {
            Some(Token::Str(_)) | Some(Token::Number(_)) => {
                let value = self.literal()?;
                let alias = self.parse_alias()?;
                return Ok(SelectItem::Literal { value, alias });
            }
            Some(Token::Word(word))
                if matches!(
                    word.to_ascii_uppercase().as_str(),
                    "TRUE" | "FALSE" | "NULL"
                ) =>
            {
                let value = self.literal()?;
                let alias = self.parse_alias()?;
                return Ok(SelectItem::Literal { value, alias });
            }
            _ => {}
        }
        if let Some(Token::Word(word)) = self.peek() {
            if let Some(function) = ScalarFn::parse(word) {
                self.position += 1;
                let mut args = Vec::new();
                if self.eat_symbol('(') {
                    if !matches!(self.peek(), Some(Token::Symbol(')'))) {
                        args.push(self.parse_argument()?);
                        while self.eat_symbol(',') {
                            args.push(self.parse_argument()?);
                        }
                    }
                    self.expect_symbol(')')?;
                } else if !matches!(
                    function,
                    ScalarFn::CurrentDate | ScalarFn::CurrentTimestamp | ScalarFn::Now
                ) {
                    return Err(self.error(format!("{} requires parentheses", function.as_str())));
                }
                let alias = self.parse_alias()?;
                return Ok(SelectItem::Function {
                    function,
                    args,
                    alias,
                });
            }
        }
        if let Some(Token::Word(word)) = self.peek() {
            let upper = word.to_ascii_uppercase();
            let aggregate = match upper.as_str() {
                "COUNT" => Some(AggregateFn::Count),
                "SUM" => Some(AggregateFn::Sum),
                "AVG" => Some(AggregateFn::Avg),
                "MIN" => Some(AggregateFn::Min),
                "MAX" => Some(AggregateFn::Max),
                _ => None,
            };
            let window = match upper.as_str() {
                "ROW_NUMBER" => Some(WindowFn::RowNumber),
                "RANK" => Some(WindowFn::Rank),
                "DENSE_RANK" => Some(WindowFn::DenseRank),
                _ => None,
            };
            if aggregate.is_some() || window.is_some() {
                self.position += 1;
                self.expect_symbol('(')?;
                let distinct = self.eat_keyword("DISTINCT");
                let empty_window_args =
                    window.is_some() && matches!(self.peek(), Some(Token::Symbol(')')));
                let column = if self.eat_symbol('*') || empty_window_args {
                    None
                } else {
                    Some(self.column_ref()?)
                };
                self.expect_symbol(')')?;
                let filter = if self.eat_keyword("FILTER") {
                    self.expect_symbol('(')?;
                    self.expect_keyword("WHERE")?;
                    let condition = self.parse_condition()?;
                    self.expect_symbol(')')?;
                    Some(condition)
                } else {
                    None
                };
                if self.eat_keyword("OVER") {
                    if filter.is_some() {
                        return Err(self.error("FILTER is not supported together with OVER"));
                    }
                    let (partition_by, order) = self.parse_window_spec()?;
                    let function = match (aggregate, window) {
                        (Some(aggregate), _) => WindowFn::Aggregate(aggregate),
                        (_, Some(window)) => window,
                        _ => unreachable!("one function is always set"),
                    };
                    let alias = self.parse_alias()?;
                    return Ok(SelectItem::Window {
                        function,
                        column,
                        distinct,
                        partition_by,
                        order,
                        alias,
                    });
                }
                if let Some(window) = window {
                    return Err(self.error(format!("{window:?} requires an OVER clause")));
                }
                let alias = self.parse_alias()?;
                return Ok(SelectItem::Aggregate {
                    function: aggregate.expect("checked above"),
                    column,
                    distinct,
                    filter,
                    alias,
                });
            }
        }
        let name = self.column_ref()?;
        let alias = self.parse_alias()?;
        Ok(SelectItem::Column { name, alias })
    }

    fn parse_argument(&mut self) -> Result<Argument, SqlError> {
        match self.peek() {
            Some(Token::Str(_)) | Some(Token::Number(_)) => Ok(Argument::Literal(self.literal()?)),
            Some(Token::Word(word))
                if matches!(
                    word.to_ascii_uppercase().as_str(),
                    "TRUE" | "FALSE" | "NULL"
                ) =>
            {
                Ok(Argument::Literal(self.literal()?))
            }
            _ => Ok(Argument::Column(self.column_ref()?)),
        }
    }

    fn parse_table_alias(&mut self) -> Result<Option<String>, SqlError> {
        if self.eat_keyword("AS") {
            return Ok(Some(self.ident()?));
        }
        match self.peek() {
            Some(Token::Word(word)) if !is_reserved_table_word(word) => {
                let alias = word.clone();
                self.position += 1;
                Ok(Some(alias))
            }
            _ => Ok(None),
        }
    }

    fn parse_window_spec(&mut self) -> Result<WindowSpec, SqlError> {
        self.expect_symbol('(')?;
        let partition_by = if self.eat_keyword("PARTITION") {
            self.expect_keyword("BY")?;
            Some(self.column_ref()?)
        } else {
            None
        };
        let order = if self.eat_keyword("ORDER") {
            self.expect_keyword("BY")?;
            let column = self.column_ref()?;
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
        self.expect_symbol(')')?;
        Ok((partition_by, order))
    }

    fn parse_alias(&mut self) -> Result<Option<String>, SqlError> {
        if self.eat_keyword("AS") {
            Ok(Some(self.ident()?))
        } else {
            Ok(None)
        }
    }

    fn column_ref(&mut self) -> Result<String, SqlError> {
        let first = self.ident()?;
        if self.eat_symbol('.') {
            let second = self.ident()?;
            return Ok(format!("{first}.{second}"));
        }
        Ok(first)
    }

    fn unsigned_number(&mut self) -> Result<usize, SqlError> {
        match self.next() {
            Some(Token::Number(number)) if number >= 0.0 => Ok(number as usize),
            _ => Err(self.error("expected a non-negative number")),
        }
    }

    fn parse_exists(&mut self, negated: bool) -> Result<Condition, SqlError> {
        self.expect_symbol('(')?;
        self.expect_keyword("SELECT")?;
        let statement = self.parse_query()?;
        self.expect_symbol(')')?;
        Ok(Condition::Exists {
            statement: Box::new(statement),
            negated,
        })
    }

    fn parse_having_condition(&mut self) -> Result<Condition, SqlError> {
        let column = self.parse_having_operand()?;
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

    fn parse_having_operand(&mut self) -> Result<String, SqlError> {
        let function = match self.peek() {
            Some(Token::Word(word)) => match word.to_ascii_uppercase().as_str() {
                "COUNT" => Some(AggregateFn::Count),
                "SUM" => Some(AggregateFn::Sum),
                "AVG" => Some(AggregateFn::Avg),
                "MIN" => Some(AggregateFn::Min),
                "MAX" => Some(AggregateFn::Max),
                _ => None,
            },
            _ => None,
        };
        if let Some(function) = function {
            self.position += 1;
            self.expect_symbol('(')?;
            let column = if self.eat_symbol('*') {
                None
            } else {
                Some(self.column_ref()?)
            };
            self.expect_symbol(')')?;
            return Ok(aggregate_name(function, column.as_deref()));
        }
        self.column_ref()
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
        if self.eat_keyword("EXISTS") {
            return self.parse_exists(false);
        }
        let leading_not = self.eat_keyword("NOT");
        if leading_not && self.eat_keyword("EXISTS") {
            return self.parse_exists(true);
        }
        let column = self.column_ref()?;
        let negated = leading_not || self.eat_keyword("NOT");
        if self.eat_keyword("IN") {
            self.expect_symbol('(')?;
            if self.is_keyword("SELECT") {
                self.position += 1;
                let statement = self.parse_query()?;
                self.expect_symbol(')')?;
                return Ok(Condition::InSubquery {
                    column,
                    statement: Box::new(statement),
                    negated,
                });
            }
            let mut values = vec![self.literal()?];
            while self.eat_symbol(',') {
                values.push(self.literal()?);
            }
            self.expect_symbol(')')?;
            return Ok(Condition::In {
                column,
                values,
                negated,
            });
        }
        if self.eat_keyword("LIKE") {
            let pattern = match self.literal()? {
                Value::String(pattern) => pattern,
                _ => return Err(self.error("LIKE needs a string pattern")),
            };
            return Ok(Condition::Like {
                column,
                pattern,
                negated,
            });
        }
        if self.eat_keyword("BETWEEN") {
            let low = self.literal()?;
            self.expect_keyword("AND")?;
            let high = self.literal()?;
            let lower = Condition::Compare {
                column: column.clone(),
                op: Comparison::GtEq,
                value: low,
            };
            let upper = Condition::Compare {
                column,
                op: Comparison::LtEq,
                value: high,
            };
            return Ok(if negated {
                Condition::Or(Box::new(lower), Box::new(upper))
            } else {
                Condition::And(Box::new(lower), Box::new(upper))
            });
        }
        if negated {
            return Err(self.error("expected IN, LIKE or BETWEEN after NOT"));
        }
        let op = match self.next_op()?.as_str() {
            "=" => Comparison::Eq,
            "!=" => Comparison::NotEq,
            "<" => Comparison::Lt,
            "<=" => Comparison::LtEq,
            ">" => Comparison::Gt,
            ">=" => Comparison::GtEq,
            other => return Err(self.error(format!("unsupported operator {other}"))),
        };
        match self.peek() {
            Some(Token::Str(_)) | Some(Token::Number(_)) => Ok(Condition::Compare {
                column,
                op,
                value: self.literal()?,
            }),
            Some(Token::Word(word))
                if matches!(
                    word.to_ascii_uppercase().as_str(),
                    "TRUE" | "FALSE" | "NULL"
                ) =>
            {
                Ok(Condition::Compare {
                    column,
                    op,
                    value: self.literal()?,
                })
            }
            _ => Ok(Condition::ColumnCompare {
                left: column,
                op,
                right: self.column_ref()?,
            }),
        }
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

fn is_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && value[0..4].parse::<u32>().is_ok()
        && value[5..7]
            .parse::<u32>()
            .is_ok_and(|month| (1..=12).contains(&month))
        && value[8..10]
            .parse::<u32>()
            .is_ok_and(|day| (1..=31).contains(&day))
}

fn is_timestamp(value: &str) -> bool {
    match value.split_once(['T', ' ']) {
        Some((date, time)) => {
            is_date(date)
                && time.len() >= 8
                && time[0..2].parse::<u32>().is_ok()
                && time.as_bytes()[2] == b':'
                && time[3..5].parse::<u32>().is_ok_and(|minutes| minutes < 60)
                && time.as_bytes()[5] == b':'
        }
        None => false,
    }
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_position = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_position + 2) / 5 + 1) as u32;
    let month = if month_position < 10 {
        month_position + 3
    } else {
        month_position - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn now_parts() -> (i64, u32, u32, u32, u32, u32) {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let remainder = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    (
        year,
        month,
        day,
        (remainder / 3600) as u32,
        ((remainder % 3600) / 60) as u32,
        (remainder % 60) as u32,
    )
}

fn is_reserved_table_word(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "WHERE"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "ON"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "SET"
            | "RETURNING"
            | "VALUES"
            | "FILTER"
            | "OVER"
    )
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

fn resolve_condition(
    db: &mut MateoDB,
    condition: Condition,
    ctes: &HashMap<String, Vec<Value>>,
) -> Result<Condition, SqlError> {
    Ok(match condition {
        Condition::InSubquery {
            column,
            statement,
            negated,
        } => {
            let result = run_with(db, *statement, ctes)?;
            let values = match result {
                QueryResult::Rows(rows) => rows
                    .into_iter()
                    .filter_map(|row| match row {
                        Value::Object(map) if map.len() == 1 => {
                            map.into_iter().next().map(|(_, value)| value)
                        }
                        _ => None,
                    })
                    .collect(),
                _ => return Err(SqlError::Execution("subquery must return rows".to_string())),
            };
            Condition::In {
                column,
                values,
                negated,
            }
        }
        Condition::Exists { statement, negated } => {
            let result = run_with(db, *statement, ctes)?;
            let exists = matches!(result, QueryResult::Rows(rows) if !rows.is_empty());
            Condition::Constant(exists != negated)
        }
        Condition::And(left, right) => Condition::And(
            Box::new(resolve_condition(db, *left, ctes)?),
            Box::new(resolve_condition(db, *right, ctes)?),
        ),
        Condition::Or(left, right) => Condition::Or(
            Box::new(resolve_condition(db, *left, ctes)?),
            Box::new(resolve_condition(db, *right, ctes)?),
        ),
        other => other,
    })
}

fn indexes_for_table(db: &MateoDB, table: &str) -> Vec<(String, Vec<String>, bool)> {
    db.entries(INDEX_COLLECTION)
        .into_iter()
        .filter_map(|(name, value)| {
            if value.get("table").and_then(Value::as_str) != Some(table) {
                return None;
            }
            let columns = value
                .get("columns")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            Some((
                name.to_string(),
                columns,
                value
                    .get("unique")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ))
        })
        .collect()
}

fn has_declared_index(db: &MateoDB, table: &str, filter: Option<&Condition>) -> bool {
    let Some(Condition::Compare { column, op, value }) = filter else {
        return false;
    };
    let indexable = matches!(
        op,
        Comparison::Eq | Comparison::Lt | Comparison::LtEq | Comparison::Gt | Comparison::GtEq
    );
    indexable
        && IndexKey::from_value(value).is_some()
        && indexes_for_table(db, table)
            .iter()
            .any(|(_, columns, _)| columns.first().map(String::as_str) == Some(column.as_str()))
}

fn create_index(
    db: &mut MateoDB,
    name: &str,
    table: &str,
    columns: Vec<String>,
    unique: bool,
    if_not_exists: bool,
) -> Result<QueryResult, SqlError> {
    ensure_table(db, table)?;
    if db.get(INDEX_COLLECTION, name).is_some() {
        if if_not_exists {
            return Ok(QueryResult::Ok);
        }
        return Err(SqlError::Execution(format!("index {name} already exists")));
    }
    if unique {
        let mut index = crate::index::SecondaryIndex::new();
        let column_refs: Vec<&str> = columns.iter().map(String::as_str).collect();
        for (key, row) in db.entries(table) {
            index.insert(key.to_string(), row, &column_refs);
        }
        if index.has_duplicates() {
            return Err(SqlError::Execution(format!(
                "cannot create unique index {name}: duplicate values"
            )));
        }
    }
    db.set(
        INDEX_COLLECTION,
        name,
        json!({ "table": table, "columns": columns, "unique": unique }),
    )?;
    Ok(QueryResult::Ok)
}

fn drop_index(db: &mut MateoDB, name: &str, if_exists: bool) -> Result<QueryResult, SqlError> {
    if !db.delete(INDEX_COLLECTION, name)? {
        if if_exists {
            return Ok(QueryResult::Ok);
        }
        return Err(SqlError::Execution(format!("index {name} does not exist")));
    }
    Ok(QueryResult::Ok)
}

fn create_view(db: &mut MateoDB, name: &str, sql: &str) -> Result<QueryResult, SqlError> {
    if db.get(VIEW_COLLECTION, name).is_some() {
        return Err(SqlError::Execution(format!("view {name} already exists")));
    }
    db.set(VIEW_COLLECTION, name, json!(sql))?;
    Ok(QueryResult::Ok)
}

fn drop_view(db: &mut MateoDB, name: &str, if_exists: bool) -> Result<QueryResult, SqlError> {
    if !db.delete(VIEW_COLLECTION, name)? {
        if if_exists {
            return Ok(QueryResult::Ok);
        }
        return Err(SqlError::Execution(format!("view {name} does not exist")));
    }
    Ok(QueryResult::Ok)
}

fn drop_column(db: &mut MateoDB, table: &str, column: &str) -> Result<QueryResult, SqlError> {
    let mut schema = load_schema(db, table)?;
    let before = schema.columns.len();
    schema.columns.retain(|existing| existing.name != column);
    if schema.columns.len() == before {
        return Err(SqlError::Execution(format!(
            "column {column} does not exist in {table}"
        )));
    }
    for key in db.keys(table) {
        if let Some(mut row) = db.get(table, &key).cloned() {
            if let Some(object) = row.as_object_mut() {
                object.remove(column);
            }
            db.set(table, &key, row)?;
        }
    }
    db.set(SCHEMA_COLLECTION, table, schema.to_json())?;
    Ok(QueryResult::Ok)
}

fn rename_column(
    db: &mut MateoDB,
    table: &str,
    from: &str,
    to: &str,
) -> Result<QueryResult, SqlError> {
    let mut schema = load_schema(db, table)?;
    let Some(column) = schema.columns.iter_mut().find(|column| column.name == from) else {
        return Err(SqlError::Execution(format!(
            "column {from} does not exist in {table}"
        )));
    };
    column.name = to.to_string();
    for key in db.keys(table) {
        if let Some(mut row) = db.get(table, &key).cloned() {
            if let Some(object) = row.as_object_mut() {
                if let Some(value) = object.remove(from) {
                    object.insert(to.to_string(), value);
                }
            }
            db.set(table, &key, row)?;
        }
    }
    db.set(SCHEMA_COLLECTION, table, schema.to_json())?;
    for (index_name, columns, unique) in indexes_for_table(db, table) {
        if columns.iter().any(|column| column == from) {
            let columns: Vec<String> = columns
                .into_iter()
                .map(|column| {
                    if column == from {
                        to.to_string()
                    } else {
                        column
                    }
                })
                .collect();
            db.set(
                INDEX_COLLECTION,
                &index_name,
                json!({ "table": table, "columns": columns, "unique": unique }),
            )?;
        }
    }
    Ok(QueryResult::Ok)
}

fn rename_table(db: &mut MateoDB, table: &str, to: &str) -> Result<QueryResult, SqlError> {
    let schema = load_schema(db, table)?;
    if db.get(SCHEMA_COLLECTION, to).is_some() {
        return Err(SqlError::Execution(format!("table {to} already exists")));
    }
    for key in db.keys(table) {
        if let Some(row) = db.get(table, &key).cloned() {
            db.set(to, &key, row)?;
            db.delete(table, &key)?;
        }
    }
    db.set(SCHEMA_COLLECTION, to, schema.to_json())?;
    db.delete(SCHEMA_COLLECTION, table)?;
    let indexes = indexes_for_table(db, table);
    for (name, columns, unique) in indexes {
        db.set(
            INDEX_COLLECTION,
            &name,
            json!({ "table": to, "columns": columns, "unique": unique }),
        )?;
    }
    Ok(QueryResult::Ok)
}

fn alter_column_default(
    db: &mut MateoDB,
    table: &str,
    column: &str,
    value: Option<Value>,
) -> Result<QueryResult, SqlError> {
    let mut schema = load_schema(db, table)?;
    let Some(definition) = schema
        .columns
        .iter_mut()
        .find(|definition| definition.name == column)
    else {
        return Err(SqlError::Execution(format!(
            "column {column} does not exist in {table}"
        )));
    };
    definition.default = value;
    db.set(SCHEMA_COLLECTION, table, schema.to_json())?;
    Ok(QueryResult::Ok)
}

fn show_tables(db: &MateoDB) -> Result<QueryResult, SqlError> {
    let mut rows: Vec<Value> = db
        .entries(SCHEMA_COLLECTION)
        .into_iter()
        .map(|(name, _)| json!({ "table": name, "kind": "table" }))
        .collect();
    rows.extend(
        db.entries(VIEW_COLLECTION)
            .into_iter()
            .map(|(name, _)| json!({ "table": name, "kind": "view" })),
    );
    Ok(QueryResult::Rows(rows))
}

fn alter_column_not_null(
    db: &mut MateoDB,
    table: &str,
    column: &str,
    not_null: bool,
) -> Result<QueryResult, SqlError> {
    let mut schema = load_schema(db, table)?;
    if not_null {
        for (key, row) in db.entries(table) {
            if row.get(column).is_none_or(Value::is_null) {
                return Err(SqlError::Execution(format!(
                    "cannot SET NOT NULL: row {key} has no value for {column}"
                )));
            }
        }
    }
    let Some(definition) = schema
        .columns
        .iter_mut()
        .find(|definition| definition.name == column)
    else {
        return Err(SqlError::Execution(format!(
            "column {column} does not exist in {table}"
        )));
    };
    definition.not_null = not_null;
    db.set(SCHEMA_COLLECTION, table, schema.to_json())?;
    Ok(QueryResult::Ok)
}

fn alter_column_type(
    db: &mut MateoDB,
    table: &str,
    column: &str,
    column_type: ColumnType,
) -> Result<QueryResult, SqlError> {
    let mut schema = load_schema(db, table)?;
    for (key, row) in db.entries(table) {
        if let Some(value) = row.get(column) {
            if !value.is_null() && !column_type.matches(value) {
                return Err(SqlError::Execution(format!(
                    "cannot change type: row {key} does not match {}",
                    column_type.as_str()
                )));
            }
        }
    }
    let Some(definition) = schema
        .columns
        .iter_mut()
        .find(|definition| definition.name == column)
    else {
        return Err(SqlError::Execution(format!(
            "column {column} does not exist in {table}"
        )));
    };
    definition.column_type = column_type;
    db.set(SCHEMA_COLLECTION, table, schema.to_json())?;
    Ok(QueryResult::Ok)
}

fn show_indexes(db: &MateoDB) -> Result<QueryResult, SqlError> {
    let rows: Vec<Value> = db
        .entries(INDEX_COLLECTION)
        .into_iter()
        .map(|(name, value)| {
            json!({
                "index": name,
                "table": value.get("table").cloned().unwrap_or(Value::Null),
                "columns": value.get("columns").cloned().unwrap_or(Value::Null),
                "unique": value.get("unique").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect();
    Ok(QueryResult::Rows(rows))
}

fn show_views(db: &MateoDB) -> Result<QueryResult, SqlError> {
    let rows: Vec<Value> = db
        .entries(VIEW_COLLECTION)
        .into_iter()
        .map(|(name, sql)| json!({ "view": name, "sql": sql }))
        .collect();
    Ok(QueryResult::Rows(rows))
}

fn describe(db: &MateoDB, table: &str) -> Result<QueryResult, SqlError> {
    if db.get(SCHEMA_COLLECTION, table).is_none() {
        if let Some(sql) = db.get(VIEW_COLLECTION, table) {
            return Ok(QueryResult::Rows(vec![
                json!({ "view": table, "sql": sql }),
            ]));
        }
    }
    let schema = load_schema(db, table)?;
    let rows: Vec<Value> = schema
        .columns
        .iter()
        .map(|column| {
            json!({
                "name": column.name,
                "type": column.column_type.as_str(),
                "primary_key": column.primary_key,
                "not_null": column.not_null,
                "unique": column.unique,
                "default": column.default,
            })
        })
        .collect();
    Ok(QueryResult::Rows(rows))
}

fn drop_table(db: &mut MateoDB, name: &str, if_exists: bool) -> Result<QueryResult, SqlError> {
    if db.get(SCHEMA_COLLECTION, name).is_none() {
        if if_exists {
            return Ok(QueryResult::Ok);
        }
        return Err(SqlError::Execution(format!("table {name} does not exist")));
    }
    for key in db.keys(name) {
        db.delete(name, &key)?;
    }
    db.delete(SCHEMA_COLLECTION, name)?;
    let indexes: Vec<String> = indexes_for_table(db, name)
        .into_iter()
        .map(|(index, _, _)| index)
        .collect();
    for index in indexes {
        db.delete(INDEX_COLLECTION, &index)?;
    }
    Ok(QueryResult::Ok)
}

fn add_column(db: &mut MateoDB, table: &str, column: ColumnDef) -> Result<QueryResult, SqlError> {
    let mut schema = load_schema(db, table)?;
    if schema
        .columns
        .iter()
        .any(|existing| existing.name == column.name)
    {
        return Err(SqlError::Execution(format!(
            "column {} already exists",
            column.name
        )));
    }
    schema.columns.push(column);
    db.set(SCHEMA_COLLECTION, table, schema.to_json())?;
    Ok(QueryResult::Ok)
}

fn truncate(db: &mut MateoDB, table: &str) -> Result<QueryResult, SqlError> {
    ensure_table(db, table)?;
    let keys = db.keys(table);
    let count = keys.len();
    for key in keys {
        db.delete(table, &key)?;
    }
    Ok(QueryResult::Affected(count))
}

fn validate_unique_indexes(
    db: &MateoDB,
    table: &str,
    row: &Value,
    ignore_key: Option<&str>,
) -> Result<(), SqlError> {
    for (name, columns, unique) in indexes_for_table(db, table) {
        if !unique {
            continue;
        }
        if columns
            .iter()
            .any(|column| row.get(column).is_none_or(Value::is_null))
        {
            continue;
        }
        let duplicated = db.entries(table).into_iter().any(|(key, existing)| {
            ignore_key != Some(key)
                && columns
                    .iter()
                    .all(|column| existing.get(column) == row.get(column))
        });
        if duplicated {
            return Err(SqlError::Execution(format!(
                "UNIQUE index {name} violated on {table}"
            )));
        }
    }
    Ok(())
}

fn explain(db: &MateoDB, statement: &Statement) -> Result<QueryResult, SqlError> {
    Ok(QueryResult::Rows(vec![explain_value(db, statement)]))
}

fn explain_value(db: &MateoDB, statement: &Statement) -> Value {
    match statement {
        Statement::Select {
            table,
            filter,
            joins,
            ..
        } => {
            if joins.is_empty() {
                match plan(
                    filter.as_ref(),
                    db.in_transaction(),
                    has_declared_index(db, table, filter.as_ref()),
                ) {
                    Plan::Index { column, op, .. } => json!({
                        "plan": "IndexScan",
                        "table": table,
                        "column": column,
                        "operator": op.as_str(),
                    }),
                    Plan::Scan => json!({ "plan": "SeqScan", "table": table }),
                }
            } else {
                json!({ "plan": "JoinScan", "table": table })
            }
        }
        Statement::Update { table, .. } => json!({ "plan": "UpdateScan", "table": table }),
        Statement::Delete { table, .. } => json!({ "plan": "DeleteScan", "table": table }),
        Statement::Insert { table, .. } => json!({ "plan": "Insert", "table": table }),
        _ => json!({ "plan": "NonQueryStatement" }),
    }
}

fn run(db: &mut MateoDB, statement: Statement) -> Result<QueryResult, SqlError> {
    run_with(db, statement, &HashMap::new())
}

fn run_with(
    db: &mut MateoDB,
    statement: Statement,
    ctes: &HashMap<String, Vec<Value>>,
) -> Result<QueryResult, SqlError> {
    match statement {
        Statement::With {
            ctes: definitions,
            query,
        } => {
            let mut context = HashMap::new();
            for (name, definition) in definitions {
                let result = run_with(db, definition, &context)?;
                let rows = match result {
                    QueryResult::Rows(rows) => rows,
                    _ => {
                        return Err(SqlError::Execution(
                            "CTE must be a SELECT statement".to_string(),
                        ))
                    }
                };
                context.insert(name, rows);
            }
            run_with(db, *query, &context)
        }
        Statement::CreateTable {
            name,
            columns,
            if_not_exists,
        } => create_table(db, &name, &columns, if_not_exists),
        Statement::Insert {
            table,
            columns,
            values,
            conflict,
            returning,
        } => insert(db, &table, columns, values, conflict, returning),
        Statement::InsertSelect {
            table,
            columns,
            query,
        } => {
            let result = run_with(db, *query, ctes)?;
            let rows = match result {
                QueryResult::Rows(rows) => rows,
                _ => {
                    return Err(SqlError::Execution(
                        "INSERT ... SELECT requires a SELECT".to_string(),
                    ))
                }
            };
            let mut affected = 0;
            for row in rows {
                let values: Vec<Value> = columns
                    .iter()
                    .map(|column| row.get(column).cloned().unwrap_or(Value::Null))
                    .collect();
                if let QueryResult::Affected(count) =
                    insert(db, &table, columns.clone(), vec![values], None, None)?
                {
                    affected += count;
                }
            }
            Ok(QueryResult::Affected(affected))
        }
        Statement::Select {
            table,
            alias,
            projection,
            filter,
            joins,
            group_by,
            having,
            distinct,
            order_by,
            limit,
            offset,
        } => select(
            db,
            &table,
            alias.as_deref(),
            &projection,
            filter.as_ref(),
            &joins,
            &group_by,
            having.as_ref(),
            distinct,
            &order_by,
            limit,
            offset,
            ctes,
        ),
        Statement::Update {
            table,
            assignments,
            from,
            filter,
            returning,
        } => update(
            db,
            &table,
            assignments,
            from.as_deref(),
            filter.as_ref(),
            returning,
        ),
        Statement::Delete {
            table,
            using,
            filter,
            returning,
        } => delete(db, &table, using.as_deref(), filter.as_ref(), returning),
        Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        } => create_index(db, &name, &table, columns, unique, if_not_exists),
        Statement::DropTable { name, if_exists } => drop_table(db, &name, if_exists),
        Statement::DropIndex { name, if_exists } => drop_index(db, &name, if_exists),
        Statement::CreateView { name, sql } => create_view(db, &name, &sql),
        Statement::DropView { name, if_exists } => drop_view(db, &name, if_exists),
        Statement::AlterTableAddColumn { table, column } => add_column(db, &table, column),
        Statement::AlterTableDropColumn { table, column } => drop_column(db, &table, &column),
        Statement::AlterTableRenameColumn { table, from, to } => {
            rename_column(db, &table, &from, &to)
        }
        Statement::AlterTableRename { table, to } => rename_table(db, &table, &to),
        Statement::AlterColumnDefault {
            table,
            column,
            value,
        } => alter_column_default(db, &table, &column, value),
        Statement::AlterColumnNotNull {
            table,
            column,
            not_null,
        } => alter_column_not_null(db, &table, &column, not_null),
        Statement::AlterColumnType {
            table,
            column,
            column_type,
        } => alter_column_type(db, &table, &column, column_type),
        Statement::CreateTableAs { name, query } => {
            if db.get(SCHEMA_COLLECTION, &name).is_some() {
                return Err(SqlError::Execution(format!("table {name} already exists")));
            }
            let result = run_with(db, *query, ctes)?;
            let rows = match result {
                QueryResult::Rows(rows) => rows,
                _ => {
                    return Err(SqlError::Execution(
                        "CREATE TABLE AS requires a SELECT".to_string(),
                    ))
                }
            };
            let columns: Vec<ColumnDef> = rows
                .first()
                .and_then(Value::as_object)
                .map(|object| {
                    object
                        .keys()
                        .map(|column| ColumnDef {
                            name: column.clone(),
                            column_type: ColumnType::Json,
                            primary_key: false,
                            not_null: false,
                            unique: false,
                            check: None,
                            references: None,
                            default: None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            db.set(SCHEMA_COLLECTION, &name, Schema { columns }.to_json())?;
            let mut affected = 0;
            for row in rows {
                let (columns, values): (Vec<String>, Vec<Value>) = match row {
                    Value::Object(object) => object.into_iter().unzip(),
                    _ => continue,
                };
                if let QueryResult::Affected(count) =
                    insert(db, &name, columns, vec![values], None, None)?
                {
                    affected += count;
                }
            }
            Ok(QueryResult::Affected(affected))
        }
        Statement::ShowTables => show_tables(db),
        Statement::ShowIndexes => show_indexes(db),
        Statement::ShowViews => show_views(db),
        Statement::Describe { table } => describe(db, &table),
        Statement::Truncate { table } => truncate(db, &table),
        Statement::Vacuum => {
            db.compact()?;
            Ok(QueryResult::Ok)
        }
        Statement::Explain(statement) => explain(db, &statement),
        Statement::ExplainAnalyze(statement) => {
            let plan = explain_value(db, &statement);
            let start = std::time::Instant::now();
            let result = run_with(db, *statement, ctes)?;
            let elapsed = start.elapsed();
            let rows = match &result {
                QueryResult::Rows(rows) => rows.len(),
                QueryResult::Affected(count) => *count,
                QueryResult::Ok => 0,
            };
            Ok(QueryResult::Rows(vec![json!({
                "plan": plan,
                "analyze": true,
                "rows": rows,
                "elapsed_ms": elapsed.as_secs_f64() * 1000.0,
            })]))
        }
        Statement::Compound { left, op, right } => {
            let left = run_with(db, *left, ctes)?;
            let right = run_with(db, *right, ctes)?;
            let (QueryResult::Rows(mut left_rows), QueryResult::Rows(right_rows)) = (left, right)
            else {
                return Err(SqlError::Execution(
                    "set operations require SELECT statements".to_string(),
                ));
            };
            let right_keys: std::collections::HashSet<String> =
                right_rows.iter().map(Value::to_string).collect();
            let rows: Vec<Value> = match op {
                SetOp::UnionAll => {
                    left_rows.extend(right_rows);
                    left_rows
                }
                SetOp::Union => {
                    let mut seen = std::collections::HashSet::new();
                    left_rows
                        .into_iter()
                        .chain(right_rows)
                        .filter(|row| seen.insert(row.to_string()))
                        .collect()
                }
                SetOp::Intersect => {
                    let mut seen = std::collections::HashSet::new();
                    left_rows
                        .into_iter()
                        .filter(|row| {
                            right_keys.contains(&row.to_string()) && seen.insert(row.to_string())
                        })
                        .collect()
                }
                SetOp::Except => {
                    let mut seen = std::collections::HashSet::new();
                    left_rows
                        .into_iter()
                        .filter(|row| {
                            !right_keys.contains(&row.to_string()) && seen.insert(row.to_string())
                        })
                        .collect()
                }
            };
            Ok(QueryResult::Rows(rows))
        }
        Statement::Begin(level) => {
            match level {
                Some(level) => db.begin_with(level)?,
                None => db.begin()?,
            }
            Ok(QueryResult::Ok)
        }
        Statement::Commit => {
            db.commit()?;
            Ok(QueryResult::Ok)
        }
        Statement::Rollback => {
            db.rollback()?;
            Ok(QueryResult::Ok)
        }
        Statement::Savepoint(name) => {
            db.savepoint(&name)?;
            Ok(QueryResult::Ok)
        }
        Statement::ReleaseSavepoint(name) => {
            db.release_savepoint(&name)?;
            Ok(QueryResult::Ok)
        }
        Statement::RollbackToSavepoint(name) => {
            db.rollback_to_savepoint(&name)?;
            Ok(QueryResult::Ok)
        }
    }
}

fn ensure_table(db: &MateoDB, table: &str) -> Result<(), SqlError> {
    if db.get(SCHEMA_COLLECTION, table).is_none() {
        return Err(SqlError::Execution(format!("table {table} does not exist")));
    }
    Ok(())
}

fn create_table(
    db: &mut MateoDB,
    name: &str,
    columns: &[ColumnDef],
    if_not_exists: bool,
) -> Result<QueryResult, SqlError> {
    if db.get(SCHEMA_COLLECTION, name).is_some() {
        if if_not_exists {
            return Ok(QueryResult::Ok);
        }
        return Err(SqlError::Execution(format!("table {name} already exists")));
    }
    let schema = Schema {
        columns: columns.to_vec(),
    };
    db.set(SCHEMA_COLLECTION, name, schema.to_json())?;
    Ok(QueryResult::Ok)
}

fn load_schema(db: &MateoDB, table: &str) -> Result<Schema, SqlError> {
    let value = db
        .get(SCHEMA_COLLECTION, table)
        .ok_or_else(|| SqlError::Execution(format!("table {table} does not exist")))?;
    Ok(Schema::from_json(value))
}

fn validate_row(
    db: &MateoDB,
    table: &str,
    schema: &Schema,
    row: &Value,
    ignore_key: Option<&str>,
) -> Result<(), SqlError> {
    for column in &schema.columns {
        let value = row.get(&column.name);
        if column.not_null && value.is_none_or(Value::is_null) {
            return Err(SqlError::Execution(format!(
                "NOT NULL constraint failed: {}.{}",
                table, column.name
            )));
        }
        let Some(value) = value else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        if !column.column_type.matches(value) {
            return Err(SqlError::Execution(format!(
                "type mismatch for {}.{}: expected {}",
                table,
                column.name,
                column.column_type.as_str()
            )));
        }
        if let Some(condition) = &column.check {
            if !row_matches(row, condition) {
                return Err(SqlError::Execution(format!(
                    "CHECK constraint failed: {}.{}",
                    table, column.name
                )));
            }
        }
        if (column.unique || column.primary_key)
            && db.entries(table).iter().any(|(key, existing)| {
                ignore_key != Some(*key) && existing.get(&column.name) == Some(value)
            })
        {
            return Err(SqlError::Execution(format!(
                "UNIQUE constraint failed: {}.{}",
                table, column.name
            )));
        }
        if let Some((referenced_table, referenced_column)) = &column.references {
            let found = db
                .entries(referenced_table)
                .iter()
                .any(|(_, existing)| existing.get(referenced_column) == Some(value));
            if !found {
                return Err(SqlError::Execution(format!(
                    "FOREIGN KEY constraint failed: {}.{} references {}.{}",
                    table, column.name, referenced_table, referenced_column
                )));
            }
        }
    }
    Ok(())
}

fn insert(
    db: &mut MateoDB,
    table: &str,
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    conflict: Option<ConflictAction>,
    returning: Option<Projection>,
) -> Result<QueryResult, SqlError> {
    ensure_table(db, table)?;
    let schema = load_schema(db, table)?;
    let mut affected = 0;
    let mut returned = Vec::new();

    for values in rows {
        let mut row = Map::new();
        for (column, value) in columns.iter().cloned().zip(values) {
            row.insert(column, value);
        }
        for column in &schema.columns {
            if !row.contains_key(&column.name) {
                if let Some(default) = &column.default {
                    row.insert(column.name.clone(), default.clone());
                }
            }
        }
        let row = Value::Object(row);
        let key = match row.get("id") {
            Some(Value::String(id)) => id.clone(),
            Some(Value::Number(id)) => id.to_string(),
            Some(_) => return Err(SqlError::Execution("id must be a string or number".into())),
            None => next_row_key(db)?,
        };

        if let Some(existing) = db.get(table, &key).cloned() {
            match &conflict {
                Some(ConflictAction::DoNothing) => continue,
                Some(ConflictAction::DoUpdate(assignments)) => {
                    let mut updated = existing;
                    if let Some(object) = updated.as_object_mut() {
                        for (column, value) in assignments {
                            object.insert(column.clone(), value.clone());
                        }
                    }
                    validate_row(db, table, &schema, &updated, Some(&key))?;
                    validate_unique_indexes(db, table, &updated, Some(&key))?;
                    if let Some(projection) = &returning {
                        returned.push(project(&updated, projection));
                    }
                    db.set(table, &key, updated)?;
                    affected += 1;
                    continue;
                }
                None => return Err(SqlError::Execution(format!("duplicate key {key}"))),
            }
        }

        validate_row(db, table, &schema, &row, None)?;
        validate_unique_indexes(db, table, &row, None)?;
        if let Some(projection) = &returning {
            returned.push(project(&row, projection));
        }
        db.set(table, &key, row)?;
        affected += 1;
    }

    if returning.is_some() {
        Ok(QueryResult::Rows(returned))
    } else {
        Ok(QueryResult::Affected(affected))
    }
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

fn plan(filter: Option<&Condition>, in_transaction: bool, indexed: bool) -> Plan {
    if in_transaction || !indexed {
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

#[allow(clippy::too_many_arguments)]
fn select(
    db: &mut MateoDB,
    table: &str,
    alias: Option<&str>,
    projection: &Projection,
    filter: Option<&Condition>,
    joins: &[Join],
    group_by: &[String],
    having: Option<&Condition>,
    distinct: bool,
    order_by: &[OrderSpec],
    limit: Option<usize>,
    offset: Option<usize>,
    ctes: &HashMap<String, Vec<Value>>,
) -> Result<QueryResult, SqlError> {
    let view_sql = if table.is_empty() || ctes.contains_key(table) {
        None
    } else if let Some(sql) = db.get(VIEW_COLLECTION, table).and_then(Value::as_str) {
        Some(sql.to_string())
    } else {
        ensure_table(db, table)?;
        None
    };

    let resolved_filter = match filter {
        Some(condition) => Some(resolve_condition(db, condition.clone(), ctes)?),
        None => None,
    };
    let filter = resolved_filter.as_ref();

    let base_rows: Vec<Value> = if table.is_empty() {
        vec![json!({})]
    } else if let Some(rows) = ctes.get(table) {
        rows.clone()
    } else if let Some(sql) = view_sql {
        match execute(db, &sql)? {
            QueryResult::Rows(rows) => rows,
            _ => return Err(SqlError::Execution("view must be a SELECT".to_string())),
        }
    } else {
        let indexed = has_declared_index(db, table, filter);
        match plan(filter, db.in_transaction(), indexed) {
            Plan::Index { column, op, value } if joins.is_empty() => {
                let keys: Vec<String> = {
                    let index = db.ensure_index(table, &column);
                    match op {
                        Comparison::Eq => index.exact(std::slice::from_ref(&value)),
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
            _ => db
                .entries(table)
                .into_iter()
                .map(|(_, value)| value.clone())
                .collect(),
        }
    };

    let source = alias.unwrap_or(table);
    let mut rows: Vec<Value> = base_rows.iter().map(|row| qualify(source, row)).collect();

    for join in joins {
        let right_rows: Vec<Value> = if let Some(rows) = ctes.get(&join.table) {
            rows.iter().map(|row| qualify(&join.table, row)).collect()
        } else if let Some(sql) = db
            .get(VIEW_COLLECTION, &join.table)
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            match execute(db, &sql)? {
                QueryResult::Rows(rows) => {
                    rows.iter().map(|row| qualify(&join.table, row)).collect()
                }
                _ => return Err(SqlError::Execution("view must be a SELECT".to_string())),
            }
        } else {
            ensure_table(db, &join.table)?;
            let join_source = join.alias.as_deref().unwrap_or(&join.table);
            db.entries(&join.table)
                .into_iter()
                .map(|(_, value)| qualify(join_source, value))
                .collect()
        };
        let mut joined = Vec::new();
        let mut right_matched = vec![false; right_rows.len()];
        for left in &rows {
            let mut matched = false;
            for (index, right) in right_rows.iter().enumerate() {
                let combined = merge_rows(left, right);
                let left_value = column_value(&combined, &join.left);
                let right_value = column_value(&combined, &join.right);
                if let (Some(a), Some(b)) = (left_value, right_value) {
                    if a == b {
                        joined.push(combined);
                        matched = true;
                        right_matched[index] = true;
                    }
                }
            }
            if !matched && matches!(join.kind, JoinKind::Left | JoinKind::Full) {
                joined.push(left.clone());
            }
        }
        if matches!(join.kind, JoinKind::Right | JoinKind::Full) {
            for (index, right) in right_rows.iter().enumerate() {
                if !right_matched[index] {
                    joined.push(right.clone());
                }
            }
        }
        rows = joined;
    }

    if let Some(condition) = filter {
        rows.retain(|row| row_matches(row, condition));
    }

    let has_aggregate = match projection {
        Projection::Items(items) => items
            .iter()
            .any(|item| matches!(item, SelectItem::Aggregate { .. })),
        Projection::All => false,
    };
    let aggregated = !group_by.is_empty() || has_aggregate;

    if !group_by.is_empty() {
        let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
        for row in rows {
            let key = group_by
                .iter()
                .map(|column| {
                    row.get(column)
                        .map(Value::to_string)
                        .unwrap_or_else(|| "null".to_string())
                })
                .collect::<Vec<_>>()
                .join("|");
            if let Some((_, members)) = groups.iter_mut().find(|(existing, _)| *existing == key) {
                members.push(row);
            } else {
                groups.push((key, vec![row]));
            }
        }
        rows = groups
            .into_iter()
            .map(|(_, members)| aggregate_row(projection, &members))
            .collect();
    } else if has_aggregate {
        rows = vec![aggregate_row(projection, &rows)];
    }

    if let Some(condition) = having {
        rows.retain(|row| row_matches(row, condition));
    }

    apply_windows(&mut rows, projection);

    if !order_by.is_empty() {
        rows.sort_by(|left, right| {
            for spec in order_by {
                let left_value = left.get(&spec.column).unwrap_or(&Value::Null);
                let right_value = right.get(&spec.column).unwrap_or(&Value::Null);
                let ordering = if left_value.is_null() || right_value.is_null() {
                    let nulls_first = spec.nulls_first.unwrap_or(!spec.ascending);
                    match (left_value.is_null(), right_value.is_null()) {
                        (true, true) => Ordering::Equal,
                        (true, false) => {
                            if nulls_first {
                                Ordering::Less
                            } else {
                                Ordering::Greater
                            }
                        }
                        (false, true) => {
                            if nulls_first {
                                Ordering::Greater
                            } else {
                                Ordering::Less
                            }
                        }
                        (false, false) => Ordering::Equal,
                    }
                } else {
                    let ordering = compare_values(left_value, right_value);
                    if spec.ascending {
                        ordering
                    } else {
                        ordering.reverse()
                    }
                };
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            Ordering::Equal
        });
    }
    if let Some(offset) = offset {
        rows.drain(..offset.min(rows.len()));
    }
    if let Some(limit) = limit {
        rows.truncate(limit);
    }

    let mut rows: Vec<Value> = if aggregated {
        rows
    } else {
        rows.iter().map(|row| project(row, projection)).collect()
    };
    if distinct {
        let mut seen = std::collections::HashSet::new();
        rows.retain(|row| seen.insert(row.to_string()));
    }
    Ok(QueryResult::Rows(rows))
}

fn qualify(table: &str, row: &Value) -> Value {
    let mut out = Map::new();
    if let Some(object) = row.as_object() {
        for (key, value) in object {
            out.insert(key.clone(), value.clone());
            out.insert(format!("{table}.{key}"), value.clone());
        }
    }
    Value::Object(out)
}

fn merge_rows(left: &Value, right: &Value) -> Value {
    let mut out = Map::new();
    if let Some(object) = left.as_object() {
        for (key, value) in object {
            out.insert(key.clone(), value.clone());
        }
    }
    if let Some(object) = right.as_object() {
        for (key, value) in object {
            out.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    Value::Object(out)
}

fn column_value<'a>(row: &'a Value, column: &str) -> Option<&'a Value> {
    row.get(column)
}

fn project(row: &Value, projection: &Projection) -> Value {
    match projection {
        Projection::All => row.clone(),
        Projection::Items(items) => {
            let mut out = Map::new();
            for item in items {
                match item {
                    SelectItem::Column { name, alias } => {
                        if let Some(value) = row.get(name) {
                            out.insert(alias.as_deref().unwrap_or(name).to_string(), value.clone());
                        }
                    }
                    SelectItem::Window {
                        function,
                        column,
                        alias,
                        ..
                    } => {
                        let key = alias
                            .clone()
                            .unwrap_or_else(|| window_name(*function, column.as_deref()));
                        if let Some(value) = row.get(&key) {
                            out.insert(key, value.clone());
                        }
                    }
                    SelectItem::Case {
                        whens,
                        else_value,
                        alias,
                    } => {
                        let key = alias.clone().unwrap_or_else(|| "case".to_string());
                        let value = whens
                            .iter()
                            .find(|(condition, _)| row_matches(row, condition))
                            .map(|(_, value)| value.clone())
                            .or_else(|| else_value.clone())
                            .unwrap_or(Value::Null);
                        out.insert(key, value);
                    }
                    SelectItem::Function {
                        function,
                        args,
                        alias,
                    } => {
                        let key = alias.clone().unwrap_or_else(|| {
                            format!(
                                "{}({})",
                                function.as_str(),
                                args.iter()
                                    .map(|arg| match arg {
                                        Argument::Column(column) => column.clone(),
                                        Argument::Literal(value) => value.to_string(),
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        });
                        out.insert(key, evaluate_function(*function, args, row));
                    }
                    SelectItem::Literal { value, alias } => {
                        let key = alias.clone().unwrap_or_else(|| value.to_string());
                        out.insert(key, value.clone());
                    }
                    SelectItem::Aggregate { .. } => {}
                }
            }
            Value::Object(out)
        }
    }
}

fn evaluate_function(function: ScalarFn, args: &[Argument], row: &Value) -> Value {
    let values: Vec<Value> = args
        .iter()
        .map(|arg| match arg {
            Argument::Column(column) => row.get(column).cloned().unwrap_or(Value::Null),
            Argument::Literal(value) => value.clone(),
        })
        .collect();
    let first = values.first().cloned().unwrap_or(Value::Null);
    match function {
        ScalarFn::Lower => first
            .as_str()
            .map(|text| json!(text.to_lowercase()))
            .unwrap_or(Value::Null),
        ScalarFn::Upper => first
            .as_str()
            .map(|text| json!(text.to_uppercase()))
            .unwrap_or(Value::Null),
        ScalarFn::Length => match &first {
            Value::String(text) => json!(text.chars().count()),
            Value::Array(items) => json!(items.len()),
            _ => Value::Null,
        },
        ScalarFn::Coalesce => values
            .into_iter()
            .find(|value| !value.is_null())
            .unwrap_or(Value::Null),
        ScalarFn::NullIf => {
            let second = values.get(1).cloned().unwrap_or(Value::Null);
            if compare_values(&first, &second) == Ordering::Equal {
                Value::Null
            } else {
                first
            }
        }
        ScalarFn::Abs => first
            .as_f64()
            .map(|number| number_value(number.abs()))
            .unwrap_or(Value::Null),
        ScalarFn::Round => {
            let digits = values.get(1).and_then(Value::as_i64).unwrap_or(0);
            match first.as_f64() {
                Some(number) => {
                    let factor = 10f64.powi(digits as i32);
                    number_value((number * factor).round() / factor)
                }
                None => Value::Null,
            }
        }
        ScalarFn::CurrentDate => {
            let (year, month, day, _, _, _) = now_parts();
            json!(format!("{year:04}-{month:02}-{day:02}"))
        }
        ScalarFn::CurrentTimestamp | ScalarFn::Now => {
            let (year, month, day, hour, minute, second) = now_parts();
            json!(format!(
                "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
            ))
        }
    }
}

fn aggregate_row(projection: &Projection, rows: &[Value]) -> Value {
    match projection {
        Projection::All => rows.first().cloned().unwrap_or(Value::Null),
        Projection::Items(items) => {
            let mut out = Map::new();
            for item in items {
                match item {
                    SelectItem::Column { name, alias } => {
                        if let Some(value) = rows.first().and_then(|row| row.get(name)) {
                            out.insert(alias.as_deref().unwrap_or(name).to_string(), value.clone());
                        }
                    }
                    SelectItem::Aggregate {
                        function,
                        column,
                        distinct,
                        filter,
                        alias,
                    } => {
                        let key = alias
                            .clone()
                            .unwrap_or_else(|| aggregate_name(*function, column.as_deref()));
                        let filtered: Vec<Value> = match filter {
                            Some(condition) => rows
                                .iter()
                                .filter(|row| row_matches(row, condition))
                                .cloned()
                                .collect(),
                            None => rows.to_vec(),
                        };
                        out.insert(
                            key,
                            aggregate_value(*function, column.as_deref(), *distinct, &filtered),
                        );
                    }
                    SelectItem::Case {
                        whens,
                        else_value,
                        alias,
                    } => {
                        let key = alias.clone().unwrap_or_else(|| "case".to_string());
                        let first = rows.first().unwrap_or(&Value::Null);
                        let value = whens
                            .iter()
                            .find(|(condition, _)| row_matches(first, condition))
                            .map(|(_, value)| value.clone())
                            .or_else(|| else_value.clone())
                            .unwrap_or(Value::Null);
                        out.insert(key, value);
                    }
                    SelectItem::Function {
                        function,
                        args,
                        alias,
                    } => {
                        let key = alias.clone().unwrap_or_else(|| {
                            format!(
                                "{}({})",
                                function.as_str(),
                                args.iter()
                                    .map(|arg| match arg {
                                        Argument::Column(column) => column.clone(),
                                        Argument::Literal(value) => value.to_string(),
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        });
                        let first = rows.first().unwrap_or(&Value::Null);
                        out.insert(key, evaluate_function(*function, args, first));
                    }
                    SelectItem::Literal { value, alias } => {
                        let key = alias.clone().unwrap_or_else(|| value.to_string());
                        out.insert(key, value.clone());
                    }
                    SelectItem::Window { .. } => {}
                }
            }
            Value::Object(out)
        }
    }
}

fn window_name(function: WindowFn, column: Option<&str>) -> String {
    match function {
        WindowFn::RowNumber => "row_number()".to_string(),
        WindowFn::Rank => "rank()".to_string(),
        WindowFn::DenseRank => "dense_rank()".to_string(),
        WindowFn::Aggregate(aggregate) => aggregate_name(aggregate, column),
    }
}

fn apply_windows(rows: &mut [Value], projection: &Projection) {
    let Projection::Items(items) = projection else {
        return;
    };
    for item in items {
        let SelectItem::Window {
            function,
            column,
            distinct,
            partition_by,
            order,
            alias,
        } = item
        else {
            continue;
        };
        let key = alias
            .clone()
            .unwrap_or_else(|| window_name(*function, column.as_deref()));

        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let group_key = partition_by
                .as_ref()
                .and_then(|column| row.get(column))
                .map(Value::to_string)
                .unwrap_or_default();
            if let Some((_, members)) = groups
                .iter_mut()
                .find(|(existing, _)| *existing == group_key)
            {
                members.push(index);
            } else {
                groups.push((group_key, vec![index]));
            }
        }

        for (_, mut members) in groups {
            if let Some((column, ascending)) = order {
                members.sort_by(|left, right| {
                    let ordering = compare_values(
                        rows[*left].get(column).unwrap_or(&Value::Null),
                        rows[*right].get(column).unwrap_or(&Value::Null),
                    );
                    if *ascending {
                        ordering
                    } else {
                        ordering.reverse()
                    }
                });
            }

            let partition_values: Option<Vec<Value>> = match function {
                WindowFn::Aggregate(_) => {
                    Some(members.iter().map(|index| rows[*index].clone()).collect())
                }
                _ => None,
            };

            let mut current_rank = 0;
            let mut dense = 0;
            let mut previous: Option<String> = None;
            for (position, index) in members.iter().enumerate() {
                let peer = order
                    .as_ref()
                    .and_then(|(column, _)| rows[*index].get(column))
                    .map(Value::to_string);
                if peer != previous {
                    current_rank = position + 1;
                    dense += 1;
                    previous = peer;
                }
                let value = match function {
                    WindowFn::RowNumber => json!(position + 1),
                    WindowFn::Rank => json!(current_rank),
                    WindowFn::DenseRank => json!(dense),
                    WindowFn::Aggregate(aggregate) => aggregate_value(
                        *aggregate,
                        column.as_deref(),
                        *distinct,
                        partition_values.as_deref().unwrap_or(&[]),
                    ),
                };
                if let Some(object) = rows[*index].as_object_mut() {
                    object.insert(key.clone(), value);
                }
            }
        }
    }
}

fn aggregate_name(function: AggregateFn, column: Option<&str>) -> String {
    let name = match function {
        AggregateFn::Count => "count",
        AggregateFn::Sum => "sum",
        AggregateFn::Avg => "avg",
        AggregateFn::Min => "min",
        AggregateFn::Max => "max",
    };
    format!("{name}({})", column.unwrap_or("*"))
}

fn aggregate_value(
    function: AggregateFn,
    column: Option<&str>,
    distinct: bool,
    rows: &[Value],
) -> Value {
    if distinct {
        if let Some(column) = column {
            let mut seen = std::collections::HashSet::new();
            let deduped: Vec<Value> = rows
                .iter()
                .filter(|row| match row.get(column) {
                    Some(value) if !value.is_null() => seen.insert(value.to_string()),
                    _ => false,
                })
                .cloned()
                .collect();
            return aggregate_value(function, Some(column), false, &deduped);
        }
    }
    match function {
        AggregateFn::Count => {
            let count = match column {
                None => rows.len(),
                Some(column) => rows
                    .iter()
                    .filter(|row| row.get(column).is_some_and(|value| !value.is_null()))
                    .count(),
            };
            json!(count)
        }
        AggregateFn::Sum | AggregateFn::Avg => {
            let numbers: Vec<f64> = rows
                .iter()
                .filter_map(|row| column.and_then(|name| row.get(name)))
                .filter_map(Value::as_f64)
                .collect();
            let sum: f64 = numbers.iter().sum();
            match function {
                AggregateFn::Sum => number_value(sum),
                _ if numbers.is_empty() => Value::Null,
                _ => number_value(sum / numbers.len() as f64),
            }
        }
        AggregateFn::Min | AggregateFn::Max => {
            let mut best: Option<&Value> = None;
            if let Some(column) = column {
                for row in rows {
                    let Some(value) = row.get(column) else {
                        continue;
                    };
                    if value.is_null() {
                        continue;
                    }
                    best = Some(match best {
                        None => value,
                        Some(current) => {
                            let ordering = compare_values(value, current);
                            let better = if function == AggregateFn::Min {
                                ordering == Ordering::Less
                            } else {
                                ordering == Ordering::Greater
                            };
                            if better {
                                value
                            } else {
                                current
                            }
                        }
                    });
                }
            }
            best.cloned().unwrap_or(Value::Null)
        }
    }
}

fn update(
    db: &mut MateoDB,
    table: &str,
    assignments: Vec<(String, AssignmentValue)>,
    from: Option<&str>,
    filter: Option<&Condition>,
    returning: Option<Projection>,
) -> Result<QueryResult, SqlError> {
    ensure_table(db, table)?;
    let schema = load_schema(db, table)?;
    let keys: Vec<String> = db
        .entries(table)
        .into_iter()
        .filter(|(_, row)| {
            from.is_some() || filter.is_none_or(|condition| row_matches(row, condition))
        })
        .map(|(key, _)| key.to_string())
        .collect();
    let source_rows: Vec<Value> = match from {
        Some(source_table) => {
            ensure_table(db, source_table)?;
            db.entries(source_table)
                .into_iter()
                .map(|(_, value)| value.clone())
                .collect()
        }
        None => vec![Value::Null],
    };

    let mut returned = Vec::new();
    let mut affected = 0;
    for key in &keys {
        let Some(target_row) = db.get(table, key).cloned() else {
            continue;
        };
        let mut updated_row = target_row.clone();
        let mut matched = false;
        for source in &source_rows {
            let merged = match from {
                Some(source_table) => {
                    merge_rows(&qualify(table, &target_row), &qualify(source_table, source))
                }
                None => target_row.clone(),
            };
            if !filter.is_none_or(|condition| row_matches(&merged, condition)) {
                continue;
            }
            matched = true;
            for (column, value) in &assignments {
                let resolved = match value {
                    AssignmentValue::Literal(value) => value.clone(),
                    AssignmentValue::Column(column) => {
                        merged.get(column).cloned().unwrap_or(Value::Null)
                    }
                };
                if let Some(object) = updated_row.as_object_mut() {
                    object.insert(column.clone(), resolved);
                }
            }
            break;
        }
        if !matched {
            continue;
        }
        validate_row(db, table, &schema, &updated_row, Some(key))?;
        validate_unique_indexes(db, table, &updated_row, Some(key))?;
        if let Some(projection) = &returning {
            returned.push(project(&updated_row, projection));
        }
        db.set(table, key, updated_row)?;
        affected += 1;
    }
    if returning.is_some() {
        Ok(QueryResult::Rows(returned))
    } else {
        Ok(QueryResult::Affected(affected))
    }
}

fn delete(
    db: &mut MateoDB,
    table: &str,
    using: Option<&str>,
    filter: Option<&Condition>,
    returning: Option<Projection>,
) -> Result<QueryResult, SqlError> {
    ensure_table(db, table)?;
    let keys: Vec<String> = db
        .entries(table)
        .into_iter()
        .filter(|(_, row)| {
            using.is_some() || filter.is_none_or(|condition| row_matches(row, condition))
        })
        .map(|(key, _)| key.to_string())
        .collect();
    let source_rows: Vec<Value> = match using {
        Some(source_table) => {
            ensure_table(db, source_table)?;
            db.entries(source_table)
                .into_iter()
                .map(|(_, value)| value.clone())
                .collect()
        }
        None => vec![Value::Null],
    };

    let mut returned = Vec::new();
    let mut affected = 0;
    for key in &keys {
        let Some(target_row) = db.get(table, key).cloned() else {
            continue;
        };
        let matched = source_rows.iter().any(|source| {
            let merged = match using {
                Some(source_table) => {
                    merge_rows(&qualify(table, &target_row), &qualify(source_table, source))
                }
                None => target_row.clone(),
            };
            filter.is_none_or(|condition| row_matches(&merged, condition))
        });
        if !matched {
            continue;
        }
        if let Some(projection) = &returning {
            returned.push(project(&target_row, projection));
        }
        db.delete(table, key)?;
        affected += 1;
    }
    if returning.is_some() {
        Ok(QueryResult::Rows(returned))
    } else {
        Ok(QueryResult::Affected(affected))
    }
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
        Condition::In {
            column,
            values,
            negated,
        } => {
            let Some(actual) = row.get(column) else {
                return false;
            };
            let found = values
                .iter()
                .any(|value| compare_values(actual, value) == Ordering::Equal);
            found != *negated
        }
        Condition::Like {
            column,
            pattern,
            negated,
        } => {
            let Some(Value::String(text)) = row.get(column) else {
                return false;
            };
            like_matches(text, pattern) != *negated
        }
        Condition::ColumnCompare { left, op, right } => {
            let (Some(first), Some(second)) = (row.get(left), row.get(right)) else {
                return false;
            };
            let ordering = compare_values(first, second);
            match op {
                Comparison::Eq => ordering == Ordering::Equal,
                Comparison::NotEq => ordering != Ordering::Equal,
                Comparison::Lt => ordering == Ordering::Less,
                Comparison::LtEq => ordering != Ordering::Greater,
                Comparison::Gt => ordering == Ordering::Greater,
                Comparison::GtEq => ordering != Ordering::Less,
            }
        }
        Condition::Constant(value) => *value,
        Condition::InSubquery { .. } | Condition::Exists { .. } => false,
        Condition::And(left, right) => row_matches(row, left) && row_matches(row, right),
        Condition::Or(left, right) => row_matches(row, left) || row_matches(row, right),
    }
}

fn like_matches(text: &str, pattern: &str) -> bool {
    let text: Vec<char> = text.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    let (mut t, mut p) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '_' || pattern[p] == text[t]) {
            t += 1;
            p += 1;
        } else if p < pattern.len() && pattern[p] == '%' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '%' {
        p += 1;
    }
    p == pattern.len()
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
        db.execute("CREATE INDEX idx_age ON users (age)").unwrap();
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
            plan(Some(&condition), false, true),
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
        assert_eq!(plan(Some(&condition), true, true), Plan::Scan);
        assert_eq!(plan(Some(&condition), false, false), Plan::Scan);
        let compound = Condition::And(
            Box::new(condition),
            Box::new(Condition::Compare {
                column: "age".into(),
                op: Comparison::Gt,
                value: json!(1),
            }),
        );
        assert_eq!(plan(Some(&compound), false, true), Plan::Scan);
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
    fn index_tracks_writes() {
        let mut db = database();
        let first = db.execute("SELECT id FROM users WHERE age = 20").unwrap();
        db.execute("UPDATE users SET age = 21 WHERE id = '1'")
            .unwrap();
        let second = db.execute("SELECT id FROM users WHERE age = 20").unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn join_rows() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE users (id, name)").unwrap();
        db.execute("CREATE TABLE orders (id, user_id, total)")
            .unwrap();
        db.execute("INSERT INTO users (id, name) VALUES ('1', 'Mateo')")
            .unwrap();
        db.execute("INSERT INTO users (id, name) VALUES ('2', 'Ada')")
            .unwrap();
        db.execute("INSERT INTO orders (id, user_id, total) VALUES ('10', '1', 50)")
            .unwrap();
        db.execute("INSERT INTO orders (id, user_id, total) VALUES ('11', '1', 20)")
            .unwrap();

        let result = db
            .execute(
                "SELECT users.name, orders.total FROM users JOIN orders ON users.id = orders.user_id ORDER BY orders.total",
            )
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows.len(), 2);
                assert_eq!(
                    rows[0],
                    json!({ "users.name": "Mateo", "orders.total": 20 })
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }

        let result = db
            .execute(
                "SELECT users.name FROM users LEFT JOIN orders ON users.id = orders.user_id WHERE users.name = 'Ada'",
            )
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows, vec![json!({ "users.name": "Ada" })]),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn group_by_aggregates() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE sales (id, region, amount)")
            .unwrap();
        for (id, region, amount) in [("1", "north", 10), ("2", "north", 5), ("3", "south", 7)] {
            db.execute(&format!(
                "INSERT INTO sales (id, region, amount) VALUES ('{id}', '{region}', {amount})"
            ))
            .unwrap();
        }

        let result = db
            .execute(
                "SELECT region, SUM(amount), COUNT(*) FROM sales GROUP BY region ORDER BY region",
            )
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows[0],
                    json!({ "region": "north", "sum(amount)": 15, "count(*)": 2 })
                );
                assert_eq!(
                    rows[1],
                    json!({ "region": "south", "sum(amount)": 7, "count(*)": 1 })
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }

        let total = db
            .execute("SELECT COUNT(*), AVG(amount) FROM sales")
            .unwrap();
        match total {
            QueryResult::Rows(rows) => {
                assert_eq!(rows[0], json!({ "count(*)": 3, "avg(amount)": 22.0 / 3.0 }));
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn types_are_validated() {
        let mut db = MateoDB::in_memory();
        db.execute(
            "CREATE TABLE users (id TEXT PRIMARY KEY, age INTEGER NOT NULL, active BOOLEAN)",
        )
        .unwrap();
        db.execute("INSERT INTO users (id, age, active) VALUES ('1', 20, true)")
            .unwrap();
        assert!(matches!(
            db.execute("INSERT INTO users (id, age) VALUES ('2', 'old')"),
            Err(SqlError::Execution(_))
        ));
        assert!(matches!(
            db.execute("INSERT INTO users (id) VALUES ('3')"),
            Err(SqlError::Execution(_))
        ));
        assert!(matches!(
            db.execute("INSERT INTO users (id, age) VALUES ('1', 30)"),
            Err(SqlError::Execution(_))
        ));
    }

    #[test]
    fn check_and_foreign_keys() {
        let mut db = MateoDB::in_memory();
        db.execute(
            "CREATE TABLE users (id TEXT PRIMARY KEY, balance INTEGER CHECK (balance >= 0))",
        )
        .unwrap();
        db.execute("CREATE TABLE orders (id TEXT PRIMARY KEY, user_id TEXT REFERENCES users(id))")
            .unwrap();
        db.execute("INSERT INTO users (id, balance) VALUES ('1', 10)")
            .unwrap();
        db.execute("INSERT INTO orders (id, user_id) VALUES ('10', '1')")
            .unwrap();
        assert!(matches!(
            db.execute("INSERT INTO users (id, balance) VALUES ('2', -5)"),
            Err(SqlError::Execution(_))
        ));
        assert!(matches!(
            db.execute("INSERT INTO orders (id, user_id) VALUES ('11', '999')"),
            Err(SqlError::Execution(_))
        ));
    }

    #[test]
    fn sql_transaction_statements() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id, v)").unwrap();
        db.execute("BEGIN").unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('1', 'a')")
            .unwrap();
        db.execute("SAVEPOINT s1").unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('2', 'b')")
            .unwrap();
        db.execute("ROLLBACK TO SAVEPOINT s1").unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('3', 'c')")
            .unwrap();
        db.execute("COMMIT").unwrap();

        assert_eq!(db.len("t"), 2);
        assert_eq!(db.get("t", "2"), None);
        assert_eq!(db.get("t", "3"), Some(&json!({ "id": "3", "v": "c" })));

        db.execute("BEGIN").unwrap();
        db.execute("DELETE FROM t").unwrap();
        db.execute("ROLLBACK").unwrap();
        assert_eq!(db.len("t"), 2);
    }

    #[test]
    fn having_filters_groups() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE sales (id, region, amount)")
            .unwrap();
        for (id, region, amount) in [("1", "north", 10), ("2", "north", 5), ("3", "south", 7)] {
            db.execute(&format!(
                "INSERT INTO sales (id, region, amount) VALUES ('{id}', '{region}', {amount})"
            ))
            .unwrap();
        }
        let result = db
            .execute(
                "SELECT region, SUM(amount) FROM sales GROUP BY region HAVING SUM(amount) > 10 ORDER BY region",
            )
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0], json!({ "region": "north", "sum(amount)": 15 }));
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn like_and_in_conditions() {
        let mut db = database();
        let result = db
            .execute("SELECT id FROM users WHERE name LIKE 'M%' ORDER BY id")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows, vec![json!({ "id": "1" })]),
            other => panic!("unexpected result: {other:?}"),
        }

        let result = db
            .execute("SELECT id FROM users WHERE id IN ('2', '3') ORDER BY id")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows, vec![json!({ "id": "2" }), json!({ "id": "3" })]);
            }
            other => panic!("unexpected result: {other:?}"),
        }

        let result = db
            .execute("SELECT id FROM users WHERE name NOT LIKE '%a%' ORDER BY id")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows, vec![json!({ "id": "3" })]),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn between_distinct_and_offset() {
        let mut db = database();
        let result = db
            .execute("SELECT id FROM users WHERE age BETWEEN 18 AND 30 ORDER BY id")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows, vec![json!({ "id": "1" })]),
            other => panic!("unexpected result: {other:?}"),
        }

        let result = db
            .execute("SELECT id FROM users WHERE id IN ('2', '3') ORDER BY id OFFSET 1")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows, vec![json!({ "id": "3" })]),
            other => panic!("unexpected result: {other:?}"),
        }

        let result = db.execute("SELECT DISTINCT name FROM users").unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows.len(), 3),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn ddl_statements() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id TEXT PRIMARY KEY, v INTEGER)")
            .unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('1', 1)").unwrap();
        db.execute("ALTER TABLE t ADD COLUMN extra TEXT").unwrap();
        db.execute("UPDATE t SET extra = 'x' WHERE id = '1'")
            .unwrap();
        assert_eq!(db.get("t", "1").unwrap().get("extra"), Some(&json!("x")));
        db.execute("TRUNCATE TABLE t").unwrap();
        assert_eq!(db.len("t"), 0);
        db.execute("DROP TABLE t").unwrap();
        assert!(db.get(SCHEMA_COLLECTION, "t").is_none());
    }

    #[test]
    fn unique_indexes_are_enforced() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id TEXT PRIMARY KEY, email TEXT)")
            .unwrap();
        db.execute("CREATE UNIQUE INDEX idx_email ON t (email)")
            .unwrap();
        db.execute("INSERT INTO t (id, email) VALUES ('1', 'a@b.c')")
            .unwrap();
        assert!(matches!(
            db.execute("INSERT INTO t (id, email) VALUES ('2', 'a@b.c')"),
            Err(SqlError::Execution(_))
        ));
        db.execute("DROP INDEX idx_email").unwrap();
        db.execute("INSERT INTO t (id, email) VALUES ('2', 'a@b.c')")
            .unwrap();
    }

    #[test]
    fn explain_reports_the_plan() {
        let mut db = database();
        let result = db
            .execute("EXPLAIN SELECT * FROM users WHERE age = 20")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows[0]["plan"], json!("IndexScan")),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn set_operations() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id)").unwrap();
        db.execute("INSERT INTO t (id) VALUES ('1')").unwrap();
        db.execute("INSERT INTO t (id) VALUES ('2')").unwrap();

        let rows = |result: QueryResult| match result {
            QueryResult::Rows(rows) => rows,
            other => panic!("unexpected result: {other:?}"),
        };

        assert_eq!(
            rows(
                db.execute("SELECT id FROM t WHERE id = '1' UNION SELECT id FROM t WHERE id = '2'")
                    .unwrap()
            )
            .len(),
            2
        );
        assert_eq!(
            rows(
                db.execute("SELECT id FROM t UNION ALL SELECT id FROM t")
                    .unwrap()
            )
            .len(),
            4
        );
        assert_eq!(
            rows(
                db.execute("SELECT id FROM t INTERSECT SELECT id FROM t WHERE id = '1'")
                    .unwrap()
            ),
            vec![json!({ "id": "1" })]
        );
        assert_eq!(
            rows(
                db.execute("SELECT id FROM t EXCEPT SELECT id FROM t WHERE id = '1'")
                    .unwrap()
            ),
            vec![json!({ "id": "2" })]
        );
    }

    #[test]
    fn subqueries() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE users (id, name)").unwrap();
        db.execute("CREATE TABLE orders (id, user_id)").unwrap();
        db.execute("INSERT INTO users (id, name) VALUES ('1', 'Mateo')")
            .unwrap();
        db.execute("INSERT INTO users (id, name) VALUES ('2', 'Ada')")
            .unwrap();
        db.execute("INSERT INTO orders (id, user_id) VALUES ('10', '1')")
            .unwrap();

        let rows = |result: QueryResult| match result {
            QueryResult::Rows(rows) => rows,
            other => panic!("unexpected result: {other:?}"),
        };

        let result = db
            .execute("SELECT name FROM users WHERE id IN (SELECT user_id FROM orders)")
            .unwrap();
        assert_eq!(rows(result), vec![json!({ "name": "Mateo" })]);

        let result = db
            .execute(
                "SELECT name FROM users WHERE EXISTS (SELECT id FROM orders WHERE user_id = '1')",
            )
            .unwrap();
        assert_eq!(rows(result).len(), 2);

        let result = db
            .execute("SELECT name FROM users WHERE NOT EXISTS (SELECT id FROM orders WHERE user_id = '1')")
            .unwrap();
        assert!(rows(result).is_empty());
    }

    #[test]
    fn column_aliases() {
        let mut db = database();
        let result = db
            .execute("SELECT name AS username, age AS years FROM users WHERE id = '1'")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows[0], json!({ "username": "Mateo", "years": 20 }));
            }
            other => panic!("unexpected result: {other:?}"),
        }

        db.execute("CREATE TABLE sales (id, region, amount)")
            .unwrap();
        db.execute("INSERT INTO sales (id, region, amount) VALUES ('1', 'north', 10)")
            .unwrap();
        db.execute("INSERT INTO sales (id, region, amount) VALUES ('2', 'north', 5)")
            .unwrap();
        let result = db
            .execute("SELECT region AS r, SUM(amount) AS total FROM sales GROUP BY region ORDER BY total")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows[0], json!({ "r": "north", "total": 15 })),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn extended_ddl() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE IF NOT EXISTS t (id TEXT PRIMARY KEY, v INTEGER)")
            .unwrap();
        db.execute("CREATE TABLE IF NOT EXISTS t (id TEXT)")
            .unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('1', 1)").unwrap();
        db.execute("ALTER TABLE t RENAME COLUMN v TO value")
            .unwrap();
        assert_eq!(db.get("t", "1").unwrap().get("value"), Some(&json!(1)));
        db.execute("ALTER TABLE t DROP COLUMN value").unwrap();
        assert_eq!(db.get("t", "1").unwrap().get("value"), None);
        match db.execute("DESCRIBE t").unwrap() {
            QueryResult::Rows(rows) => assert_eq!(rows.len(), 1),
            other => panic!("unexpected result: {other:?}"),
        }
        db.execute("DROP TABLE IF EXISTS missing").unwrap();
        db.execute("DROP INDEX IF EXISTS missing").unwrap();
        assert!(matches!(
            db.execute("DROP TABLE missing"),
            Err(SqlError::Execution(_))
        ));
        db.execute("DROP TABLE t").unwrap();
        match db.execute("SHOW TABLES").unwrap() {
            QueryResult::Rows(rows) => assert!(rows.is_empty()),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn common_table_expressions() {
        let mut db = database();
        let result = db
            .execute("WITH adults AS (SELECT id, name FROM users WHERE age >= 18) SELECT name FROM adults ORDER BY name")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows,
                    vec![json!({ "name": "Ada" }), json!({ "name": "Mateo" })]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }

        let result = db
            .execute("WITH a AS (SELECT id FROM users), b AS (SELECT id FROM a) SELECT COUNT(*) AS n FROM b")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows[0], json!({ "n": 3 })),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn views() {
        let mut db = database();
        db.execute("CREATE VIEW adult_names AS SELECT name FROM users WHERE age >= 18")
            .unwrap();
        let result = db
            .execute("SELECT name FROM adult_names ORDER BY name")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows,
                    vec![json!({ "name": "Ada" }), json!({ "name": "Mateo" })]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }
        db.execute("DROP VIEW adult_names").unwrap();
        assert!(matches!(
            db.execute("DROP VIEW adult_names"),
            Err(SqlError::Execution(_))
        ));
    }

    #[test]
    fn window_functions() {
        let mut db = database();
        let result = db
            .execute(
                "SELECT name, ROW_NUMBER() OVER (ORDER BY age DESC) AS position FROM users ORDER BY position",
            )
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows[0], json!({ "name": "Ada", "position": 1 }));
                assert_eq!(rows[2], json!({ "name": "Linus", "position": 3 }));
            }
            other => panic!("unexpected result: {other:?}"),
        }

        db.execute("CREATE TABLE sales (id, region, amount)")
            .unwrap();
        db.execute("INSERT INTO sales (id, region, amount) VALUES ('1', 'north', 10)")
            .unwrap();
        db.execute("INSERT INTO sales (id, region, amount) VALUES ('2', 'north', 5)")
            .unwrap();
        db.execute("INSERT INTO sales (id, region, amount) VALUES ('3', 'south', 7)")
            .unwrap();
        let result = db
            .execute("SELECT region, SUM(amount) OVER (PARTITION BY region) AS total FROM sales ORDER BY region")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows[0], json!({ "region": "north", "total": 15 }));
                assert_eq!(rows[1], json!({ "region": "north", "total": 15 }));
                assert_eq!(rows[2], json!({ "region": "south", "total": 7 }));
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn insert_on_conflict() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE users (id TEXT PRIMARY KEY, balance INTEGER)")
            .unwrap();
        db.execute("INSERT INTO users (id, balance) VALUES ('1', 100)")
            .unwrap();

        db.execute("INSERT INTO users (id, balance) VALUES ('1', 50) ON CONFLICT (id) DO NOTHING")
            .unwrap();
        assert_eq!(
            db.get("users", "1").unwrap().get("balance"),
            Some(&json!(100))
        );

        db.execute("INSERT INTO users (id, balance) VALUES ('1', 50) ON CONFLICT (id) DO UPDATE SET balance = 50")
            .unwrap();
        assert_eq!(
            db.get("users", "1").unwrap().get("balance"),
            Some(&json!(50))
        );

        assert!(matches!(
            db.execute("INSERT INTO users (id, balance) VALUES ('1', 1)"),
            Err(SqlError::Execution(_))
        ));
    }

    #[test]
    fn insert_select() {
        let mut db = database();
        db.execute("CREATE TABLE adults (id TEXT PRIMARY KEY, name TEXT)")
            .unwrap();
        let result = db
            .execute("INSERT INTO adults (id, name) SELECT id, name FROM users WHERE age >= 18")
            .unwrap();
        assert_eq!(result, QueryResult::Affected(2));
        assert_eq!(db.len("adults"), 2);
        assert_eq!(
            db.get("adults", "1").unwrap().get("name"),
            Some(&json!("Mateo"))
        );
    }

    #[test]
    fn case_expressions() {
        let mut db = database();
        let result = db
            .execute("SELECT name, CASE WHEN age >= 18 THEN 'adult' ELSE 'minor' END AS kind FROM users ORDER BY name")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows[0], json!({ "name": "Ada", "kind": "adult" }));
                assert_eq!(rows[1], json!({ "name": "Linus", "kind": "minor" }));
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn group_by_multiple_columns() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE sales (id, region, year, amount)")
            .unwrap();
        for (id, region, year, amount) in [
            ("1", "north", 2024, 10),
            ("2", "north", 2024, 5),
            ("3", "north", 2025, 7),
            ("4", "south", 2024, 3),
        ] {
            db.execute(&format!(
                "INSERT INTO sales (id, region, year, amount) VALUES ('{id}', '{region}', {year}, {amount})"
            ))
            .unwrap();
        }
        let result = db
            .execute("SELECT region, year, SUM(amount) AS total FROM sales GROUP BY region, year ORDER BY region")
            .unwrap();
        let rows = match result {
            QueryResult::Rows(rows) => rows,
            other => panic!("unexpected result: {other:?}"),
        };
        assert_eq!(rows.len(), 3);
        let find = |region: &str, year: i64| {
            rows.iter()
                .find(|row| row["region"] == json!(region) && row["year"] == json!(year))
                .cloned()
        };
        assert_eq!(find("north", 2024).unwrap()["total"], json!(15));
        assert_eq!(find("north", 2025).unwrap()["total"], json!(7));
        assert_eq!(find("south", 2024).unwrap()["total"], json!(3));
    }

    #[test]
    fn create_table_as_select() {
        let mut db = database();
        let result = db
            .execute("CREATE TABLE adults AS SELECT id, name FROM users WHERE age >= 18")
            .unwrap();
        assert_eq!(result, QueryResult::Affected(2));
        assert_eq!(db.len("adults"), 2);
        let result = db.execute("SELECT name FROM adults ORDER BY name").unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows,
                    vec![json!({ "name": "Ada" }), json!({ "name": "Mateo" })]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn rename_table_moves_rows_and_schema() {
        let mut db = database();
        db.execute("ALTER TABLE users RENAME TO people").unwrap();
        assert_eq!(db.len("people"), 3);
        assert_eq!(db.len("users"), 0);
        assert!(db.get(SCHEMA_COLLECTION, "users").is_none());
        assert!(db.get(SCHEMA_COLLECTION, "people").is_some());
        assert!(matches!(
            db.execute("SELECT * FROM users"),
            Err(SqlError::Execution(_))
        ));
    }

    #[test]
    fn order_by_multiple_columns() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id, a, b)").unwrap();
        for (id, a, b) in [("1", 1, 2), ("2", 1, 1), ("3", 2, 1)] {
            db.execute(&format!(
                "INSERT INTO t (id, a, b) VALUES ('{id}', {a}, {b})"
            ))
            .unwrap();
        }
        let result = db
            .execute("SELECT id FROM t ORDER BY a DESC, b ASC")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows,
                    vec![
                        json!({ "id": "3" }),
                        json!({ "id": "2" }),
                        json!({ "id": "1" })
                    ]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn aggregate_distinct() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id, region)").unwrap();
        for (id, region) in [("1", "north"), ("2", "north"), ("3", "south")] {
            db.execute(&format!(
                "INSERT INTO t (id, region) VALUES ('{id}', '{region}')"
            ))
            .unwrap();
        }
        let result = db
            .execute("SELECT COUNT(DISTINCT region) AS regions, COUNT(*) AS rows FROM t")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows[0], json!({ "regions": 2, "rows": 3 }));
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn order_by_nulls() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id, v)").unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('1', 2)").unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('2', null)")
            .unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('3', 1)").unwrap();

        let result = db
            .execute("SELECT id FROM t ORDER BY v ASC NULLS FIRST")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows,
                    vec![
                        json!({ "id": "2" }),
                        json!({ "id": "3" }),
                        json!({ "id": "1" })
                    ]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }

        let result = db
            .execute("SELECT id FROM t ORDER BY v DESC NULLS LAST")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows,
                    vec![
                        json!({ "id": "1" }),
                        json!({ "id": "3" }),
                        json!({ "id": "2" })
                    ]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn returning_clause() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id TEXT PRIMARY KEY, v INTEGER)")
            .unwrap();

        let result = db
            .execute("INSERT INTO t (id, v) VALUES ('1', 10) RETURNING *")
            .unwrap();
        assert_eq!(
            result,
            QueryResult::Rows(vec![json!({ "id": "1", "v": 10 })])
        );

        let result = db
            .execute("UPDATE t SET v = 20 WHERE id = '1' RETURNING v")
            .unwrap();
        assert_eq!(result, QueryResult::Rows(vec![json!({ "v": 20 })]));

        let result = db
            .execute("DELETE FROM t WHERE id = '1' RETURNING *")
            .unwrap();
        assert_eq!(
            result,
            QueryResult::Rows(vec![json!({ "id": "1", "v": 20 })])
        );
        assert_eq!(db.len("t"), 0);
    }

    #[test]
    fn table_aliases() {
        let mut db = database();
        let result = db
            .execute("SELECT u.name FROM users AS u WHERE u.age > 18 ORDER BY u.name")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows,
                    vec![json!({ "u.name": "Ada" }), json!({ "u.name": "Mateo" })]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn aggregate_filter() {
        let mut db = database();
        let result = db
            .execute(
                "SELECT COUNT(*) FILTER (WHERE age >= 18) AS adults, COUNT(*) AS total FROM users",
            )
            .unwrap();
        match result {
            QueryResult::Rows(rows) => assert_eq!(rows[0], json!({ "adults": 2, "total": 3 })),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn scalar_functions() {
        let mut db = database();
        let result = db
            .execute("SELECT LOWER(name) AS lower, LENGTH(name) AS len, COALESCE(nickname, name) AS display FROM users WHERE id = '1'")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows[0],
                    json!({ "lower": "mateo", "len": 5, "display": "Mateo" })
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }

        let result = db
            .execute("SELECT ABS(-5) AS a, ROUND(2.71828, 2) AS r, NULLIF(name, 'Mateo') AS n FROM users WHERE id = '1'")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows[0], json!({ "a": 5, "r": 2.72, "n": null }));
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn update_from_and_delete_using() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE users (id, name, balance)")
            .unwrap();
        db.execute("CREATE TABLE bonuses (user_id, amount)")
            .unwrap();
        db.execute("INSERT INTO users (id, name, balance) VALUES ('1', 'Mateo', 0)")
            .unwrap();
        db.execute("INSERT INTO users (id, name, balance) VALUES ('2', 'Ada', 5)")
            .unwrap();
        db.execute("INSERT INTO bonuses (user_id, amount) VALUES ('1', 100)")
            .unwrap();

        let result = db
            .execute("UPDATE users SET balance = bonuses.amount FROM bonuses WHERE users.id = bonuses.user_id")
            .unwrap();
        assert_eq!(result, QueryResult::Affected(1));
        assert_eq!(
            db.get("users", "1").unwrap().get("balance"),
            Some(&json!(100))
        );
        assert_eq!(
            db.get("users", "2").unwrap().get("balance"),
            Some(&json!(5))
        );

        let result = db
            .execute("DELETE FROM users USING bonuses WHERE users.id = bonuses.user_id")
            .unwrap();
        assert_eq!(result, QueryResult::Affected(1));
        assert_eq!(db.len("users"), 1);
    }

    #[test]
    fn default_values() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id TEXT PRIMARY KEY, status TEXT DEFAULT 'active', score INTEGER DEFAULT 0)")
            .unwrap();
        db.execute("INSERT INTO t (id) VALUES ('1')").unwrap();
        let row = db.get("t", "1").unwrap();
        assert_eq!(row.get("status"), Some(&json!("active")));
        assert_eq!(row.get("score"), Some(&json!(0)));

        db.execute("CREATE TABLE logs (message TEXT DEFAULT 'none', level INTEGER DEFAULT 1)")
            .unwrap();
        db.execute("INSERT INTO logs DEFAULT VALUES").unwrap();
        assert_eq!(db.len("logs"), 1);
        let row = db.get("logs", "row-1").unwrap();
        assert_eq!(row.get("message"), Some(&json!("none")));
        assert_eq!(row.get("level"), Some(&json!(1)));
    }

    #[test]
    fn select_without_from() {
        let mut db = MateoDB::in_memory();
        let result = db.execute("SELECT 1 AS one, 'hello' AS greeting").unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows, vec![json!({ "one": 1, "greeting": "hello" })]);
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn alter_column_default() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id, status TEXT DEFAULT 'active')")
            .unwrap();
        db.execute("INSERT INTO t (id) VALUES ('1')").unwrap();
        assert_eq!(
            db.get("t", "1").unwrap().get("status"),
            Some(&json!("active"))
        );

        db.execute("ALTER TABLE t ALTER COLUMN status SET DEFAULT 'idle'")
            .unwrap();
        db.execute("INSERT INTO t (id) VALUES ('2')").unwrap();
        assert_eq!(
            db.get("t", "2").unwrap().get("status"),
            Some(&json!("idle"))
        );

        db.execute("ALTER TABLE t ALTER COLUMN status DROP DEFAULT")
            .unwrap();
        db.execute("INSERT INTO t (id) VALUES ('3')").unwrap();
        assert_eq!(db.get("t", "3").unwrap().get("status"), None);
    }

    #[test]
    fn execute_script_runs_every_statement() {
        let mut db = MateoDB::in_memory();
        let results = db
            .execute_script(
                "CREATE TABLE t (id); INSERT INTO t (id) VALUES ('1'); INSERT INTO t (id) VALUES ('2'); SELECT id FROM t ORDER BY id;",
            )
            .unwrap();
        assert_eq!(results.len(), 4);
        match results.last().unwrap() {
            QueryResult::Rows(rows) => assert_eq!(rows.len(), 2),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn explain_analyze_reports_rows_and_time() {
        let mut db = database();
        let result = db
            .execute("EXPLAIN ANALYZE SELECT * FROM users WHERE age = 20")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(rows[0]["analyze"], json!(true));
                assert_eq!(rows[0]["rows"], json!(1));
                assert!(rows[0]["elapsed_ms"].is_number());
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn advanced_types_are_validated() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE events (id, day DATE, at TIMESTAMP, payload JSONB, tags ARRAY, price DECIMAL)")
            .unwrap();
        db.execute("INSERT INTO events (id, day, at, payload, tags, price) VALUES ('1', '2026-12-11', '2026-12-11T10:30:00Z', '{\"a\":1}', '[1,2]', 9.99)")
            .unwrap();
        assert!(matches!(
            db.execute("INSERT INTO events (id, day) VALUES ('2', 'not-a-date')"),
            Err(SqlError::Execution(_))
        ));
        assert!(matches!(
            db.execute("INSERT INTO events (id, payload) VALUES ('3', 'plain')"),
            Err(SqlError::Execution(_))
        ));
        assert!(matches!(
            db.execute("INSERT INTO events (id, tags) VALUES ('4', 'not-array')"),
            Err(SqlError::Execution(_))
        ));
    }

    #[test]
    fn date_and_time_functions() {
        let mut db = MateoDB::in_memory();
        let result = db
            .execute("SELECT CURRENT_DATE AS today, NOW() AS now")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                let today = rows[0]["today"].as_str().unwrap().to_string();
                assert_eq!(today.len(), 10);
                assert!(is_date(&today));
                let now = rows[0]["now"].as_str().unwrap();
                assert!(now.contains('T'));
                assert!(now.ends_with('Z'));
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn right_and_full_joins() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE a (id, name)").unwrap();
        db.execute("CREATE TABLE b (id, a_id)").unwrap();
        db.execute("INSERT INTO a (id, name) VALUES ('1', 'one')")
            .unwrap();
        db.execute("INSERT INTO a (id, name) VALUES ('2', 'two')")
            .unwrap();
        db.execute("INSERT INTO b (id, a_id) VALUES ('10', '1')")
            .unwrap();
        db.execute("INSERT INTO b (id, a_id) VALUES ('11', '2')")
            .unwrap();
        db.execute("INSERT INTO b (id, a_id) VALUES ('12', '99')")
            .unwrap();

        let rows = |result: QueryResult| match result {
            QueryResult::Rows(rows) => rows,
            other => panic!("unexpected result: {other:?}"),
        };

        assert_eq!(
            rows(
                db.execute("SELECT a.name, b.id FROM a RIGHT JOIN b ON a.id = b.a_id")
                    .unwrap()
            )
            .len(),
            3
        );
        assert_eq!(
            rows(
                db.execute("SELECT a.name, b.id FROM a FULL JOIN b ON a.id = b.a_id")
                    .unwrap()
            )
            .len(),
            3
        );
        assert_eq!(
            rows(
                db.execute("SELECT a.name, b.id FROM a LEFT JOIN b ON a.id = b.a_id")
                    .unwrap()
            )
            .len(),
            2
        );
    }

    #[test]
    fn multi_row_insert() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id TEXT PRIMARY KEY, v INTEGER)")
            .unwrap();
        let result = db
            .execute("INSERT INTO t (id, v) VALUES ('1', 1), ('2', 2), ('3', 3) RETURNING v")
            .unwrap();
        match result {
            QueryResult::Rows(rows) => {
                assert_eq!(
                    rows,
                    vec![json!({ "v": 1 }), json!({ "v": 2 }), json!({ "v": 3 })]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert_eq!(db.len("t"), 3);

        db.execute("INSERT INTO t (id, v) VALUES ('3', 30) ON CONFLICT (id) DO UPDATE SET v = 30")
            .unwrap();
        assert_eq!(db.get("t", "3").unwrap().get("v"), Some(&json!(30)));
    }

    #[test]
    fn vacuum_checkpoints_and_keeps_data() {
        let dir = std::env::temp_dir().join(format!(
            "mateodb-vacuum-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        {
            let mut db = MateoDB::open(&dir).unwrap();
            db.execute("CREATE TABLE t (id, v)").unwrap();
            db.execute("INSERT INTO t (id, v) VALUES ('1', 1)").unwrap();
            db.execute("VACUUM").unwrap();
            db.execute("INSERT INTO t (id, v) VALUES ('2', 2)").unwrap();
        }
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.len("t"), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn show_indexes_and_views() {
        let mut db = database();
        db.execute("CREATE VIEW adults AS SELECT id FROM users WHERE age >= 18")
            .unwrap();
        match db.execute("SHOW INDEXES").unwrap() {
            QueryResult::Rows(rows) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["index"], json!("idx_age"));
            }
            other => panic!("unexpected result: {other:?}"),
        }
        match db.execute("SHOW VIEWS").unwrap() {
            QueryResult::Rows(rows) => assert_eq!(rows[0]["view"], json!("adults")),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn alter_column_not_null() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id, v)").unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('1', null)")
            .unwrap();
        assert!(matches!(
            db.execute("ALTER TABLE t ALTER COLUMN v SET NOT NULL"),
            Err(SqlError::Execution(_))
        ));
        db.execute("UPDATE t SET v = 1 WHERE id = '1'").unwrap();
        db.execute("ALTER TABLE t ALTER COLUMN v SET NOT NULL")
            .unwrap();
        db.execute("ALTER TABLE t ALTER COLUMN v DROP NOT NULL")
            .unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('2', null)")
            .unwrap();
        assert_eq!(db.len("t"), 2);
    }

    #[test]
    fn alter_column_type_validates_existing_rows() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id, v)").unwrap();
        db.execute("INSERT INTO t (id, v) VALUES ('1', 'hello')")
            .unwrap();
        assert!(matches!(
            db.execute("ALTER TABLE t ALTER COLUMN v TYPE INTEGER"),
            Err(SqlError::Execution(_))
        ));
        db.execute("ALTER TABLE t ALTER COLUMN v TYPE TEXT")
            .unwrap();
        db.execute("ALTER TABLE t ALTER COLUMN v TYPE JSON")
            .unwrap();
        db.execute("UPDATE t SET v = 5 WHERE id = '1'").unwrap();
        db.execute("ALTER TABLE t ALTER COLUMN v SET DATA TYPE INTEGER")
            .unwrap();
        assert!(matches!(
            db.execute("INSERT INTO t (id, v) VALUES ('2', 'nope')"),
            Err(SqlError::Execution(_))
        ));
    }

    #[test]
    fn rename_column_updates_index_metadata() {
        let mut db = MateoDB::in_memory();
        db.execute("CREATE TABLE t (id, v)").unwrap();
        db.execute("CREATE INDEX idx_v ON t (v)").unwrap();
        db.execute("ALTER TABLE t RENAME COLUMN v TO value")
            .unwrap();
        match db.execute("SHOW INDEXES").unwrap() {
            QueryResult::Rows(rows) => assert_eq!(rows[0]["columns"], json!(["value"])),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn describe_view_shows_its_definition() {
        let mut db = database();
        db.execute("CREATE VIEW adults AS SELECT id FROM users WHERE age >= 18")
            .unwrap();
        match db.execute("DESCRIBE adults").unwrap() {
            QueryResult::Rows(rows) => {
                assert_eq!(rows[0]["view"], json!("adults"));
                assert!(rows[0]["sql"].as_str().unwrap().contains("SELECT"));
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn explain_write_statements() {
        let mut db = database();
        match db
            .execute("EXPLAIN UPDATE users SET age = 1 WHERE id = '1'")
            .unwrap()
        {
            QueryResult::Rows(rows) => assert_eq!(rows[0]["plan"], json!("UpdateScan")),
            other => panic!("unexpected result: {other:?}"),
        }
        match db.execute("EXPLAIN DELETE FROM users").unwrap() {
            QueryResult::Rows(rows) => assert_eq!(rows[0]["plan"], json!("DeleteScan")),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn isolation_level_syntax() {
        let mut db = MateoDB::in_memory();
        db.execute("BEGIN ISOLATION LEVEL SERIALIZABLE").unwrap();
        db.execute("COMMIT").unwrap();
        db.execute("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .unwrap();
        db.execute("ROLLBACK").unwrap();
        db.execute("START TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .unwrap();
        db.execute("COMMIT").unwrap();
        assert!(db.execute("BEGIN ISOLATION LEVEL BOGUS").is_err());
        assert!(!db.in_transaction());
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
