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
use std::sync::{Arc, RwLock};

use serde_json::{json, Value};

use crate::error::Result;
use crate::store::MateoDB;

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

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let engine = Arc::clone(&engine);
                let token = config.token.clone();
                std::thread::spawn(move || {
                    if let Err(err) = handle_connection(stream, &engine, token.as_deref()) {
                        eprintln!("connection error: {err}");
                    }
                });
            }
            Err(err) => eprintln!("failed to accept connection: {err}"),
        }
    }
    Ok(())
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
    /// JSON response body.
    pub body: Vec<u8>,
}

impl Response {
    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            body: serde_json::to_vec(&value).unwrap_or_default(),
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

    match (method, segments.as_slice()) {
        ("GET", [health]) if health == "health" => Response::json(200, json!({ "status": "ok" })),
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
        ("DELETE", [v1, collection, key]) if v1 == "v1" => {
            let mut db = engine.write().unwrap_or_else(|err| err.into_inner());
            match db.delete(collection, key) {
                Ok(deleted) => Response::json(200, json!({ "deleted": deleted })),
                Err(err) => Response::error(500, &err.to_string()),
            }
        }
        _ => Response::error(404, "route not found"),
    }
}

fn handle_connection(
    stream: TcpStream,
    engine: &RwLock<MateoDB>,
    token: Option<&str>,
) -> Result<()> {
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
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;

    let request = Request {
        method,
        path,
        headers,
        body,
    };
    let response = handle_request(engine, token, &request);
    write_response(&mut writer, &response)
}

fn write_response(stream: &mut TcpStream, response: &Response) -> Result<()> {
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Unknown",
    };
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason,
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

        let put = handle_request(
            &engine,
            None,
            &request("PUT", "/v1/users/1", r#"{"name":"Mateo"}"#),
        );
        assert_eq!(put.status, 200);

        let get = handle_request(&engine, None, &request("GET", "/v1/users/1", ""));
        assert_eq!(get.status, 200);
        let value: Value = serde_json::from_slice(&get.body).unwrap();
        assert_eq!(value, json!({ "name": "Mateo" }));

        let list = handle_request(&engine, None, &request("GET", "/v1/users", ""));
        assert_eq!(list.status, 200);

        let delete = handle_request(&engine, None, &request("DELETE", "/v1/users/1", ""));
        assert_eq!(delete.status, 200);

        let missing = handle_request(&engine, None, &request("GET", "/v1/users/1", ""));
        assert_eq!(missing.status, 404);
    }

    #[test]
    fn requires_token_when_configured() {
        let engine = RwLock::new(MateoDB::in_memory());

        let unauthorized = handle_request(&engine, Some("secret"), &request("GET", "/health", ""));
        assert_eq!(unauthorized.status, 401);

        let mut authorized = request("GET", "/health", "");
        authorized
            .headers
            .insert("authorization".to_string(), "Bearer secret".to_string());
        let response = handle_request(&engine, Some("secret"), &authorized);
        assert_eq!(response.status, 200);
    }

    #[test]
    fn rejects_invalid_json() {
        let engine = RwLock::new(MateoDB::in_memory());
        let response = handle_request(&engine, None, &request("PUT", "/v1/c/k", "not json"));
        assert_eq!(response.status, 400);
    }
}
