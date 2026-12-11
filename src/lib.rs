//! # MateoDB
//!
//! MateoDB is a fast, modern, embeddable key-value database engine written in
//! Rust, with durable storage, JSON documents and an optional HTTP/JSON server.
//!
//! - Durable storage: write-ahead log plus snapshots.
//! - Collections of JSON documents.
//! - Thread-safe server layer with optional bearer-token authentication.
//!
//! # Example
//!
//!     use mateodb::MateoDB;
//!     use serde_json::json;
//!
//!     let mut db = MateoDB::in_memory();
//!     db.set("users", "1", json!({"name": "Mateo"})).unwrap();
//!
//!     assert_eq!(db.get("users", "1"), Some(&json!({"name": "Mateo"})));
//!     assert_eq!(db.len("users"), 1);
//!
//!     db.delete("users", "1").unwrap();
//!     assert!(db.is_empty("users"));
//!
//! # Transactions
//!
//!     use mateodb::MateoDB;
//!     use serde_json::json;
//!
//!     let mut db = MateoDB::in_memory();
//!     db.begin().unwrap();
//!     db.set("users", "1", json!({"name": "Mateo"})).unwrap();
//!     db.rollback().unwrap();
//!     assert_eq!(db.get("users", "1"), None);
//!
//! # Running the server
//!
//! Start the mateodb-server binary with the --data, --addr and --token flags,
//! for example: mateodb-server --data ./data --addr 127.0.0.1:7700 --token secret

pub mod buffer;
pub mod client;
pub mod error;
pub mod index;
pub mod pager;
pub mod pgwire;
pub mod server;
pub mod sql;
pub mod store;

pub use client::Client;
pub use error::{MateoDBError, Result};
pub use server::{run, ServerConfig};
pub use sql::{
    execute as execute_sql, execute_script as execute_sql_script, QueryResult, SqlError,
};
pub use store::{IsolationLevel, MateoDB};
