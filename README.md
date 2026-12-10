![MateoDB Banner](./assets/banner.png)

# MateoDB

A fast, modern, embeddable key-value database engine written in Rust.

[![Crates.io](https://img.shields.io/crates/v/mateodb.svg)](https://crates.io/crates/mateodb)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

## Overview

MateoDB is a lightweight database engine designed around a simple,
predictable key-value API. The current release ships with an in-memory
backend built on `std::collections::HashMap`, making it ideal for caching,
tests, prototypes, and as the foundation for future storage backends.

Highlights:

- Simple `set`, `get`, `delete`, and `len` API.
- Zero external dependencies.
- Fully documented with Rustdoc and covered by unit tests.
- Dual-licensed under MIT or Apache-2.0.

## Installation

Add MateoDB to your project with Cargo:

```sh
cargo add mateodb
```

Or add it manually to your `Cargo.toml`:

```toml
[dependencies]
mateodb = "0.1"
```

## Quick Start

```rust
use mateodb::MateoDB;

fn main() {
    let mut db = MateoDB::new();

    // Insert or update values.
    db.set("user:1", "Mateo");
    db.set("user:2", "Ada");

    // Read a value.
    assert_eq!(db.get("user:1").map(String::as_str), Some("Mateo"));

    // Check the number of stored entries.
    println!("entries: {}", db.len());

    // Remove a value.
    db.delete("user:2");
    assert_eq!(db.get("user:2"), None);
}
```

## Documentation

Generate and open the API docs locally:

```sh
cargo doc --open
```

## License

Licensed under either of:

- MIT License
- Apache License, Version 2.0

at your option.
