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
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use native_tls::{Identity, TlsAcceptor};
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

/// Permissions granted to one API token.
#[derive(Debug, Clone, Default)]
pub struct Permissions {
    /// Full access to every endpoint.
    pub admin: bool,
    /// Collections the token may read.
    pub read: Vec<String>,
    /// Collections the token may write.
    pub write: Vec<String>,
}

impl Permissions {
    fn allows(&self, collection: &str, write: bool) -> bool {
        if self.admin {
            return true;
        }
        let matches = |list: &[String]| list.iter().any(|entry| entry == collection);
        if write {
            matches(&self.write)
        } else {
            matches(&self.read) || matches(&self.write)
        }
    }
}

/// Token-based authentication and authorisation.
#[derive(Debug, Clone, Default)]
pub struct Auth {
    tokens: std::collections::HashMap<String, Permissions>,
}

impl Auth {
    /// Builds the configuration from JSON shaped like
    /// {"tokens": {"token": {"admin": true}, "bot": {"read": ["users"]}}}.
    #[must_use]
    pub fn from_json(value: &Value) -> Self {
        let mut tokens = std::collections::HashMap::new();
        if let Some(entries) = value.get("tokens").and_then(Value::as_object) {
            for (token, config) in entries {
                let list = |name: &str| -> Vec<String> {
                    config
                        .get(name)
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                tokens.insert(
                    token.clone(),
                    Permissions {
                        admin: config
                            .get("admin")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        read: list("read"),
                        write: list("write"),
                    },
                );
            }
        }
        Self { tokens }
    }

    /// Returns true when no token is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    fn permissions(&self, token: &str) -> Option<&Permissions> {
        self.tokens.get(token)
    }
}

const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 256;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

/// TLS material for the HTTP server.
#[derive(Debug, Clone)]
pub struct TlsConfig {
    /// Path to a PKCS#12 (.p12/.pfx) file with the certificate and key.
    pub identity_path: PathBuf,
    /// Password protecting the PKCS#12 file.
    pub password: String,
}

/// Configuration for the HTTP server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Address to bind, for example 127.0.0.1:7700.
    pub addr: String,
    /// Directory that holds the durable database files.
    pub data_dir: PathBuf,
    /// Optional bearer token required for every request.
    pub token: Option<String>,
    /// Multi-token authentication with per-collection permissions.
    pub auth: Auth,
    /// Optional TLS configuration.
    pub tls: Option<TlsConfig>,
    /// Optional address for the PostgreSQL wire protocol listener.
    pub pg_addr: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            addr: "127.0.0.1:7700".to_string(),
            data_dir: PathBuf::from("mateodb-data"),
            token: None,
            auth: Auth::default(),
            tls: None,
            pg_addr: None,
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
    let mut config = config;
    if let Ok(path) = std::env::var("MATEODB_USERS") {
        let raw = std::fs::read_to_string(path)?;
        let value: Value = serde_json::from_str(&raw)?;
        config.auth = Auth::from_json(&value);
    }
    if let Ok(path) = std::env::var("MATEODB_TLS_P12") {
        config.tls = Some(TlsConfig {
            identity_path: path.into(),
            password: std::env::var("MATEODB_TLS_PASSWORD").unwrap_or_default(),
        });
    }
    let tls = match &config.tls {
        Some(tls) => {
            let identity =
                Identity::from_pkcs12(&std::fs::read(&tls.identity_path)?, &tls.password)
                    .map_err(std::io::Error::other)?;
            Some(TlsAcceptor::new(identity).map_err(std::io::Error::other)?)
        }
        None => None,
    };
    let engine = Arc::new(RwLock::new(MateoDB::open_from_env(&config.data_dir)?));
    let listener = TcpListener::bind(&config.addr)?;
    let gate = Arc::new(TransactionGate::with_auth(config.auth));

    if let Some(pg_addr) = &config.pg_addr {
        let pg_listener = TcpListener::bind(pg_addr)?;
        let pg_engine = Arc::clone(&engine);
        let pg_gate = Arc::clone(&gate);
        let pg_token = config.token.clone();
        println!("PostgreSQL protocol listening on {pg_addr}");
        std::thread::spawn(move || {
            if let Err(err) = crate::pgwire::serve(pg_listener, pg_engine, pg_gate, pg_token) {
                eprintln!("postgres protocol server stopped: {err}");
            }
        });
    }

    println!("MateoDB server listening on http://{}", config.addr);
    println!("Data directory: {}", config.data_dir.display());
    if config.token.is_some() {
        println!("Authentication: bearer token enabled");
    }

    serve_with_gate(listener, engine, config.token, gate, tls)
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
    auth: Auth,
    tls: Option<TlsAcceptor>,
) -> Result<()> {
    let gate = Arc::new(TransactionGate::with_auth(auth));
    serve_with_gate(listener, engine, token, gate, tls)
}

