//! End-to-end tests through the public API.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use mateodb::server::{serve, Auth};
use mateodb::{Client, MateoDB, QueryResult};
use serde_json::json;

fn temp_dir(name: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "mateodb-integration-{name}-{}-{unique}",
        std::process::id()
    ))
}

#[test]
fn durable_store_and_sql_survive_reopen() {
    let dir = temp_dir("durable");
    {
        let mut db = MateoDB::open(&dir).unwrap();
        db.execute("CREATE TABLE users (id TEXT PRIMARY KEY, name TEXT)")
            .unwrap();
        db.execute("INSERT INTO users (id, name) VALUES ('1', 'Mateo')")
            .unwrap();

        db.begin().unwrap();
        db.execute("INSERT INTO users (id, name) VALUES ('2', 'Ada')")
            .unwrap();
        db.rollback().unwrap();

        db.compact().unwrap();
    }

    let mut db = MateoDB::open(&dir).unwrap();
    assert_eq!(db.len("users"), 1);
    match db.execute("SELECT name FROM users").unwrap() {
        QueryResult::Rows(rows) => assert_eq!(rows, vec![json!({ "name": "Mateo" })]),
        other => panic!("unexpected result: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn server_and_client_roundtrip() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let engine = Arc::new(RwLock::new(MateoDB::in_memory()));
    std::thread::spawn(move || {
        let _ = serve(listener, engine, None, Auth::default(), None);
    });

    let client = Client::new(addr);
    client
        .put("users", "1", &json!({ "name": "Mateo" }))
        .unwrap();
    assert_eq!(
        client.get("users", "1").unwrap(),
        json!({ "name": "Mateo" })
    );

    // Pagination.
    client.put("paged", "a", &json!(1)).unwrap();
    client.put("paged", "b", &json!(2)).unwrap();
    client.put("paged", "c", &json!(3)).unwrap();
    let page = client.keys_page("paged", 2, 1).unwrap();
    assert_eq!(page["keys"], json!(["b", "c"]));
    assert_eq!(page["total"], json!(3));

    // Rolled-back transaction.
    let begin = client.begin().unwrap();
    let transaction = begin["transaction"].as_str().unwrap();
    client
        .put_in(transaction, "users", "2", &json!({ "name": "Ada" }))
        .unwrap();
    client.rollback(transaction).unwrap();
    assert!(client.get("users", "2").is_err());

    // Committed transaction.
    let begin = client.begin().unwrap();
    let transaction = begin["transaction"].as_str().unwrap();
    client
        .put_in(transaction, "users", "3", &json!({ "name": "Linus" }))
        .unwrap();
    client.commit(transaction).unwrap();
    assert_eq!(
        client.get("users", "3").unwrap(),
        json!({ "name": "Linus" })
    );
}
