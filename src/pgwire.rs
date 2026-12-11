//! Minimal PostgreSQL wire protocol (simple query) for MateoDB.
//!
//! This lets standard PostgreSQL clients (`psql`, drivers) connect to a
//! MateoDB instance and run SQL through the regular string protocol.
//! Supported: startup (SSLRequest is declined, optional cleartext password
//! authentication), `Query`, `Sync`/`Flush` and `Terminate`. The extended
//! query protocol and binary formats are not implemented.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, RwLock};

use serde_json::Value;

use crate::error::Result;
use crate::server::TransactionGate;
use crate::sql::{self, QueryResult};
use crate::store::MateoDB;

const PROTOCOL_VERSION: i32 = 196_608;
const SSL_REQUEST: i32 = 80_877_103;
const GSSENC_REQUEST: i32 = 80_877_104;
const CANCEL_REQUEST: i32 = 80_877_102;
const MAX_STARTUP_BYTES: i32 = 1024 * 1024;
const TEXT_OID: i32 = 25;

/// Serves PostgreSQL wire protocol connections on an already bound listener.
///
/// Each connection runs in its own thread and shares the database and the
/// transaction gate with the HTTP server, so both protocols see the same
/// transactions.
///
/// # Errors
///
/// Returns an error only when the listener fails permanently.
pub fn serve(
    listener: TcpListener,
    engine: Arc<RwLock<MateoDB>>,
    gate: Arc<TransactionGate>,
    token: Option<String>,
) -> Result<()> {
    let mut next_id = 0u64;
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        next_id += 1;
        let engine = Arc::clone(&engine);
        let gate = Arc::clone(&gate);
        let token = token.clone();
        let session = format!("pg-{}-{next_id}", std::process::id());
        std::thread::spawn(move || {
            if let Err(err) = handle_connection(stream, &engine, &gate, token.as_deref(), &session)
            {
                eprintln!("postgres protocol connection error: {err}");
            }
        });
    }
    Ok(())
}

fn handle_connection(
    mut stream: TcpStream,
    engine: &RwLock<MateoDB>,
    gate: &TransactionGate,
    token: Option<&str>,
    session: &str,
) -> Result<()> {
    if !startup(&mut stream, token)? {
        return Ok(());
    }
    let mut owns_transaction = false;
    let outcome = query_loop(&mut stream, engine, gate, session, &mut owns_transaction);
    if owns_transaction {
        let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
        let _ = db.rollback();
        drop(db);
        gate.finish();
    }
    outcome
}

fn query_loop(
    stream: &mut TcpStream,
    engine: &RwLock<MateoDB>,
    gate: &TransactionGate,
    session: &str,
    owns_transaction: &mut bool,
) -> Result<()> {
    while let Some((tag, body)) = read_message(stream)? {
        match tag {
            b'Q' => {
                let query = c_string(&body);
                let outcome = run_query(engine, gate, session, query, owns_transaction);
                match &outcome {
                    Ok(result) => write_result(stream, result, query)?,
                    Err((code, message)) => write_error(stream, code, message)?,
                }
                write_ready(stream, *owns_transaction)?;
            }
            b'X' => break,
            b'S' | b'H' => write_ready(stream, *owns_transaction)?,
            _ => {}
        }
    }
    Ok(())
}

type QueryError = (&'static str, String);

fn run_query(
    engine: &RwLock<MateoDB>,
    gate: &TransactionGate,
    session: &str,
    query: &str,
    owns_transaction: &mut bool,
) -> std::result::Result<QueryResult, QueryError> {
    let trimmed = query.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return Ok(QueryResult::Ok);
    }
    let upper = trimmed.to_uppercase();
    let starts_transaction =
        upper == "BEGIN" || upper.starts_with("BEGIN ") || upper.starts_with("START TRANSACTION");
    let ends_transaction = upper.starts_with("COMMIT")
        || (upper.starts_with("ROLLBACK") && !upper.starts_with("ROLLBACK TO"));

    if starts_transaction {
        if !gate.begin(session) {
            return Err(("25001", "a transaction is already in progress".to_string()));
        }
        let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
        let result = sql::execute(&mut db, trimmed).map_err(sql_error);
        *owns_transaction = db.in_transaction();
        if !*owns_transaction {
            drop(db);
            gate.finish();
        }
        return result;
    }

    if ends_transaction && *owns_transaction {
        let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
        let result = sql::execute(&mut db, trimmed).map_err(sql_error);
        *owns_transaction = db.in_transaction();
        drop(db);
        if !*owns_transaction {
            gate.finish();
        }
        return result;
    }

    if !gate.enter(Some(session)) {
        return Err(("55P03", "another transaction is in progress".to_string()));
    }
    let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
    let result = sql::execute(&mut db, trimmed).map_err(sql_error);
    *owns_transaction = db.in_transaction();
    drop(db);
    gate.leave();
    result
}

fn sql_error(err: crate::sql::SqlError) -> QueryError {
    match err {
        crate::sql::SqlError::Parse { .. } => ("42601", err.to_string()),
        crate::sql::SqlError::Execution(_) => ("42000", err.to_string()),
    }
}

