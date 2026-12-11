//! Administration CLI for MateoDB.
//!
//! Commands:
//!
//! - info --data DIR
//! - backup --data DIR --out FILE
//! - restore --data DIR --from FILE

use std::path::PathBuf;
use std::process::ExitCode;

use mateodb::MateoDB;
use serde_json::{json, Map, Value};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let command = args.first().map(String::as_str).unwrap_or("help");
    let mut data = PathBuf::from("mateodb-data");
    let mut out: Option<PathBuf> = None;
    let mut from: Option<PathBuf> = None;

    let mut index = 1;
    while index < args.len() {
        let value = |index: usize, flag: &str| -> Result<String, String> {
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match args[index].as_str() {
            "--data" => {
                data = PathBuf::from(value(index + 1, "--data")?);
                index += 2;
            }
            "--out" => {
                out = Some(PathBuf::from(value(index + 1, "--out")?));
                index += 2;
            }
            "--from" => {
                from = Some(PathBuf::from(value(index + 1, "--from")?));
                index += 2;
            }
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    match command {
        "info" => {
            let db = MateoDB::open_from_env(&data)?;
            println!("data: {}", data.display());
            println!("documents: {}", db.total_len());
            for collection in db.collections() {
                println!("  {collection}: {}", db.len(&collection));
            }
        }
        "backup" => {
            let out = out.ok_or("backup needs --out FILE")?;
            let db = MateoDB::open_from_env(&data)?;
            let mut collections = Map::new();
            for collection in db.collections() {
                let mut entries = Map::new();
                for (key, value) in db.entries(&collection) {
                    entries.insert(key.to_string(), value.clone());
                }
                collections.insert(collection, Value::Object(entries));
            }
            let dump = json!({ "collections": collections });
            std::fs::write(&out, serde_json::to_vec_pretty(&dump)?)?;
            println!("backup written to {}", out.display());
        }
        "restore" => {
            let from = from.ok_or("restore needs --from FILE")?;
            let raw = std::fs::read(&from)?;
            let dump: Value = serde_json::from_slice(&raw)?;
            let collections = dump
                .get("collections")
                .and_then(Value::as_object)
                .ok_or("invalid backup file")?
                .clone();

            let mut db = MateoDB::open(&data)?;
            db.begin()?;
            let existing: Vec<(String, Vec<String>)> = db
                .collections()
                .into_iter()
                .map(|collection| {
                    let keys = db.keys(&collection);
                    (collection, keys)
                })
                .collect();
            for (collection, keys) in existing {
                for key in keys {
                    db.delete(&collection, &key)?;
                }
            }
            for (collection, rows) in collections {
                if let Some(rows) = rows.as_object() {
                    for (key, value) in rows {
                        db.set(&collection, key, value.clone())?;
                    }
                }
            }
            db.commit()?;
            db.compact()?;
            println!("restored into {}", data.display());
        }
        "check" => {
            if !data.exists() {
                return Err(format!("data directory {} does not exist", data.display()).into());
            }
            let db = MateoDB::open_from_env(&data)?;
            println!(
                "ok: {} collections, {} documents",
                db.collections().len(),
                db.total_len()
            );
            for collection in db.collections() {
                println!("  {collection}: {}", db.len(&collection));
            }
        }
        "compact" => {
            let mut db = MateoDB::open_from_env(&data)?;
            db.compact()?;
            println!("compacted {}", data.display());
        }
        "help" | "--help" | "-h" => {
            println!("mateodb-cli <info|check|compact|backup|restore> [--data DIR] [--out FILE] [--from FILE]");
        }
        other => return Err(format!("unknown command: {other}").into()),
    }
    Ok(())
}
