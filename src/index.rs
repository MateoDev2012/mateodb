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

/// Summary of an index, useful for the query planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexStats {
    /// Number of indexed rows.
    pub rows: usize,
    /// Number of distinct indexed values.
    pub distinct: usize,
}

/// A B-tree index mapping one or more column values to row keys.
#[derive(Debug, Default, Clone)]
pub struct SecondaryIndex {
    entries: BTreeMap<Vec<IndexKey>, BTreeSet<String>>,
}

impl SecondaryIndex {
    /// Creates an empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a row to the index for the given columns.
    ///
    /// Rows with a missing or non-scalar value in any column are skipped.
    pub fn insert(&mut self, row_key: String, row: &Value, columns: &[&str]) {
        if columns.is_empty() {
            return;
        }
        let key: Option<Vec<IndexKey>> = columns
            .iter()
            .map(|column| row.get(*column).and_then(IndexKey::from_value))
            .collect();
        if let Some(key) = key {
            self.entries.entry(key).or_default().insert(row_key);
        }
    }

    /// Returns the row keys matching every value exactly, in column order.
    #[must_use]
    pub fn exact(&self, values: &[Value]) -> Vec<String> {
        let key: Option<Vec<IndexKey>> = values.iter().map(IndexKey::from_value).collect();
        let Some(key) = key else {
            return Vec::new();
        };
        self.entries
            .get(&key)
            .map(|keys| keys.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Returns the row keys whose first column is lower than value.
    #[must_use]
    pub fn less_than(&self, value: &Value, inclusive: bool) -> Vec<String> {
        let Some(key) = IndexKey::from_value(value) else {
            return Vec::new();
        };
        let bound = vec![key];
        let range = if inclusive {
            self.entries.range(..=bound)
        } else {
            self.entries.range(..bound)
        };
        range.flat_map(|(_, keys)| keys.iter().cloned()).collect()
    }

    /// Returns the row keys whose first column is greater than value.
    #[must_use]
    pub fn greater_than(&self, value: &Value, inclusive: bool) -> Vec<String> {
        let Some(key) = IndexKey::from_value(value) else {
            return Vec::new();
        };
        let bound = vec![key];
        let range = if inclusive {
            self.entries.range(bound..)
        } else {
            self.entries
                .range((std::ops::Bound::Excluded(bound), std::ops::Bound::Unbounded))
        };
        range.flat_map(|(_, keys)| keys.iter().cloned()).collect()
    }

    /// Returns summary statistics for the planner.
    #[must_use]
    pub fn stats(&self) -> IndexStats {
        IndexStats {
            rows: self.len(),
            distinct: self.entries.len(),
        }
    }

    /// Returns true when two rows share the same indexed value (a UNIQUE
    /// constraint would be violated).
    #[must_use]
    pub fn has_duplicates(&self) -> bool {
        self.entries.values().any(|keys| keys.len() > 1)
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
        index.insert("a".into(), &json!({ "age": 17 }), &["age"]);
        index.insert("b".into(), &json!({ "age": 20 }), &["age"]);
        index.insert("c".into(), &json!({ "age": 36 }), &["age"]);
        index.insert("d".into(), &json!({ "name": "no age" }), &["age"]);
        index
    }

    #[test]
    fn exact_lookup() {
        let index = sample();
        assert_eq!(index.exact(&[json!(20)]), vec!["b"]);
        assert!(index.exact(&[json!(99)]).is_empty());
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
    fn composite_indexes() {
        let mut index = SecondaryIndex::new();
        index.insert(
            "a".into(),
            &json!({ "country": "ES", "age": 20 }),
            &["country", "age"],
        );
        index.insert(
            "b".into(),
            &json!({ "country": "ES", "age": 30 }),
            &["country", "age"],
        );
        assert_eq!(index.exact(&[json!("ES"), json!(20)]), vec!["a"]);
        assert_eq!(
            index.stats(),
            IndexStats {
                rows: 2,
                distinct: 2
            }
        );
    }

    #[test]
    fn duplicate_detection() {
        let mut index = SecondaryIndex::new();
        index.insert("a".into(), &json!({ "email": "x@y.z" }), &["email"]);
        assert!(!index.has_duplicates());
        index.insert("b".into(), &json!({ "email": "x@y.z" }), &["email"]);
        assert!(index.has_duplicates());
    }

    #[test]
    fn non_scalar_values_are_not_indexed() {
        assert_eq!(IndexKey::from_value(&json!([1, 2])), None);
        assert_eq!(IndexKey::from_value(&json!({"a": 1})), None);
    }
}
