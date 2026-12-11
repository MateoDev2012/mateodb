//! Minimal HTTP/JSON server exposing a MateoDB instance over the network.
//!
//! Endpoints:
//!
//! - GET /health
//! - GET /v1                        list collections
//! - GET /v1/{collection}           list keys of a collection
//! - GET /v1/{collection}/{key}     read a document
//! - PUT /v1/{collection}/{key}     write a JSON document
//! - DELETE /v1/{collection}/{key}  delete a document
//!
//! When a token is configured, every request must send
//! "Authorization: Bearer <token>".

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::error::Result;
use crate::store::MateoDB;

/// Counters exposed on the /metrics endpoint.
#[derive(Debug, Default)]
pub struct Metrics {
    requests: AtomicUsize,
    errors: AtomicUsize,
    sql_queries: AtomicUsize,
}

impl Metrics {
    fn record(&self, status: u16) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if status >= 400 {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_sql(&self) {
        self.sql_queries.fetch_add(1, Ordering::Relaxed);
    }

    /// Renders the counters in Prometheus text format.
    #[must_use]
    pub fn render(&self, open_transactions: bool) -> String {
        format!(
            "# HELP mateodb_requests_total Total HTTP requests.\n             # TYPE mateodb_requests_total counter\n             mateodb_requests_total {}\n             # HELP mateodb_errors_total HTTP responses with status >= 400.\n             # TYPE mateodb_errors_total counter\n             mateodb_errors_total {}\n             # HELP mateodb_sql_queries_total SQL statements executed.\n             # TYPE mateodb_sql_queries_total counter\n             mateodb_sql_queries_total {}\n             # HELP mateodb_open_transactions Whether a transaction is open.\n             # TYPE mateodb_open_transactions gauge\n             mateodb_open_transactions {}\n",
            self.requests.load(Ordering::Relaxed),
            self.errors.load(Ordering::Relaxed),
            self.sql_queries.load(Ordering::Relaxed),
            u8::from(open_transactions),
        )
    }
}

const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 256;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for the HTTP server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Address to bind, for example 127.0.0.1:7700.
    pub addr: String,
    /// Directory that holds the durable database files.
    pub data_dir: PathBuf,
    /// Optional bearer token required for every request.
    pub token: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            addr: "127.0.0.1:7700".to_string(),
            data_dir: PathBuf::from("mateodb-data"),
            token: None,
        }
    }
}

/// Runs the HTTP server until the process is stopped.
///
/// # Errors
///
/// Returns an error when the database cannot be opened or the address cannot
/// be bound.
pub fn run(config: ServerConfig) -> Result<()> {
    let engine = Arc::new(RwLock::new(MateoDB::open(&config.data_dir)?));
    let listener = TcpListener::bind(&config.addr)?;

    println!("MateoDB server listening on http://{}", config.addr);
    println!("Data directory: {}", config.data_dir.display());
    if config.token.is_some() {
        println!("Authentication: bearer token enabled");
    }

    serve(listener, engine, config.token)
}

