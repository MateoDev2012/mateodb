//! Tiny benchmark of the core operations.
//!
//! Run with: cargo run --release --example bench

use std::time::Instant;

use mateodb::MateoDB;
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = MateoDB::in_memory();
    let count = 10_000;

    let start = Instant::now();
    for i in 0..count {
        db.set("bench", &i.to_string(), json!({ "value": i }))?;
    }
    let writes = start.elapsed();

    let start = Instant::now();
    let mut total = 0i64;
    for i in 0..count {
        if let Some(value) = db.get("bench", &i.to_string()) {
            total += value
                .get("value")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
        }
    }
    let reads = start.elapsed();

    db.execute("CREATE TABLE bench (id, value)")?;
    for i in 0..count {
        db.execute(&format!(
            "INSERT INTO bench (id, value) VALUES ('{i}', {i})"
        ))?;
    }
    let start = Instant::now();
    let result = db.execute("SELECT id FROM bench WHERE value = 5000")?;
    let query = start.elapsed();

    println!("{count} writes: {writes:?}");
    println!("{count} reads:  {reads:?} (sum {total})");
    println!("indexed SQL lookup: {query:?} -> {result:?}");
    Ok(())
}
