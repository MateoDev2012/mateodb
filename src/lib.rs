//! # MateoDB
//!
//! MateoDB is a fast, modern, embeddable key-value database engine written in
//! Rust.
//!
//! This crate currently ships with an in-memory backend built on top of
//! [`std::collections::HashMap`], which makes it a great fit for caching,
//! testing, prototyping, and as a reference implementation for future storage
//! backends.
//!
//! ## Example
//!
//! ```
//! use mateodb::MateoDB;
//!
//! let mut db = MateoDB::new();
//! db.set("language", "Rust");
//!
//! assert_eq!(db.get("language"), Some(&"Rust".to_string()));
//! assert_eq!(db.len(), 1);
//!
//! db.delete("language");
//! assert_eq!(db.get("language"), None);
//! ```

use std::collections::HashMap;

/// An in-memory key-value database.
///
/// `MateoDB` stores owned `String` keys and values in a [`HashMap`]. It is
/// cheap to construct, has no external dependencies, and is safe to use from
/// any thread that owns it.
///
/// # Example
///
/// ```
/// use mateodb::MateoDB;
///
/// let mut db = MateoDB::new();
/// db.set("user:1", "Mateo");
/// assert_eq!(db.get("user:1").map(String::as_str), Some("Mateo"));
/// ```
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MateoDB {
    store: HashMap<String, String>,
}

impl MateoDB {
    /// Creates a new, empty `MateoDB` instance.
    ///
    /// # Example
    ///
    /// ```
    /// use mateodb::MateoDB;
    ///
    /// let db = MateoDB::new();
    /// assert!(db.is_empty());
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self {
            store: HashMap::new(),
        }
    }

    /// Inserts a key-value pair into the database.
    ///
    /// If the key already exists, the previous value is replaced and returned
    /// by the internal map. Keys and values are converted into owned
    /// `String`s, so the database does not borrow from the caller.
    ///
    /// # Example
    ///
    /// ```
    /// use mateodb::MateoDB;
    ///
    /// let mut db = MateoDB::new();
    /// db.set("answer", "42");
    /// assert_eq!(db.get("answer").map(String::as_str), Some("42"));
    /// ```
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.store.insert(key.into(), value.into());
    }

    /// Returns a reference to the value associated with `key`.
    ///
    /// Returns [`None`] when the key is not present.
    ///
    /// # Example
    ///
    /// ```
    /// use mateodb::MateoDB;
    ///
    /// let mut db = MateoDB::new();
    /// db.set("hello", "world");
    ///
    /// assert_eq!(db.get("hello").map(String::as_str), Some("world"));
    /// assert_eq!(db.get("missing"), None);
    /// ```
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&String> {
        self.store.get(key)
    }

    /// Removes a key from the database and returns its value, if any.
    ///
    /// # Example
    ///
    /// ```
    /// use mateodb::MateoDB;
    ///
    /// let mut db = MateoDB::new();
    /// db.set("temp", "value");
    ///
    /// assert_eq!(db.delete("temp"), Some("value".to_string()));
    /// assert_eq!(db.delete("temp"), None);
    /// ```
    pub fn delete(&mut self, key: &str) -> Option<String> {
        self.store.remove(key)
    }

    /// Returns the number of key-value pairs stored in the database.
    ///
    /// # Example
    ///
    /// ```
    /// use mateodb::MateoDB;
    ///
    /// let mut db = MateoDB::new();
    /// assert_eq!(db.len(), 0);
    ///
    /// db.set("a", "1");
    /// db.set("b", "2");
    /// assert_eq!(db.len(), 2);
    /// ```
    #[must_use]
    pub fn len(&self) -> usize {
        self.store.len()
    }

    /// Returns `true` if the database contains no entries.
    ///
    /// # Example
    ///
    /// ```
    /// use mateodb::MateoDB;
    ///
    /// let db = MateoDB::new();
    /// assert!(db.is_empty());
    /// ```
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::MateoDB;

    #[test]
    fn new_database_is_empty() {
        let db = MateoDB::new();
        assert_eq!(db.len(), 0);
        assert!(db.is_empty());
    }

    #[test]
    fn set_and_get_round_trip() {
        let mut db = MateoDB::new();
        db.set("key", "value");

        assert_eq!(db.get("key").map(String::as_str), Some("value"));
        assert_eq!(db.len(), 1);
        assert!(!db.is_empty());
    }

    #[test]
    fn set_overwrites_existing_key() {
        let mut db = MateoDB::new();
        db.set("key", "first");
        db.set("key", "second");

        assert_eq!(db.get("key").map(String::as_str), Some("second"));
        assert_eq!(db.len(), 1);
    }

    #[test]
    fn get_missing_key_returns_none() {
        let db = MateoDB::new();
        assert_eq!(db.get("missing"), None);
    }

    #[test]
    fn delete_removes_key_and_returns_value() {
        let mut db = MateoDB::new();
        db.set("key", "value");

        assert_eq!(db.delete("key"), Some("value".to_string()));
        assert_eq!(db.get("key"), None);
        assert_eq!(db.delete("key"), None);
        assert!(db.is_empty());
    }

    #[test]
    fn len_tracks_inserts_and_deletes() {
        let mut db = MateoDB::new();
        db.set("a", "1");
        db.set("b", "2");
        assert_eq!(db.len(), 2);

        db.delete("a");
        assert_eq!(db.len(), 1);
    }
}
