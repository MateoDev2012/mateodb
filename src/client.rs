//! Minimal synchronous client for the MateoDB HTTP server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

use serde_json::{json, Value};

use crate::error::{MateoDBError, Result};

/// A blocking HTTP/JSON client.
///
/// # Example
///
///     use mateodb::Client;
///     use serde_json::json;
///
///     let client = Client::new("127.0.0.1:7700").with_token("secret");
///     // client.put("users", "1", &json!({"name": "Mateo"}))?;
#[derive(Debug, Clone)]
pub struct Client {
    addr: String,
    token: Option<String>,
}

impl Client {
    /// Creates a client pointing at the given host:port.
    #[must_use]
    pub fn new(addr: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            token: None,
        }
    }

    /// Sets the bearer token used for every request.
    #[must_use]
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Checks that the server is alive.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached.
    pub fn health(&self) -> Result<Value> {
        self.request("GET", "/health", None)
    }

    /// Lists the collections stored on the server.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails.
    pub fn collections(&self) -> Result<Value> {
        self.request("GET", "/v1", None)
    }

    /// Lists the keys of a collection.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails.
    pub fn keys(&self, collection: &str) -> Result<Value> {
        let path = format!("/v1/{}", encode_segment(collection));
        self.request("GET", &path, None)
    }

    /// Lists a page of keys of a collection.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails.
    pub fn keys_page(&self, collection: &str, limit: usize, offset: usize) -> Result<Value> {
        self.request(
            "GET",
            &format!(
                "/v1/{}?limit={limit}&offset={offset}",
                encode_segment(collection)
            ),
            None,
        )
    }

    /// Lists a page of keys filtered by prefix.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails.
    pub fn keys_prefix(
        &self,
        collection: &str,
        prefix: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        self.request(
            "GET",
            &format!(
                "/v1/{}?prefix={}&limit={limit}&offset={offset}",
                encode_segment(collection),
                encode_segment(prefix)
            ),
            None,
        )
    }

    /// Reads a document.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError::Remote] with status 404 when the key is missing.
    pub fn get(&self, collection: &str, key: &str) -> Result<Value> {
        self.request(
            "GET",
            &format!("/v1/{}/{}", encode_segment(collection), encode_segment(key)),
            None,
        )
    }

    /// Writes a document.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails.
    pub fn put(&self, collection: &str, key: &str, value: &Value) -> Result<Value> {
        self.request(
            "PUT",
            &format!("/v1/{}/{}", encode_segment(collection), encode_segment(key)),
            Some(value),
        )
    }

    /// Deletes a document.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails.
    pub fn delete(&self, collection: &str, key: &str) -> Result<Value> {
        self.request(
            "DELETE",
            &format!("/v1/{}/{}", encode_segment(collection), encode_segment(key)),
            None,
        )
    }

    /// Runs one SQL statement on the server.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError::Remote] when the statement is rejected.
    pub fn sql(&self, query: &str) -> Result<Value> {
        self.request("POST", "/v1/sql", Some(&json!({ "query": query })))
    }

    /// Starts a server transaction and returns its JSON payload.
    ///
    /// # Errors
    ///
    /// Returns an error when the server rejects the request.
    pub fn begin(&self) -> Result<Value> {
        self.request_with("POST", "/v1/tx/begin", None, None)
    }

    /// Commits a server transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when the server rejects the commit.
    pub fn commit(&self, transaction: &str) -> Result<Value> {
        self.request_with("POST", "/v1/tx/commit", None, Some(transaction))
    }

    /// Rolls back a server transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when the server rejects the rollback.
    pub fn rollback(&self, transaction: &str) -> Result<Value> {
        self.request_with("POST", "/v1/tx/rollback", None, Some(transaction))
    }

    /// Reads a document inside a transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails.
    pub fn get_in(&self, transaction: &str, collection: &str, key: &str) -> Result<Value> {
        self.request_with(
            "GET",
            &format!("/v1/{}/{}", encode_segment(collection), encode_segment(key)),
            None,
            Some(transaction),
        )
    }

    /// Writes a document inside a transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails.
    pub fn put_in(
        &self,
        transaction: &str,
        collection: &str,
        key: &str,
        value: &Value,
    ) -> Result<Value> {
        self.request_with(
            "PUT",
            &format!("/v1/{}/{}", encode_segment(collection), encode_segment(key)),
            Some(value),
            Some(transaction),
        )
    }

    /// Deletes a document inside a transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails.
    pub fn delete_in(&self, transaction: &str, collection: &str, key: &str) -> Result<Value> {
        self.request_with(
            "DELETE",
            &format!("/v1/{}/{}", encode_segment(collection), encode_segment(key)),
            None,
            Some(transaction),
        )
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        self.request_with(method, path, body, None)
    }

    fn request_with(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        session: Option<&str>,
    ) -> Result<Value> {
        let mut stream = TcpStream::connect(&self.addr)?;
        let payload = match body {
            Some(value) => serde_json::to_vec(value)?,
            None => Vec::new(),
        };

        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.addr,
            payload.len()
        );
        if body.is_some() {
            head.push_str("Content-Type: application/json\r\n");
        }
        if let Some(token) = &self.token {
            head.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if let Some(session) = session {
            head.push_str(&format!("X-Transaction-Id: {session}\r\n"));
        }
        head.push_str("\r\n");

        stream.write_all(head.as_bytes())?;
        stream.write_all(&payload)?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line)?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);

        let mut content_length = 0;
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
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }

        let mut response_body = vec![0u8; content_length];
        reader.read_exact(&mut response_body)?;
        let value: Value = serde_json::from_slice(&response_body).unwrap_or(Value::Null);

        if status >= 400 {
            let message = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
                .to_string();
            return Err(MateoDBError::Remote { status, message });
        }
        Ok(value)
    }
}

fn encode_segment(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::serve;
    use crate::store::MateoDB;
    use std::net::TcpListener;
    use std::sync::{Arc, RwLock};

    #[test]
    fn client_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let engine = Arc::new(RwLock::new(MateoDB::in_memory()));
        std::thread::spawn(move || {
            let _ = serve(listener, engine, None, crate::server::Auth::default(), None);
        });

        let client = Client::new(addr);
        assert_eq!(client.health().unwrap(), json!({ "status": "ok" }));

        client
            .put("users", "1", &json!({ "name": "Mateo" }))
            .unwrap();
        assert_eq!(
            client.get("users", "1").unwrap(),
            json!({ "name": "Mateo" })
        );

        client.sql("CREATE TABLE t (id, v)").unwrap();
        client
            .sql("INSERT INTO t (id, v) VALUES ('1', 'x')")
            .unwrap();
        assert_eq!(
            client.sql("SELECT v FROM t WHERE id = '1'").unwrap(),
            json!({ "rows": [{ "v": "x" }] })
        );

        client.delete("users", "1").unwrap();
        assert!(client.get("users", "1").is_err());
    }
}