/// Serves HTTP requests with a shared transaction gate.
///
/// # Errors
///
/// Returns an error only if the listener fails permanently; per-connection
/// errors are logged and ignored.
pub fn serve_with_gate(
    listener: TcpListener,
    engine: Arc<RwLock<MateoDB>>,
    token: Option<String>,
    gate: Arc<TransactionGate>,
    tls: Option<TlsAcceptor>,
) -> Result<()> {
    let connections = Arc::new(AtomicUsize::new(0));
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
                let tls = tls.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(CONNECTION_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(CONNECTION_TIMEOUT));
                    let result = match tls {
                        Some(acceptor) => match acceptor.accept(stream) {
                            Ok(tls_stream) => {
                                handle_connection(tls_stream, &engine, &gate, token.as_deref())
                            }
                            Err(err) => {
                                Err(crate::error::MateoDBError::Io(std::io::Error::other(err)))
                            }
                        },
                        None => handle_connection(stream, &engine, &gate, token.as_deref()),
                    };
                    if let Err(err) = result {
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
    auth: Auth,
}

impl TransactionGate {
    /// Creates an open gate.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a gate with token authentication enabled.
    #[must_use]
    pub fn with_auth(auth: Auth) -> Self {
        Self {
            auth,
            ..Self::default()
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Waits until a request may run, then marks it in flight.
    pub(crate) fn enter(&self, session: Option<&str>) -> bool {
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

    pub(crate) fn leave(&self) {
        let mut state = self.lock();
        state.busy = state.busy.saturating_sub(1);
        self.changed.notify_all();
    }

    /// Reserves the transaction slot for a session once no request is in flight.
    pub(crate) fn begin(&self, id: &str) -> bool {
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

    pub(crate) fn finish(&self) {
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

    /// Returns the authentication configuration.
    #[must_use]
    pub fn auth(&self) -> &Auth {
        &self.auth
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
    let path = request.path.split('?').next().unwrap_or("/");
    let segments: Vec<String> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(percent_decode)
        .collect();
    let method = request.method.as_str();
    let session = request.headers.get("x-transaction-id").map(String::as_str);
    let query = request
        .path
        .split_once('?')
        .map(|(_, query)| query)
        .unwrap_or("");
    let limit = query_param(query, "limit").and_then(|value| value.parse::<usize>().ok());
    let offset = query_param(query, "offset")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let prefix = query_param(query, "prefix");

    let permissions = match authenticate(gate, token, request) {
        Ok(permissions) => permissions,
        Err(response) => return response,
    };

    if method == "POST" {
        if let [v1, tx, action] = segments.as_slice() {
            if v1 == "v1" && tx == "tx" {
                return handle_transaction_control(engine, gate, action, session);
            }
        }
    }

    if let Some(permissions) = permissions {
        if let [v1, collection, ..] = segments.as_slice() {
            if v1 == "v1" && collection != "sql" && collection != "tx" {
                let write = matches!(method, "PUT" | "DELETE" | "POST");
                if !permissions.allows(collection, write) {
                    return Response::error(403, "forbidden");
                }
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
            let mut keys = db.keys(collection);
            if let Some(prefix) = &prefix {
                keys.retain(|key| key.starts_with(prefix));
            }
            let total = keys.len();
            if offset > 0 {
                keys = keys.into_iter().skip(offset).collect();
            }
            if let Some(limit) = limit {
                keys.truncate(limit);
            }
            Response::json(
                200,
                json!({ "collection": collection, "keys": keys, "total": total }),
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

fn authenticate<'a>(
    gate: &'a TransactionGate,
    token: Option<&str>,
    request: &Request,
) -> std::result::Result<Option<&'a Permissions>, Response> {
    let provided = request
        .headers
        .get("authorization")
        .and_then(|value| value.strip_prefix("Bearer "));
    let auth = gate.auth();
    if !auth.is_empty() {
        let Some(permissions) = provided.and_then(|value| auth.permissions(value)) else {
            return Err(Response::error(401, "unauthorized"));
        };
        return Ok(Some(permissions));
    }
    if let Some(expected) = token {
        if provided != Some(expected) {
            return Err(Response::error(401, "unauthorized"));
        }
    }
    Ok(None)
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

fn handle_connection<S: Read + Write>(
    stream: S,
    engine: &RwLock<MateoDB>,
    gate: &TransactionGate,
    token: Option<&str>,
) -> Result<()> {
    let mut reader = BufReader::new(stream);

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
        return write_response(reader.get_mut(), &response);
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;

    let request = Request {
        method,
        path,
        headers,
        body,
    };
    let start = Instant::now();
    let response = handle_request(engine, gate, token, &request);
    gate.metrics().record(response.status);
    eprintln!(
        "{} {} -> {} ({} ms)",
        request.method,
        request.path,
        response.status,
        start.elapsed().as_millis()
    );
    write_response(reader.get_mut(), &response)
}

fn write_response<S: Write>(stream: &mut S, response: &Response) -> Result<()> {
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

fn query_param(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| percent_decode(value))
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
    fn auth_permissions_are_enforced() {
        let engine = RwLock::new(MateoDB::in_memory());
        let auth = Auth::from_json(&json!({ "tokens": {
            "admin": { "admin": true },
            "bot": { "read": ["users"], "write": ["users"] }
        }}));
        let gate = TransactionGate::with_auth(auth);

        let mut put = request("PUT", "/v1/users/1", r#"{"name":"Mateo"}"#);
        put.headers
            .insert("authorization".to_string(), "Bearer bot".to_string());
        assert_eq!(handle_request(&engine, &gate, None, &put).status, 200);

        let mut forbidden = request("PUT", "/v1/other/1", "{}");
        forbidden
            .headers
            .insert("authorization".to_string(), "Bearer bot".to_string());
        assert_eq!(handle_request(&engine, &gate, None, &forbidden).status, 403);

        let mut admin = request("PUT", "/v1/other/1", "{}");
        admin
            .headers
            .insert("authorization".to_string(), "Bearer admin".to_string());
        assert_eq!(handle_request(&engine, &gate, None, &admin).status, 200);

        let missing = request("GET", "/v1/users/1", "");
        assert_eq!(handle_request(&engine, &gate, None, &missing).status, 401);
    }

    #[test]
    fn collection_listing_pagination_and_prefix() {
        let engine = RwLock::new(MateoDB::in_memory());
        let gate = TransactionGate::new();
        for key in ["user:1", "user:2", "guild:1"] {
            let put = request("PUT", &format!("/v1/c/{key}"), "1");
            assert_eq!(handle_request(&engine, &gate, None, &put).status, 200);
        }
        let response = handle_request(
            &engine,
            &gate,
            None,
            &request("GET", "/v1/c?prefix=user:&limit=1&offset=1", ""),
        );
        let value: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(value["total"], json!(2));
        assert_eq!(value["keys"], json!(["user:2"]));
    }

    #[test]
    fn metrics_endpoint() {
        let engine = RwLock::new(MateoDB::in_memory());
        let gate = TransactionGate::new();
        let response = handle_request(&engine, &gate, None, &request("GET", "/metrics", ""));
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "text/plain; version=0.0.4");
        let body = String::from_utf8(response.body).unwrap();
        assert!(body.contains("mateodb_requests_total"));
        assert!(body.contains("mateodb_open_transactions"));
    }

    #[test]
    fn rejects_invalid_json() {
        let engine = RwLock::new(MateoDB::in_memory());
        let gate = TransactionGate::new();
        let response = handle_request(&engine, &gate, None, &request("PUT", "/v1/c/k", "not json"));
        assert_eq!(response.status, 400);
    }
}