fn startup(stream: &mut TcpStream, token: Option<&str>) -> Result<bool> {
    loop {
        let Some(body) = read_startup(stream)? else {
            return Ok(false);
        };
        if body.len() < 4 {
            return Ok(false);
        }
        let code = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
        match code {
            SSL_REQUEST | GSSENC_REQUEST => {
                stream.write_all(b"N")?;
                stream.flush()?;
            }
            CANCEL_REQUEST => return Ok(false),
            PROTOCOL_VERSION => break,
            _ => return Ok(false),
        }
    }

    if let Some(token) = token {
        write_message(stream, b'R', &3i32.to_be_bytes())?;
        let Some((tag, body)) = read_message(stream)? else {
            return Ok(false);
        };
        if tag != b'p' {
            return Ok(false);
        }
        if c_string(&body) != token {
            write_error(stream, "28P01", "password authentication failed")?;
            return Ok(false);
        }
    }

    write_message(stream, b'R', &0i32.to_be_bytes())?;
    for (name, value) in [
        ("server_version", "14.0 (MateoDB)"),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
        ("TimeZone", "UTC"),
    ] {
        let mut body = Vec::new();
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
        write_message(stream, b'S', &body)?;
    }
    let mut key = Vec::new();
    key.extend_from_slice(&(std::process::id() as i32).to_be_bytes());
    key.extend_from_slice(&1234i32.to_be_bytes());
    write_message(stream, b'K', &key)?;
    write_ready(stream, false)?;
    Ok(true)
}

fn write_result(stream: &mut TcpStream, result: &QueryResult, query: &str) -> Result<()> {
    match result {
        QueryResult::Rows(rows) => {
            let columns = columns_of(rows);
            write_row_description(stream, &columns)?;
            for row in rows {
                write_data_row(stream, row, &columns)?;
            }
            write_command_complete(stream, &format!("SELECT {}", rows.len()))?;
        }
        QueryResult::Affected(count) => {
            write_command_complete(stream, &affected_tag(query, *count))?;
        }
        QueryResult::Ok => write_command_complete(stream, &ok_tag(query))?,
    }
    Ok(())
}

fn columns_of(rows: &[Value]) -> Vec<String> {
    rows.first()
        .and_then(Value::as_object)
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default()
}

fn value_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(if *flag { "t" } else { "f" }.to_string()),
        Value::Number(number) => Some(number.to_string()),
        other => Some(other.to_string()),
    }
}

fn affected_tag(query: &str, count: usize) -> String {
    let first = query.split_whitespace().next().unwrap_or("").to_uppercase();
    match first.as_str() {
        "INSERT" => format!("INSERT 0 {count}"),
        "UPDATE" => format!("UPDATE {count}"),
        "DELETE" => format!("DELETE {count}"),
        _ => format!("OK {count}"),
    }
}

fn ok_tag(query: &str) -> String {
    let first = query.split_whitespace().next().unwrap_or("").to_uppercase();
    match first.as_str() {
        "BEGIN" | "START" => "BEGIN".to_string(),
        "COMMIT" => "COMMIT".to_string(),
        "ROLLBACK" => "ROLLBACK".to_string(),
        "SAVEPOINT" => "SAVEPOINT".to_string(),
        "RELEASE" => "RELEASE".to_string(),
        "VACUUM" => "VACUUM".to_string(),
        _ => "OK".to_string(),
    }
}

fn write_row_description(stream: &mut TcpStream, columns: &[String]) -> Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&(columns.len() as i16).to_be_bytes());
    for name in columns {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0i32.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&TEXT_OID.to_be_bytes());
        body.extend_from_slice(&(-1i16).to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
    }
    write_message(stream, b'T', &body)
}