/// Serves requests on an already bound listener.
///
/// # Errors
///
/// Returns an error only if the listener fails permanently; per-connection
/// errors are logged and ignored.
pub fn serve(
    listener: TcpListener,
    engine: Arc<RwLock<MateoDB>>,
    token: Option<String>,
) -> Result<()> {
    let connections = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(TransactionGate::new());
    for stream in listener.incoming() {
        match stream {
            Ok(mut stream) => {
                if connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    connections.fetch_sub(1, Ordering::SeqCst);
                    let response = Response::error(503, "server busy");
                    let _ = write_response(&mut stream, &response);
                    continue;
                }
                let engine = Arc::clone(&engine);
                let token = token.clone();
                let connections = Arc::clone(&connections);
                let gate = Arc::clone(&gate);
                std::thread::spawn(move || {
                    if let Err(err) = handle_connection(stream, &engine, &gate, token.as_deref()) {
                        eprintln!("connection error: {err}");
                    }
                    connections.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(err) => eprintln!("failed to accept connection: {err}"),
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
struct GateState {
    owner: Option<String>,
    busy: usize,
}

/// Coordinates server sessions so only one transaction is open at a time and
/// no other request can observe its uncommitted writes.
#[derive(Debug, Default)]
pub struct TransactionGate {
    state: Mutex<GateState>,
    changed: Condvar,
    metrics: Metrics,
}

impl TransactionGate {
    /// Creates an open gate.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Waits until a request may run, then marks it in flight.
    fn enter(&self, session: Option<&str>) -> bool {
        let mut state = self.lock();
        let deadline = Instant::now() + CONNECTION_TIMEOUT;
        loop {
            match state.owner.as_deref() {
                Some(current) if Some(current) != session => {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    let (guard, _) = self
                        .changed
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(|err| err.into_inner());
                    state = guard;
                }
                _ => {
                    state.busy += 1;
                    return true;
                }
            }
        }
    }

    fn leave(&self) {
        let mut state = self.lock();
        state.busy = state.busy.saturating_sub(1);
        self.changed.notify_all();
    }

    /// Reserves the transaction slot for a session once no request is in flight.
    fn begin(&self, id: &str) -> bool {
        let mut state = self.lock();
        while state.busy > 0 {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|err| err.into_inner());
        }
        if state.owner.is_some() {
            return false;
        }
        state.owner = Some(id.to_string());
        true
    }

    fn finish(&self) {
        let mut state = self.lock();
        state.owner = None;
        self.changed.notify_all();
    }

    fn owner(&self) -> Option<String> {
        self.lock().owner.clone()
    }

    /// Returns the server-wide metrics counters.
    #[must_use]
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }
}

/// A parsed HTTP request.
#[derive(Debug)]
pub struct Request {
    /// HTTP method, for example GET or PUT.
    pub method: String,
    /// Request path, including any query string.
    pub path: String,
    /// Lower-cased header names mapped to their values.
    pub headers: HashMap<String, String>,
    /// Raw request body.
    pub body: Vec<u8>,
}

/// An HTTP response produced by the request handler.
#[derive(Debug)]
pub struct Response {
    /// HTTP status code.
    pub status: u16,
    /// Response body.
    pub body: Vec<u8>,
    /// MIME type of the body.
    pub content_type: &'static str,
}

impl Response {
    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            body: serde_json::to_vec(&value).unwrap_or_default(),
            content_type: "application/json",
        }
    }

    fn text(status: u16, body: String) -> Self {
        Self {
            status,
            body: body.into_bytes(),
            content_type: "text/plain; version=0.0.4",
        }
    }

    fn error(status: u16, message: &str) -> Self {
        Self::json(status, json!({ "error": message }))
    }
}

/// Handles one request against the shared database.
///
/// Exposed separately from the socket loop so it can be tested directly.
pub fn handle_request(
    engine: &RwLock<MateoDB>,
    gate: &TransactionGate,
    token: Option<&str>,
    request: &Request,
) -> Response {
    if let Some(expected) = token {
        let expected_header = format!("Bearer {expected}");
        let provided = request.headers.get("authorization").map(String::as_str);
        if provided != Some(expected_header.as_str()) {
            return Response::error(401, "unauthorized");
        }
    }

    let path = request.path.split('?').next().unwrap_or("/");
    let segments: Vec<String> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(percent_decode)
        .collect();
    let method = request.method.as_str();
    let session = request.headers.get("x-transaction-id").map(String::as_str);

    if method == "POST" {
        if let [v1, tx, action] = segments.as_slice() {
            if v1 == "v1" && tx == "tx" {
                return handle_transaction_control(engine, gate, action, session);
            }
        }
    }

    if !gate.enter(session) {
        return Response::error(409, "another transaction is in progress");
    }

    let response = match (method, segments.as_slice()) {
        ("GET", [health]) if health == "health" => Response::json(200, json!({ "status": "ok" })),
        ("GET", [metrics]) if metrics == "metrics" => {
            Response::text(200, gate.metrics().render(gate.owner().is_some()))
        }
        ("GET", []) => Response::json(
            200,
            json!({ "name": "MateoDB", "version": env!("CARGO_PKG_VERSION") }),
        ),
        ("GET", [v1]) if v1 == "v1" => {
            let db = engine.read().unwrap_or_else(|err| err.into_inner());
            Response::json(200, json!({ "collections": db.collections() }))
        }
        ("GET", [v1, collection]) if v1 == "v1" => {
            let db = engine.read().unwrap_or_else(|err| err.into_inner());
            Response::json(
                200,
                json!({ "collection": collection, "keys": db.keys(collection) }),
            )
        }
        ("GET", [v1, collection, key]) if v1 == "v1" => {
            let db = engine.read().unwrap_or_else(|err| err.into_inner());
            match db.get(collection, key) {
                Some(value) => Response::json(200, value.clone()),
                None => Response::error(404, "not found"),
            }
        }
        ("PUT", [v1, collection, key]) if v1 == "v1" => {
            let value: Value = match serde_json::from_slice(&request.body) {
                Ok(value) => value,
                Err(err) => return Response::error(400, &format!("invalid JSON: {err}")),
            };
            let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
            match db.set(collection, key, value) {
                Ok(()) => Response::json(200, json!({ "ok": true })),
                Err(err) => Response::error(500, &err.to_string()),
            }
        }
        ("POST", [v1, sql]) if v1 == "v1" && sql == "sql" => {
            let payload: Value = match serde_json::from_slice(&request.body) {
                Ok(value) => value,
                Err(err) => return Response::error(400, &format!("invalid JSON: {err}")),
            };
            let Some(query) = payload.get("query").and_then(Value::as_str) else {
                return Response::error(400, "missing query field");
            };
            gate.metrics().record_sql();
            let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
            match crate::sql::execute(&mut db, query) {
                Ok(result) => Response::json(200, result.to_json()),
                Err(err) => Response::json(400, json!({ "error": err.to_string() })),
            }
        }
        ("DELETE", [v1, collection, key]) if v1 == "v1" => {
            let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
            match db.delete(collection, key) {
                Ok(deleted) => Response::json(200, json!({ "deleted": deleted })),
                Err(err) => Response::error(500, &err.to_string()),
            }
        }
        _ => Response::error(404, "route not found"),
    };
    gate.leave();
    response
}

fn handle_transaction_control(
    engine: &RwLock<MateoDB>,
    gate: &TransactionGate,
    action: &str,
    session: Option<&str>,
) -> Response {
    match action {
        "begin" => {
            let id = format!(
                "tx-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or(0)
            );
            if !gate.begin(&id) {
                return Response::error(409, "a transaction is already in progress");
            }
            let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
            match db.begin() {
                Ok(()) => Response::json(200, json!({ "transaction": id })),
                Err(err) => {
                    drop(db);
                    gate.finish();
                    Response::error(500, &err.to_string())
                }
            }
        }
        "commit" | "rollback" => {
            let owner = gate.owner();
            if owner.is_none() || owner.as_deref() != session {
                return Response::error(409, "no transaction for this session");
            }
            let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
            if action == "commit" {
                match db.commit() {
                    Ok(()) => {
                        drop(db);
                        gate.finish();
                        Response::json(200, json!({ "ok": true }))
                    }
                    Err(err) => Response::json(409, json!({ "error": err.to_string() })),
                }
            } else {
                let result = db.rollback();
                drop(db);
                gate.finish();
                match result {
                    Ok(()) => Response::json(200, json!({ "ok": true })),
                    Err(err) => Response::json(409, json!({ "error": err.to_string() })),
                }
            }
        }
        _ => Response::error(404, "route not found"),
    }
}

fn handle_connection(
    stream: TcpStream,
    engine: &RwLock<MateoDB>,
    gate: &TransactionGate,
    token: Option<&str>,
) -> Result<()> {
    stream.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;

    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    if length > MAX_BODY_BYTES {
        let response = Response::error(413, "request body too large");
        return write_response(&mut writer, &response);
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;

    let request = Request {
        method,
        path,
        headers,
        body,
    };
    let response = handle_request(engine, gate, token, &request);
    gate.metrics().record(response.status);
    write_response(&mut writer, &response)
}

fn write_response(stream: &mut TcpStream, response: &Response) -> Result<()> {
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    };
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len()
    )?;
    stream.write_all(&response.body)?;
    stream.flush()?;
    Ok(())
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MateoDB;

    fn request(method: &str, path: &str, body: &str) -> Request {
        Request {
            method: method.to_string(),
            path: path.to_string(),
            headers: HashMap::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn put_get_delete_roundtrip() {
        let engine = RwLock::new(MateoDB::in_memory());
        let gate = TransactionGate::new();

        let put = handle_request(
            &engine,
            &gate,
            None,
            &request("PUT", "/v1/users/1", r#"{"name":"Mateo"}"#),
        );
        assert_eq!(put.status, 200);

        let get = handle_request(&engine, &gate, None, &request("GET", "/v1/users/1", ""));
        assert_eq!(get.status, 200);
        let value: Value = serde_json::from_slice(&get.body).unwrap();
        assert_eq!(value, json!({ "name": "Mateo" }));

        let list = handle_request(&engine, &gate, None, &request("GET", "/v1/users", ""));
        assert_eq!(list.status, 200);

        let delete = handle_request(&engine, &gate, None, &request("DELETE", "/v1/users/1", ""));
        assert_eq!(delete.status, 200);

        let missing = handle_request(&engine, &gate, None, &request("GET", "/v1/users/1", ""));
        assert_eq!(missing.status, 404);
    }

    #[test]
    fn requires_token_when_configured() {
        let engine = RwLock::new(MateoDB::in_memory());
        let gate = TransactionGate::new();

        let unauthorized = handle_request(
            &engine,
            &gate,
            Some("secret"),
            &request("GET", "/health", ""),
        );
        assert_eq!(unauthorized.status, 401);

        let mut authorized = request("GET", "/health", "");
        authorized
            .headers
            .insert("authorization".to_string(), "Bearer secret".to_string());
        let response = handle_request(&engine, &gate, Some("secret"), &authorized);
        assert_eq!(response.status, 200);
    }

    #[test]
    fn sql_endpoint() {
        let engine = RwLock::new(MateoDB::in_memory());
        let gate = TransactionGate::new();

        let create = request(
            "POST",
            "/v1/sql",
            r#"{"query":"CREATE TABLE users (id, name)"}"#,
        );
        assert_eq!(handle_request(&engine, &gate, None, &create).status, 200);

        let insert = request(
            "POST",
            "/v1/sql",
            r#"{"query":"INSERT INTO users (id, name) VALUES ('1', 'Mateo')"}"#,
        );
        assert_eq!(handle_request(&engine, &gate, None, &insert).status, 200);

        let select = request(
            "POST",
            "/v1/sql",
            r#"{"query":"SELECT name FROM users WHERE id = '1'"}"#,
        );
        let response = handle_request(&engine, &gate, None, &select);
        assert_eq!(response.status, 200);
        let value: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(value, json!({ "rows": [{ "name": "Mateo" }] }));

        let invalid = request("POST", "/v1/sql", r#"{"query":"SELEC nope"}"#);
        assert_eq!(handle_request(&engine, &gate, None, &invalid).status, 400);
    }

    #[test]
    fn transaction_sessions() {
        let engine = RwLock::new(MateoDB::in_memory());
        let gate = TransactionGate::new();

        let begin = handle_request(&engine, &gate, None, &request("POST", "/v1/tx/begin", ""));
        assert_eq!(begin.status, 200);
        let payload: Value = serde_json::from_slice(&begin.body).unwrap();
        let id = payload["transaction"].as_str().unwrap().to_string();

        let mut put = request("PUT", "/v1/users/1", r#"{"name":"Mateo"}"#);
        put.headers
            .insert("x-transaction-id".to_string(), id.clone());
        assert_eq!(handle_request(&engine, &gate, None, &put).status, 200);

        let mut get = request("GET", "/v1/users/1", "");
        get.headers
            .insert("x-transaction-id".to_string(), id.clone());
        assert_eq!(handle_request(&engine, &gate, None, &get).status, 200);

        let mut rollback = request("POST", "/v1/tx/rollback", "");
        rollback.headers.insert("x-transaction-id".to_string(), id);
        assert_eq!(handle_request(&engine, &gate, None, &rollback).status, 200);

        let after = handle_request(&engine, &gate, None, &request("GET", "/v1/users/1", ""));
        assert_eq!(after.status, 404);
    }

    #[test]
    fn commit_without_begin_is_rejected() {
        let engine = RwLock::new(MateoDB::in_memory());
        let gate = TransactionGate::new();
        let response = handle_request(&engine, &gate, None, &request("POST", "/v1/tx/commit", ""));
        assert_eq!(response.status, 409);
    }

    #[test]
    fn rejects_invalid_json() {
        let engine = RwLock::new(MateoDB::in_memory());
        let gate = TransactionGate::new();
        let response = handle_request(&engine, &gate, None, &request("PUT", "/v1/c/k", "not json"));
        assert_eq!(response.status, 400);
    }
}
