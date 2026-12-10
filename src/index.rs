//! In-memory secondary indexes used by the SQL query planner.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// Orderable representation of a JSON scalar.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum IndexKey {
    /// JSON null.
    Null,
    /// JSON boolean.
    Bool(bool),
    /// JSON number, ordered by its floating-point value.
    Number(OrderedF64),
    /// JSON string.
    String(String),
}

impl IndexKey {
    /// Converts a JSON value into an index key.
    ///
    /// Returns None for arrays and objects, which are not indexed.
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Null => Some(Self::Null),
            Value::Bool(inner) => Some(Self::Bool(*inner)),
            Value::Number(number) => number.as_f64().map(|inner| Self::Number(OrderedF64(inner))),
            Value::String(inner) => Some(Self::String(inner.clone())),
            _ => None,
        }
    }
}

/// Wrapper that gives f64 a total order so it can live in a B-tree.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrderedF64(pub f64);

impl Eq for OrderedF64 {}

impl PartialOrd for OrderedF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.partial_cmp(&other.0).unwrap_or(Ordering::Equal)
    }
}

/// A B-tree index mapping column values to the keys of matching rows.
#[derive(Debug, Default, Clone)]
pub struct SecondaryIndex {
    entries: BTreeMap<IndexKey, BTreeSet<String>>,
}

impl SecondaryIndex {
    /// Creates an empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a row to the index for the given column.
    pub fn insert(&mut self, row_key: String, row: &Value, column: &str) {
        if let Some(key) = row.get(column).and_then(IndexKey::from_value) {
            self.entries.entry(key).or_default().insert(row_key);
        }
    }

    /// Returns the row keys whose column equals value.
    #[must_use]
    pub fn exact(&self, value: &Value) -> Vec<String> {
        let Some(key) = IndexKey::from_value(value) else {
            return Vec::new();
        };
        self.entries
            .get(&key)
            .map(|keys| keys.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Returns the row keys whose column is lower than value.
    #[must_use]
    pub fn less_than(&self, value: &Value, inclusive: bool) -> Vec<String> {
        let Some(key) = IndexKey::from_value(value) else {
            return Vec::new();
        };
        let range = if inclusive {
            self.entries.range(..=key)
        } else {
            self.entries.range(..key)
        };
        range.flat_map(|(_, keys)| keys.iter().cloned()).collect()
    }

    /// Returns the row keys whose column is greater than value.
    #[must_use]
    pub fn greater_than(&self, value: &Value, inclusive: bool) -> Vec<String> {
        let Some(key) = IndexKey::from_value(value) else {
            return Vec::new();
        };
        let range = if inclusive {
            self.entries.range(key..)
        } else {
            self.entries
                .range((std::ops::Bound::Excluded(key), std::ops::Bound::Unbounded))
        };
        range.flat_map(|(_, keys)| keys.iter().cloned()).collect()
    }

    /// Number of indexed rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.values().map(BTreeSet::len).sum()
    }

    /// Returns true when no row is indexed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> SecondaryIndex {
        let mut index = SecondaryIndex::new();
        index.insert("a".into(), &json!({ "age": 17 }), "age");
        index.insert("b".into(), &json!({ "age": 20 }), "age");
        index.insert("c".into(), &json!({ "age": 36 }), "age");
        index.insert("d".into(), &json!({ "name": "no age" }), "age");
        index
    }

    #[test]
    fn exact_lookup() {
        let index = sample();
        assert_eq!(index.exact(&json!(20)), vec!["b"]);
        assert!(index.exact(&json!(99)).is_empty());
        assert_eq!(index.len(), 3);
    }

    #[test]
    fn range_lookups() {
        let index = sample();
        let mut less = index.less_than(&json!(20), false);
        less.sort();
        assert_eq!(less, vec!["a"]);
        let mut less_eq = index.less_than(&json!(20), true);
        less_eq.sort();
        assert_eq!(less_eq, vec!["a", "b"]);
        let mut greater = index.greater_than(&json!(20), false);
        greater.sort();
        assert_eq!(greater, vec!["c"]);
        let mut greater_eq = index.greater_than(&json!(20), true);
        greater_eq.sort();
        assert_eq!(greater_eq, vec!["b", "c"]);
    }

    #[test]
    fn non_scalar_values_are_not_indexed() {
        assert_eq!(IndexKey::from_value(&json!([1, 2])), None);
        assert_eq!(IndexKey::from_value(&json!({"a": 1})), None);
    }
}