fn write_data_row(stream: &mut TcpStream, row: &Value, columns: &[String]) -> Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&(columns.len() as i16).to_be_bytes());
    for column in columns {
        match value_text(row.get(column)) {
            Some(text) => {
                body.extend_from_slice(&(text.len() as i32).to_be_bytes());
                body.extend_from_slice(text.as_bytes());
            }
            None => body.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    write_message(stream, b'D', &body)
}

fn write_command_complete(stream: &mut TcpStream, tag: &str) -> Result<()> {
    let mut body = tag.as_bytes().to_vec();
    body.push(0);
    write_message(stream, b'C', &body)
}

fn write_ready(stream: &mut TcpStream, in_transaction: bool) -> Result<()> {
    let status = if in_transaction { b'T' } else { b'I' };
    write_message(stream, b'Z', &[status])
}

fn write_error(stream: &mut TcpStream, code: &str, message: &str) -> Result<()> {
    let mut body = Vec::new();
    for (field, value) in [(b'S', "ERROR"), (b'V', "ERROR")] {
        body.push(field);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(b'C');
    body.extend_from_slice(code.as_bytes());
    body.push(0);
    body.push(b'M');
    body.extend_from_slice(message.as_bytes());
    body.push(0);
    body.push(0);
    write_message(stream, b'E', &body)
}

fn write_message(stream: &mut TcpStream, tag: u8, body: &[u8]) -> Result<()> {
    stream.write_all(&[tag])?;
    stream.write_all(&(i32::try_from(body.len() + 4).unwrap_or(i32::MAX)).to_be_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

fn read_startup(stream: &mut TcpStream) -> Result<Option<Vec<u8>>> {
    let mut length = [0u8; 4];
    if !read_exact_or_eof(stream, &mut length)? {
        return Ok(None);
    }
    let length = i32::from_be_bytes(length);
    if !(8..=MAX_STARTUP_BYTES).contains(&length) {
        return Ok(None);
    }
    let mut body = vec![0u8; (length - 4) as usize];
    if !read_exact_or_eof(stream, &mut body)? {
        return Ok(None);
    }
    Ok(Some(body))
}

fn read_message(stream: &mut TcpStream) -> Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0u8; 1];
    if !read_exact_or_eof(stream, &mut tag)? {
        return Ok(None);
    }
    let mut length = [0u8; 4];
    if !read_exact_or_eof(stream, &mut length)? {
        return Ok(None);
    }
    let length = i32::from_be_bytes(length);
    if !(4..=MAX_STARTUP_BYTES).contains(&length) {
        return Ok(None);
    }
    let mut body = vec![0u8; (length - 4) as usize];
    if !read_exact_or_eof(stream, &mut body)? {
        return Ok(None);
    }
    Ok(Some((tag[0], body)))
}

fn read_exact_or_eof(stream: &mut TcpStream, buffer: &mut [u8]) -> Result<bool> {
    let mut read = 0;
    while read < buffer.len() {
        match stream.read(&mut buffer[read..]) {
            Ok(0) => return Ok(false),
            Ok(count) => read += count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(true)
}

fn c_string(body: &[u8]) -> &str {
    let end = body
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(body.len());
    std::str::from_utf8(&body[..end]).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::RwLock;
    use std::thread;

    fn startup_message() -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        body.extend_from_slice(b"user\0mateodb\0\0");
        let mut message = Vec::new();
        message.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        message.extend_from_slice(&body);
        message
    }

    fn query_message(query: &str) -> Vec<u8> {
        let mut body = query.as_bytes().to_vec();
        body.push(0);
        let mut message = vec![b'Q'];
        message.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        message.extend_from_slice(&body);
        message
    }

    fn read_server_message(client: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut header = [0u8; 5];
        client.read_exact(&mut header).unwrap();
        let length = i32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        let mut body = vec![0u8; (length - 4) as usize];
        client.read_exact(&mut body).unwrap();
        (header[0], body)
    }

    fn read_until_ready(client: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
        let mut messages = Vec::new();
        loop {
            let message = read_server_message(client);
            let ready = message.0 == b'Z';
            messages.push(message);
            if ready {
                return messages;
            }
        }
    }

    #[test]
    fn simple_query_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let engine = Arc::new(RwLock::new(MateoDB::in_memory()));
        let gate = Arc::new(TransactionGate::new());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, &engine, &gate, None, "pg-test").unwrap();
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(&startup_message()).unwrap();
        let startup = read_until_ready(&mut client);
        assert_eq!(startup[0].0, b'R');
        assert_eq!(startup.last().unwrap().0, b'Z');

        client
            .write_all(&query_message("CREATE TABLE users (id, name)"))
            .unwrap();
        let created = read_until_ready(&mut client);
        assert_eq!(created.last().unwrap().0, b'Z');

        client
            .write_all(&query_message(
                "INSERT INTO users (id, name) VALUES ('1', 'Mateo')",
            ))
            .unwrap();
        let inserted = read_until_ready(&mut client);
        let complete = inserted.iter().find(|(tag, _)| *tag == b'C').unwrap();
        assert!(c_string(&complete.1).starts_with("INSERT"));

        client
            .write_all(&query_message("SELECT id, name FROM users"))
            .unwrap();
        let selected = read_until_ready(&mut client);
        let tags: Vec<u8> = selected.iter().map(|(tag, _)| *tag).collect();
        assert!(tags.contains(&b'T'));
        assert!(tags.contains(&b'D'));
        let description = selected.iter().find(|(tag, _)| *tag == b'T').unwrap();
        assert!(String::from_utf8_lossy(&description.1).contains("name"));

        client.write_all(&[b'X', 0, 0, 0, 4]).unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn invalid_sql_returns_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let engine = Arc::new(RwLock::new(MateoDB::in_memory()));
        let gate = Arc::new(TransactionGate::new());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, &engine, &gate, None, "pg-test").unwrap();
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(&startup_message()).unwrap();
        read_until_ready(&mut client);
        client.write_all(&query_message("THIS IS NOT SQL")).unwrap();
        let messages = read_until_ready(&mut client);
        assert!(messages.iter().any(|(tag, _)| *tag == b'E'));
        assert_eq!(messages.last().unwrap().0, b'Z');

        client.write_all(&[b'X', 0, 0, 0, 4]).unwrap();
        drop(client);
        server.join().unwrap();
    }
}
