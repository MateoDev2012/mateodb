//! Run a handful of SQL statements against an embedded MateoDB.
//!
//! Run with: cargo run --example sql_demo

use mateodb::MateoDB;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = MateoDB::in_memory();

    db.execute("CREATE TABLE users (id TEXT PRIMARY KEY, name TEXT, age INTEGER)")?;
    db.execute("INSERT INTO users (id, name, age) VALUES ('1', 'Mateo', 20)")?;
    db.execute("INSERT INTO users (id, name, age) VALUES ('2', 'Ada', 36)")?;
    db.execute("INSERT INTO users (id, name, age) VALUES ('3', 'Linus', 17)")?;

    let adults = db.execute("SELECT name, age FROM users WHERE age >= 18 ORDER BY age DESC")?;
    println!("adults: {adults:?}");

    let summary = db.execute("SELECT COUNT(*) AS total, AVG(age) AS average FROM users")?;
    println!("summary: {summary:?}");

    let ranked = db.execute(
        "SELECT name, RANK() OVER (ORDER BY age DESC) AS position FROM users ORDER BY position",
    )?;
    println!("ranked: {ranked:?}");

    db.execute("CREATE VIEW adults AS SELECT id, name FROM users WHERE age >= 18")?;
    println!("view: {:?}", db.execute("SELECT * FROM adults")?);

    Ok(())
}
