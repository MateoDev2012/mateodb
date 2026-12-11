//! Command-line entry point for the MateoDB HTTP server.

use std::process::ExitCode;

use mateodb::server::{run, ServerConfig};

fn main() -> ExitCode {
    let mut config = ServerConfig::default();

    if let Ok(token) = std::env::var("MATEODB_TOKEN") {
        config.token = Some(token);
    }
    if let Ok(addr) = std::env::var("MATEODB_ADDR") {
        config.addr = addr;
    }
    if let Ok(data) = std::env::var("MATEODB_DATA") {
        config.data_dir = data.into();
    }
    if let Ok(addr) = std::env::var("MATEODB_PG_ADDR") {
        config.pg_addr = Some(addr);
    }

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => {
                if let Some(value) = args.next() {
                    config.addr = value;
                }
            }
            "--data" => {
                if let Some(value) = args.next() {
                    config.data_dir = value.into();
                }
            }
            "--token" => {
                if let Some(value) = args.next() {
                    config.token = Some(value);
                }
            }
            "--pg-addr" => {
                if let Some(value) = args.next() {
                    config.pg_addr = Some(value);
                }
            }
            "--help" | "-h" => {
                println!(
                    "mateodb-server [--addr ADDR] [--data DIR] [--token TOKEN] [--pg-addr ADDR]"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        }
    }

    match run(config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
