//! Store Discord user data with an embedded MateoDB.
//!
//! Run with: cargo run --example discord_bot

use mateodb::MateoDB;
use serde_json::json;

fn main() -> mateodb::Result<()> {
    let mut db = MateoDB::open("./bot-data")?;

    // Save a user profile.
    db.set(
        "users",
        "42",
        json!({ "discord_id": "42", "username": "mateo", "balance": 100, "warnings": 0 }),
    )?;

    // Read it back.
    if let Some(user) = db.get("users", "42") {
        println!("stored user: {user}");
    }

    // Update one field.
    if let Some(user) = db.get("users", "42").cloned() {
        let mut user = user;
        user["balance"] = json!(150);
        db.set("users", "42", user)?;
    }

    // List every known user.
    println!("users: {:?}", db.keys("users"));

    // Persist a snapshot and trim the log.
    db.compact()?;
    Ok(())
}
