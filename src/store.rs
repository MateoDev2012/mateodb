//! Durable storage engine backed by a write-ahead log and snapshots.
//!
//! Every mutation is appended to wal.log and fsynced before it is applied
//! in memory, so committed data survives crashes. [MateoDB::compact] folds
//! the log into snapshot.json and truncates the WAL.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Value};

use crate::buffer::PageId;
use crate::error::{MateoDBError, Result};
use crate::index::SecondaryIndex;
use crate::pager::PageStore;

const SNAPSHOT_FILE: &str = "snapshot.json";
const WAL_PREFIX: &str = "wal-";
const WAL_SUFFIX: &str = ".log";
const WAL_FILE: &str = "wal-000001.log";
const SNAPSHOT_MANIFEST: &str = "snapshot.meta";
/// Checkpoint deltas allowed before a full compaction rewrites the snapshot.
const MAX_CHECKPOINT_DELTAS: usize = 16;

/// Version of the on-disk snapshot format written by this build.
///
/// Version 1 was the unversioned JSON payload; version 2 adds an explicit
/// `format` field and persists secondary indexes alongside the collections;
/// version 3 adds incremental checkpoint deltas on top of a base snapshot.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 3;

/// Tunable storage settings.
#[derive(Debug, Clone, Copy)]
pub struct StorageOptions {
    /// Pages cached by the checkpoint page store.
    pub buffer_pool_pages: usize,
    /// WAL bytes after which a checkpoint runs automatically.
    pub checkpoint_bytes: u64,
    /// WAL segment size after which the log rotates.
    pub wal_segment_bytes: u64,
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self {
            buffer_pool_pages: 64,
            checkpoint_bytes: 8 * 1024 * 1024,
            wal_segment_bytes: 1024 * 1024,
        }
    }
}

/// Size of the durable state of a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StorageStats {
    /// Total bytes across all WAL segments.
    pub wal_bytes: u64,
    /// Size of the active snapshot file, if any.
    pub snapshot_bytes: u64,
}

/// Collection holding declared index metadata (name, table, columns, unique).
pub const INDEX_COLLECTION: &str = "_indexes";

/// A secondary index kept in memory and persisted with checkpoints.
#[derive(Debug, Clone)]
struct CachedIndex {
    columns: Vec<String>,
    index: SecondaryIndex,
}

/// A durable, JSON-document key-value store organised in collections.
///
/// Each collection behaves like a table of documents keyed by a string.
/// Values are arbitrary JSON values.
///
/// Transactions use snapshot isolation: reads see the state captured at
/// [MateoDB::begin] plus the transaction's own writes, and [MateoDB::commit]
/// fails with a conflict if another writer changed a touched key.
///
/// # Example
///
///     use mateodb::MateoDB;
///     use serde_json::json;
///
///     let mut db = MateoDB::in_memory();
///     db.set("users", "1", json!({"name": "Mateo"})).unwrap();
///     assert_eq!(db.get("users", "1"), Some(&json!({"name": "Mateo"})));
#[derive(Clone, Copy)]
struct SecretKey([u8; 32]);

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey(***)")
    }
}

/// One version of a key. `value` is None for a deletion tombstone.
#[derive(Debug, Clone)]
struct Version {
    seq: u64,
    value: Option<Value>,
}

#[derive(Debug, Default)]
pub struct MateoDB {
    path: Option<PathBuf>,
    collections: HashMap<String, HashMap<String, Vec<Version>>>,
    /// Sequence assigned to the latest committed change.
    commit_seq: u64,
    /// Last sequence that wrote each collection (Serializable validation).
    last_write_seq: HashMap<String, u64>,
    wal: Option<File>,
    wal_path: Option<PathBuf>,
    transaction: Option<ActiveTransaction>,
    indexes: HashMap<(String, String), CachedIndex>,
    options: StorageOptions,
    key: Option<SecretKey>,
}

/// Isolation level used by a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationLevel {
    /// Reads see the latest committed state plus the transaction's writes.
    ReadCommitted,
    /// Reads see the version visible at begin (repeatable read) and the
    /// commit fails on write-write conflicts.
    #[default]
    Snapshot,
    /// Like Snapshot, and the commit also fails when any collection the
    /// transaction read was modified by another committed transaction
    /// (optimistic serializable isolation).
    Serializable,
}

#[derive(Debug, Default)]
struct ActiveTransaction {
    /// Commit sequence visible to the transaction (Snapshot isolation).
    start_seq: u64,
    writes: HashMap<String, HashMap<String, Option<Value>>>,
    records: Vec<Value>,
    savepoints: Vec<Savepoint>,
    level: IsolationLevel,
    /// Collections read by the transaction (Serializable isolation).
    reads: Mutex<HashSet<String>>,
}

#[derive(Debug)]
struct Savepoint {
    name: String,
    writes: HashMap<String, HashMap<String, Option<Value>>>,
    records_len: usize,
}

impl MateoDB {
    /// Creates a store that lives only in memory (nothing is persisted).
    #[must_use]
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Opens (or creates) a durable store in the directory path.
    ///
    /// The snapshot is loaded first and then every record in the
    /// write-ahead log is replayed on top of it.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError] when the directory cannot be created, a file
    /// cannot be read, or the WAL contains a corrupted record.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(path, StorageOptions::default())
    }

    /// Opens (or creates) a durable store with explicit storage settings.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError] when the directory cannot be created, a file
    /// cannot be read, the snapshot format is newer than this build, or the
    /// WAL contains a corrupted record.
    pub fn open_with_options(path: impl AsRef<Path>, options: StorageOptions) -> Result<Self> {
        Self::open_inner(path, None, options)
    }

    /// Opens a store, using the MATEODB_KEY environment variable when set.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError] when the key is malformed or the store fails to
    /// open.
    pub fn open_from_env(path: impl AsRef<Path>) -> Result<Self> {
        match std::env::var("MATEODB_KEY") {
            Ok(value) => {
                let key = key_from_hex(&value).ok_or_else(|| {
                    MateoDBError::Crypto("MATEODB_KEY must be 64 hex characters".to_string())
                })?;
                Self::open_with_key(path, key)
            }
            Err(_) => Self::open(path),
        }
    }

    /// Opens (or creates) a durable store encrypted at rest with a 32-byte key.
    ///
    /// Snapshots are compressed and encrypted, and every WAL record is sealed
    /// with ChaCha20-Poly1305.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError] when the key is wrong or a file is corrupted.
    pub fn open_with_key(path: impl AsRef<Path>, key: [u8; 32]) -> Result<Self> {
        Self::open_inner(path, Some(SecretKey(key)), StorageOptions::default())
    }

    fn open_inner(
        path: impl AsRef<Path>,
        key: Option<SecretKey>,
        options: StorageOptions,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        fs::create_dir_all(&path)?;
        remove_stale_temporaries(&path);

        let (collections, indexes, delta_records) = match read_manifest(&path)? {
            Some(manifest) => {
                let mut pages =
                    PageStore::open(path.join(&manifest.file), options.buffer_pool_pages)?;
                let raw = pages.read_blob(manifest.head)?;
                let payload = decode_snapshot(key, &raw)?;
                let (collections, indexes) = if payload.iter().all(u8::is_ascii_whitespace) {
                    (HashMap::new(), HashMap::new())
                } else {
                    let value: Value = serde_json::from_slice(&payload)?;
                    parse_snapshot(value)?
                };
                let mut records = Vec::new();
                for head in &manifest.deltas {
                    let raw = pages.read_blob(*head)?;
                    let payload = decode_snapshot(key, &raw)?;
                    if payload.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    let value: Value = serde_json::from_slice(&payload)?;
                    records.extend(parse_delta(value)?);
                }
                (collections, indexes, records)
            }
            None => {
                let snapshot_path = path.join(SNAPSHOT_FILE);
                if snapshot_path.exists() {
                    let raw = fs::read(&snapshot_path)?;
                    let payload = decode_snapshot(key, &raw)?;
                    if payload.iter().all(u8::is_ascii_whitespace) {
                        (HashMap::new(), HashMap::new(), Vec::new())
                    } else {
                        let value: Value = serde_json::from_slice(&payload)?;
                        let (collections, indexes) = parse_snapshot(value)?;
                        (collections, indexes, Vec::new())
                    }
                } else {
                    (HashMap::new(), HashMap::new(), Vec::new())
                }
            }
        };

        let mut segments = wal_segments(&path)?;
        if segments.is_empty() {
            segments.push(path.join(WAL_FILE));
        }
        let wal_path = segments
            .last()
            .cloned()
            .expect("there is at least one WAL segment");
        let wal = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&wal_path)?;

        let mut db = Self {
            path: Some(path),
            collections: versioned(collections),
            commit_seq: 0,
            last_write_seq: HashMap::new(),
            wal: Some(wal),
            wal_path: Some(wal_path),
            transaction: None,
            indexes,
            options,
            key,
        };
        for record in delta_records {
            db.apply_record(&record);
        }
        db.replay(&segments)?;
        Ok(db)
    }

    /// Returns the value stored at collection/key, if any.
    ///
    /// Inside a transaction this reads from the transaction snapshot plus its
    /// own writes.
    #[must_use]
    pub fn get(&self, collection: &str, key: &str) -> Option<&Value> {
        self.note_read(collection);
        if let Some(transaction) = &self.transaction {
            if let Some(entry) = transaction
                .writes
                .get(collection)
                .and_then(|entries| entries.get(key))
            {
                return entry.as_ref();
            }
        }
        self.value_at(collection, key, self.read_seq())
    }

    /// Sequence visible to the current reader: the transaction start for
    /// Snapshot isolation, the latest commit otherwise.
    fn read_seq(&self) -> u64 {
        match &self.transaction {
            Some(transaction)
                if matches!(
                    transaction.level,
                    IsolationLevel::Snapshot | IsolationLevel::Serializable
                ) =>
            {
                transaction.start_seq
            }
            _ => self.commit_seq,
        }
    }

    /// Records that the transaction read a collection (Serializable only).
    fn note_read(&self, collection: &str) {
        if let Some(transaction) = &self.transaction {
            if transaction.level == IsolationLevel::Serializable {
                let mut reads = transaction
                    .reads
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                reads.insert(collection.to_string());
            }
        }
    }

    fn record_write(&mut self, collection: &str, seq: u64) {
        self.last_write_seq.insert(collection.to_string(), seq);
    }

    fn next_seq(&mut self) -> u64 {
        self.commit_seq = self.commit_seq.saturating_add(1);
        self.commit_seq
    }

    fn value_at(&self, collection: &str, key: &str, seq: u64) -> Option<&Value> {
        self.collections
            .get(collection)
            .and_then(|entries| entries.get(key))
            .and_then(|versions| visible_version(versions, seq))
            .and_then(|version| version.value.as_ref())
    }

    fn push_version(&mut self, collection: &str, key: &str, value: Option<Value>, seq: u64) {
        let prune = self.transaction.is_none();
        let versions = self
            .collections
            .entry(collection.to_string())
            .or_default()
            .entry(key.to_string())
            .or_default();
        versions.push(Version { seq, value });
        if prune {
            // No reader can be older than the latest commit: keep only it.
            let last = versions.len() - 1;
            versions.drain(..last);
        }
    }

    /// Inserts or replaces a value.
    ///
    /// Outside a transaction the change is durably appended to the WAL. Inside
    /// a transaction it is buffered until [MateoDB::commit].
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError] if the record cannot be written or synced.
    pub fn set(&mut self, collection: &str, key: &str, value: Value) -> Result<()> {
        let record = json!({
            "op": "set",
            "collection": collection,
            "key": key,
            "value": value,
        });
        if let Some(transaction) = self.transaction.as_mut() {
            transaction
                .writes
                .entry(collection.to_string())
                .or_default()
                .insert(key.to_string(), Some(value));
            transaction.records.push(record);
            return Ok(());
        }
        let previous = self.value_at(collection, key, self.commit_seq).cloned();
        self.append(&record)?;
        let seq = self.next_seq();
        self.record_write(collection, seq);
        self.push_version(collection, key, Some(value.clone()), seq);
        self.update_indexes(collection, key, previous.as_ref(), Some(&value));
        self.maybe_checkpoint()?;
        Ok(())
    }

    /// Removes a key, returning true when it existed.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError] if the deletion cannot be written to the WAL.
    pub fn delete(&mut self, collection: &str, key: &str) -> Result<bool> {
        let previous = self.get(collection, key).cloned();
        let Some(previous) = previous else {
            return Ok(false);
        };
        let record = json!({
            "op": "delete",
            "collection": collection,
            "key": key,
        });
        if let Some(transaction) = self.transaction.as_mut() {
            transaction
                .writes
                .entry(collection.to_string())
                .or_default()
                .insert(key.to_string(), None);
            transaction.records.push(record);
            return Ok(true);
        }
        self.append(&record)?;
        let seq = self.next_seq();
        self.record_write(collection, seq);
        self.push_version(collection, key, None, seq);
        self.update_indexes(collection, key, Some(&previous), None);
        self.maybe_checkpoint()?;
        Ok(true)
    }

    /// Starts a snapshot-isolation transaction.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError::TransactionAlreadyActive] if one is already open.
    pub fn begin(&mut self) -> Result<()> {
        self.begin_with(IsolationLevel::default())
    }

    /// Starts a transaction with an explicit isolation level.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError::TransactionAlreadyActive] if one is already open.
    pub fn begin_with(&mut self, level: IsolationLevel) -> Result<()> {
        if self.transaction.is_some() {
            return Err(MateoDBError::TransactionAlreadyActive);
        }
        let start_seq = match level {
            IsolationLevel::Snapshot | IsolationLevel::Serializable => self.commit_seq,
            IsolationLevel::ReadCommitted => 0,
        };
        self.transaction = Some(ActiveTransaction {
            start_seq,
            level,
            ..ActiveTransaction::default()
        });
        Ok(())
    }

    /// Applies the buffered changes atomically and closes the transaction.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError::NoActiveTransaction] when no transaction is open,
    /// [MateoDBError::Conflict] if a touched key changed since the snapshot, or
    /// an I/O error if the WAL cannot be written.
    pub fn commit(&mut self) -> Result<()> {
        let Some(transaction) = self.transaction.as_ref() else {
            return Err(MateoDBError::NoActiveTransaction);
        };

        if matches!(
            transaction.level,
            IsolationLevel::Snapshot | IsolationLevel::Serializable
        ) {
            for (collection, entries) in &transaction.writes {
                for key in entries.keys() {
                    let current = self.value_at(collection, key, self.commit_seq);
                    let expected = self.value_at(collection, key, transaction.start_seq);
                    if current != expected {
                        return Err(MateoDBError::Conflict {
                            collection: collection.clone(),
                            key: key.clone(),
                        });
                    }
                }
            }
        }
        if transaction.level == IsolationLevel::Serializable {
            let reads = transaction
                .reads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for collection in reads.iter() {
                if self
                    .last_write_seq
                    .get(collection)
                    .is_some_and(|seq| *seq > transaction.start_seq)
                {
                    return Err(MateoDBError::SerializationConflict(collection.clone()));
                }
            }
        }

        let transaction = self.transaction.take().expect("transaction checked above");

        if let Some(wal) = self.wal.as_mut() {
            let mut payload = serde_json::to_vec(&json!({ "op": "tx_begin" }))?;
            payload.push(b'\n');
            for record in &transaction.records {
                payload.extend_from_slice(&serde_json::to_vec(record)?);
                payload.push(b'\n');
            }
            payload.extend_from_slice(&serde_json::to_vec(&json!({ "op": "tx_commit" }))?);
            payload.push(b'\n');
            wal.write_all(&payload)?;
            wal.sync_data()?;
        }

        let seq = self.commit_seq.saturating_add(1);
        for (collection, entries) in transaction.writes {
            self.record_write(&collection, seq);
            for (key, value) in entries {
                let previous = self.value_at(&collection, &key, self.commit_seq).cloned();
                match value {
                    Some(value) => {
                        self.push_version(&collection, &key, Some(value.clone()), seq);
                        self.update_indexes(&collection, &key, previous.as_ref(), Some(&value));
                    }
                    None => {
                        self.push_version(&collection, &key, None, seq);
                        self.update_indexes(&collection, &key, previous.as_ref(), None);
                    }
                }
            }
        }
        self.commit_seq = seq;
        self.vacuum_versions();
        self.maybe_checkpoint()?;
        Ok(())
    }

    /// Discards every change made since [MateoDB::begin].
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError::NoActiveTransaction] when no transaction is open.
    pub fn rollback(&mut self) -> Result<()> {
        if self.transaction.take().is_none() {
            return Err(MateoDBError::NoActiveTransaction);
        }
        self.vacuum_versions();
        Ok(())
    }

    /// Returns true while a transaction is open.
    #[must_use]
    pub fn in_transaction(&self) -> bool {
        self.transaction.is_some()
    }

    /// Marks a savepoint inside the current transaction.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError::NoActiveTransaction] when no transaction is open.
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        let Some(transaction) = self.transaction.as_mut() else {
            return Err(MateoDBError::NoActiveTransaction);
        };
        transaction.savepoints.push(Savepoint {
            name: name.to_string(),
            writes: transaction.writes.clone(),
            records_len: transaction.records.len(),
        });
        Ok(())
    }

    /// Discards changes made after the named savepoint, keeping the savepoint.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError::NoActiveTransaction] when no transaction is open,
    /// or [MateoDBError::SavepointNotFound] if the name does not exist.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        let Some(transaction) = self.transaction.as_mut() else {
            return Err(MateoDBError::NoActiveTransaction);
        };
        let Some(index) = transaction
            .savepoints
            .iter()
            .rposition(|savepoint| savepoint.name == name)
        else {
            return Err(MateoDBError::SavepointNotFound(name.to_string()));
        };
        let savepoint = &transaction.savepoints[index];
        transaction.writes = savepoint.writes.clone();
        transaction.records.truncate(savepoint.records_len);
        transaction.savepoints.truncate(index + 1);
        Ok(())
    }

    /// Forgets the named savepoint and any created after it.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError::NoActiveTransaction] when no transaction is open,
    /// or [MateoDBError::SavepointNotFound] if the name does not exist.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        let Some(transaction) = self.transaction.as_mut() else {
            return Err(MateoDBError::NoActiveTransaction);
        };
        let Some(index) = transaction
            .savepoints
            .iter()
            .rposition(|savepoint| savepoint.name == name)
        else {
            return Err(MateoDBError::SavepointNotFound(name.to_string()));
        };
        transaction.savepoints.truncate(index);
        Ok(())
    }

    /// Entries of a collection visible to the current reader, without the
    /// transaction's own buffered writes.
    fn visible_base(&self, collection: &str) -> Vec<(&str, &Value)> {
        self.note_read(collection);
        let seq = self.read_seq();
        self.collections
            .get(collection)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|(key, versions)| {
                        visible_version(versions, seq)
                            .and_then(|version| version.value.as_ref())
                            .map(|value| (key.as_str(), value))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Drops versions that no reader can need anymore (VACUUM).
    ///
    /// The sequence visible to the oldest reader is kept, together with every
    /// newer version; older history is discarded. Without an active Snapshot
    /// transaction only the latest version of each key survives.
    fn vacuum_versions(&mut self) {
        let oldest = match &self.transaction {
            Some(transaction) if transaction.level == IsolationLevel::Snapshot => {
                transaction.start_seq
            }
            _ => self.commit_seq,
        };
        for entries in self.collections.values_mut() {
            entries.retain(|_, versions| {
                if let Some(index) = versions.iter().rposition(|version| version.seq <= oldest) {
                    versions.drain(..index);
                }
                while versions.len() > 1 && versions[0].value.is_none() {
                    versions.remove(0);
                }
                versions
                    .last()
                    .is_some_and(|version| version.value.is_some())
            });
        }
        self.collections.retain(|_, entries| !entries.is_empty());
    }

    /// Latest committed value of every key, as stored in snapshots.
    fn latest_collections(&self) -> Collections {
        self.collections
            .iter()
            .filter_map(|(collection, entries)| {
                let entries: HashMap<String, Value> = entries
                    .iter()
                    .filter_map(|(key, versions)| {
                        versions
                            .last()
                            .and_then(|version| version.value.clone())
                            .map(|value| (key.clone(), value))
                    })
                    .collect();
                (!entries.is_empty()).then(|| (collection.clone(), entries))
            })
            .collect()
    }

    /// Returns the sorted keys of a collection, including transaction writes.
    #[must_use]
    pub fn keys(&self, collection: &str) -> Vec<String> {
        let mut merged: HashSet<String> = self
            .visible_base(collection)
            .into_iter()
            .map(|(key, _)| key.to_string())
            .collect();
        if let Some(writes) = self
            .transaction
            .as_ref()
            .and_then(|transaction| transaction.writes.get(collection))
        {
            for (key, value) in writes {
                if value.is_some() {
                    merged.insert(key.clone());
                } else {
                    merged.remove(key);
                }
            }
        }
        let mut keys: Vec<String> = merged.into_iter().collect();
        keys.sort();
        keys
    }

    /// Returns the sorted entries of a collection, including transaction writes.
    #[must_use]
    pub fn entries(&self, collection: &str) -> Vec<(&str, &Value)> {
        let mut merged: HashMap<&str, &Value> = self.visible_base(collection).into_iter().collect();
        if let Some(writes) = self
            .transaction
            .as_ref()
            .and_then(|transaction| transaction.writes.get(collection))
        {
            for (key, value) in writes {
                match value {
                    Some(value) => {
                        merged.insert(key.as_str(), value);
                    }
                    None => {
                        merged.remove(key.as_str());
                    }
                }
            }
        }
        let mut entries: Vec<(&str, &Value)> = merged.into_iter().collect();
        entries.sort_by_key(|(key, _)| *key);
        entries
    }

    /// Returns the number of documents in a collection.
    #[must_use]
    pub fn len(&self, collection: &str) -> usize {
        let mut visible: HashSet<&str> = self
            .visible_base(collection)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        if let Some(writes) = self
            .transaction
            .as_ref()
            .and_then(|transaction| transaction.writes.get(collection))
        {
            for (key, value) in writes {
                if value.is_some() {
                    visible.insert(key.as_str());
                } else {
                    visible.remove(key.as_str());
                }
            }
        }
        visible.len()
    }

    /// Returns true when a collection has no documents.
    #[must_use]
    pub fn is_empty(&self, collection: &str) -> bool {
        self.len(collection) == 0
    }

    /// Returns the sorted names of every non-empty collection.
    #[must_use]
    pub fn collections(&self) -> Vec<String> {
        let mut merged: HashSet<String> = self
            .collections
            .keys()
            .filter(|collection| !self.visible_base(collection).is_empty())
            .cloned()
            .collect();
        if let Some(transaction) = &self.transaction {
            for collection in transaction.writes.keys() {
                if self.len(collection) > 0 {
                    merged.insert(collection.clone());
                } else {
                    merged.remove(collection);
                }
            }
        }
        let mut names: Vec<String> = merged.into_iter().collect();
        names.sort();
        names
    }

    /// Returns the total number of documents across all collections.
    #[must_use]
    pub fn total_len(&self) -> usize {
        self.collections()
            .iter()
            .map(|collection| self.len(collection))
            .sum()
    }

    /// Forces pending WAL data to disk.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError] if the file cannot be flushed or synced.
    pub fn flush(&mut self) -> Result<()> {
        if let Some(wal) = self.wal.as_mut() {
            wal.flush()?;
            wal.sync_data()?;
        }
        Ok(())
    }

    /// Returns the size of the durable state (WAL segments and snapshot).
    ///
    /// In-memory stores report zeros.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError] if the directory cannot be read.
    pub fn storage_stats(&self) -> Result<StorageStats> {
        let Some(path) = &self.path else {
            return Ok(StorageStats::default());
        };
        let wal_bytes = wal_segments(path)?
            .iter()
            .map(|segment| fs::metadata(segment).map_or(0, |meta| meta.len()))
            .sum();
        let snapshot_bytes = match read_manifest(path)? {
            Some(manifest) => fs::metadata(path.join(&manifest.file)).map_or(0, |meta| meta.len()),
            None => fs::metadata(path.join(SNAPSHOT_FILE)).map_or(0, |meta| meta.len()),
        };
        Ok(StorageStats {
            wal_bytes,
            snapshot_bytes,
        })
    }

    /// Writes a snapshot of the current state and truncates the WAL.
    ///
    /// Useful to keep startup fast once the log has grown large.
    ///
    /// # Errors
    ///
    /// Returns [MateoDBError] if a transaction is open, or if the snapshot
    /// cannot be written or the WAL cannot be reopened.
    pub fn compact(&mut self) -> Result<()> {
        if self.transaction.is_some() {
            return Err(MateoDBError::TransactionOpen);
        }
        let Some(path) = self.path.clone() else {
            return Ok(());
        };

        self.vacuum_versions();
        let previous = read_manifest(&path)?;
        let seq = previous
            .as_ref()
            .map_or(1, |manifest| manifest.seq.saturating_add(1));
        let file_name = format!("snapshot-{seq}.pages");
        let tmp_path = path.join(format!("{file_name}.tmp"));

        let payload = encode_snapshot(
            self.key,
            &json!({
                "format": SNAPSHOT_FORMAT_VERSION,
                "collections": self.latest_collections(),
                "indexes": indexes_to_value(&self.indexes),
            }),
        )?;
        let head = {
            let mut pages = PageStore::open(&tmp_path, self.options.buffer_pool_pages)?;
            let head = pages.write_blob(&payload)?;
            pages.flush()?;
            head
        };
        fs::rename(&tmp_path, path.join(&file_name))?;

        write_manifest(
            &path,
            &SnapshotManifest {
                head,
                deltas: Vec::new(),
                file: file_name.clone(),
                seq,
            },
        )?;

        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("snapshot-")
                && name.ends_with(".pages")
                && name.as_ref() != file_name.as_str()
            {
                let _ = fs::remove_file(entry.path());
            }
        }

        self.truncate_wal(&path)?;
        Ok(())
    }

    /// Folds the WAL into a checkpoint delta instead of rewriting the whole
    /// snapshot.
    ///
    /// The delta records are appended to the active snapshot file and the
    /// manifest lists them after the base snapshot. Replaying a delta twice is
    /// harmless because every mutation is an idempotent set or delete, which
    /// keeps the sequence crash safe: manifest first, WAL truncation after.
    fn checkpoint_incremental(&mut self) -> Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        let Some(mut manifest) = read_manifest(&path)? else {
            return self.compact();
        };
        let records = wal_records(&wal_segments(&path)?, self.key)?;
        if records.is_empty() {
            return Ok(());
        }
        let payload = encode_snapshot(
            self.key,
            &json!({ "format": SNAPSHOT_FORMAT_VERSION, "records": records }),
        )?;
        let head = {
            let mut pages =
                PageStore::open(path.join(&manifest.file), self.options.buffer_pool_pages)?;
            let head = pages.write_blob(&payload)?;
            pages.flush()?;
            head
        };
        manifest.deltas.push(head);
        write_manifest(&path, &manifest)?;
        self.truncate_wal(&path)?;
        Ok(())
    }

    fn truncate_wal(&mut self, path: &Path) -> Result<()> {
        self.wal = None;
        for segment in wal_segments(path)? {
            fs::remove_file(segment)?;
        }
        let wal_path = path.join(WAL_FILE);
        let wal = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&wal_path)?;
        self.wal = Some(wal);
        self.wal_path = Some(wal_path);
        Ok(())
    }

    /// Returns a cached secondary index for a collection column, building it
    /// on first use.
    ///
    /// When a declared index starts with this column, its full column list is
    /// used so composite lookups share the same cache entry.
    pub fn ensure_index(&mut self, collection: &str, column: &str) -> &SecondaryIndex {
        let cache_key = (collection.to_string(), column.to_string());
        if !self.indexes.contains_key(&cache_key) {
            let columns = self.declared_index_columns(collection, column);
            let mut index = SecondaryIndex::new();
            if let Some(rows) = self.collections.get(collection) {
                let refs: Vec<&str> = columns.iter().map(String::as_str).collect();
                for (key, versions) in rows {
                    if let Some(row) = versions.last().and_then(|version| version.value.as_ref()) {
                        index.insert(key.clone(), row, &refs);
                    }
                }
            }
            self.indexes
                .insert(cache_key.clone(), CachedIndex { columns, index });
        }
        &self
            .indexes
            .get(&cache_key)
            .expect("index was inserted above")
            .index
    }

    fn declared_index_columns(&self, collection: &str, column: &str) -> Vec<String> {
        self.entries(INDEX_COLLECTION)
            .into_iter()
            .filter(|(_, value)| value.get("table").and_then(Value::as_str) == Some(collection))
            .filter_map(|(_, value)| {
                let columns: Vec<String> = value
                    .get("columns")?
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                (columns.first().map(String::as_str) == Some(column)).then_some(columns)
            })
            .next()
            .unwrap_or_else(|| vec![column.to_string()])
    }

    fn maybe_checkpoint(&mut self) -> Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        let size: u64 = wal_segments(&path)?
            .iter()
            .map(|segment| fs::metadata(segment).map_or(0, |meta| meta.len()))
            .sum();
        if size < self.options.checkpoint_bytes {
            return Ok(());
        }
        let can_extend = read_manifest(&path)?
            .is_some_and(|manifest| manifest.deltas.len() < MAX_CHECKPOINT_DELTAS);
        if can_extend {
            self.checkpoint_incremental()
        } else {
            self.compact()
        }
    }

    /// Applies a row change to every cached index of the collection.
    ///
    /// Index metadata changes clear the cache instead: the affected trees are
    /// rebuilt lazily from the stored rows on their next use.
    fn update_indexes(
        &mut self,
        collection: &str,
        key: &str,
        previous: Option<&Value>,
        current: Option<&Value>,
    ) {
        if collection == INDEX_COLLECTION {
            self.indexes.clear();
            return;
        }
        for ((cached_collection, _), cached) in &mut self.indexes {
            if cached_collection != collection {
                continue;
            }
            let CachedIndex { columns, index } = cached;
            let refs: Vec<&str> = columns.iter().map(String::as_str).collect();
            if let Some(previous) = previous {
                index.remove(key, previous, &refs);
            }
            if let Some(current) = current {
                index.insert(key.to_string(), current, &refs);
            }
        }
    }

    fn append(&mut self, record: &Value) -> Result<()> {
        let plaintext = serde_json::to_vec(record)?;
        let mut line = match self.key {
            Some(key) => serde_json::to_vec(&json!({ "enc": encrypt_bytes(key, &plaintext)? }))?,
            None => plaintext,
        };
        line.push(b'\n');
        if let Some(wal) = self.wal.as_mut() {
            wal.write_all(&line)?;
            wal.sync_data()?;
        }
        self.maybe_rotate()?;
        Ok(())
    }

    fn maybe_rotate(&mut self) -> Result<()> {
        let Some(wal_path) = &self.wal_path else {
            return Ok(());
        };
        let size = fs::metadata(wal_path).map_or(0, |meta| meta.len());
        if size < self.options.wal_segment_bytes {
            return Ok(());
        }
        let next = next_segment_path(wal_path);
        let wal = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&next)?;
        self.wal = Some(wal);
        self.wal_path = Some(next);
        Ok(())
    }

    fn replay(&mut self, segments: &[PathBuf]) -> Result<()> {
        for record in wal_records(segments, self.key)? {
            self.apply_record(&record);
        }
        Ok(())
    }

    fn apply_record(&mut self, record: &Value) {
        let Some(op) = record.get("op").and_then(Value::as_str) else {
            return;
        };
        let (Some(collection), Some(key)) = (
            record.get("collection").and_then(Value::as_str),
            record.get("key").and_then(Value::as_str),
        ) else {
            return;
        };
        match op {
            "set" => {
                if let Some(value) = record.get("value") {
                    let previous = self.value_at(collection, key, self.commit_seq).cloned();
                    let seq = self.next_seq();
                    self.record_write(collection, seq);
                    self.push_version(collection, key, Some(value.clone()), seq);
                    self.update_indexes(collection, key, previous.as_ref(), Some(value));
                }
            }
            "delete" => {
                let previous = self.value_at(collection, key, self.commit_seq).cloned();
                let seq = self.next_seq();
                self.record_write(collection, seq);
                self.push_version(collection, key, None, seq);
                self.update_indexes(collection, key, previous.as_ref(), None);
            }
            _ => {}
        }
    }
}

fn wal_segments(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut segments: Vec<PathBuf> = fs::read_dir(directory)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(WAL_PREFIX) && name.ends_with(WAL_SUFFIX))
        })
        .collect();
    segments.sort();
    Ok(segments)
}

/// Reads every WAL segment and returns the mutations that a replay would
/// apply, in order: committed transactions are flattened and an unterminated
/// transaction at the end of the log is discarded.
fn wal_records(segments: &[PathBuf], key: Option<SecretKey>) -> Result<Vec<Value>> {
    let mut applied = Vec::new();
    // Records between tx_begin and tx_commit are applied atomically.
    let mut pending: Option<Vec<Value>> = None;
    for segment in segments {
        let wal_path = segment.clone();
        let contents = fs::read_to_string(&wal_path)?;
        for (index, raw) in contents.split_inclusive('\n').enumerate() {
            let Some(line) = raw.strip_suffix('\n') else {
                // A crash can leave a partial trailing record: ignore it.
                break;
            };
            if line.trim().is_empty() {
                continue;
            }
            let parsed: Value =
                serde_json::from_str(line).map_err(|err| MateoDBError::Corrupt {
                    path: wal_path.clone(),
                    line: index + 1,
                    message: err.to_string(),
                })?;
            let record: Value = match parsed.get("enc").and_then(Value::as_str) {
                Some(sealed) => {
                    let plaintext =
                        decrypt_bytes(key, sealed).map_err(|err| MateoDBError::Corrupt {
                            path: wal_path.clone(),
                            line: index + 1,
                            message: err.to_string(),
                        })?;
                    serde_json::from_slice(&plaintext)?
                }
                None => parsed,
            };
            match record.get("op").and_then(Value::as_str) {
                Some("tx_begin") => pending = Some(Vec::new()),
                Some("tx_commit") => {
                    if let Some(records) = pending.take() {
                        applied.extend(records);
                    }
                }
                _ => match pending.as_mut() {
                    Some(records) => records.push(record),
                    None => applied.push(record),
                },
            }
        }
    }
    Ok(applied)
}

fn next_segment_path(current: &Path) -> PathBuf {
    let number = current
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(WAL_PREFIX))
        .and_then(|name| name.strip_suffix(WAL_SUFFIX))
        .and_then(|number| number.parse::<u64>().ok())
        .unwrap_or(1);
    let next = number.saturating_add(1);
    current.with_file_name(format!("{WAL_PREFIX}{next:06}{WAL_SUFFIX}"))
}

#[derive(Debug, Clone)]
struct SnapshotManifest {
    head: PageId,
    /// Checkpoint deltas applied on top of the base snapshot, in order.
    deltas: Vec<PageId>,
    file: String,
    seq: u64,
}

fn read_manifest(path: &Path) -> Result<Option<SnapshotManifest>> {
    let manifest_path = path.join(SNAPSHOT_MANIFEST);
    if !manifest_path.exists() {
        return Ok(None);
    }
    let raw = fs::read(&manifest_path)?;
    let value: Value = serde_json::from_slice(&raw)?;
    let head = value
        .get("head")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("snapshot manifest has no head"))?;
    let file = value
        .get("file")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("snapshot manifest has no file"))?;
    if Path::new(file).file_name().and_then(|name| name.to_str()) != Some(file) {
        return Err(invalid_data("snapshot manifest has an invalid file name"));
    }
    let seq = value.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let format = value.get("format").and_then(Value::as_u64).unwrap_or(1);
    if format > u64::from(SNAPSHOT_FORMAT_VERSION) {
        return Err(MateoDBError::Format(format!(
            "snapshot format {format} is newer than the supported format {SNAPSHOT_FORMAT_VERSION}"
        )));
    }
    let deltas = value
        .get("deltas")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_u64).map(PageId).collect())
        .unwrap_or_default();
    Ok(Some(SnapshotManifest {
        head: PageId(head),
        deltas,
        file: file.to_string(),
        seq,
    }))
}

/// Removes temporary files left behind by an interrupted checkpoint.
///
/// The manifest never references them: it is only renamed into place once
/// its target file is complete.
fn remove_stale_temporaries(path: &Path) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let stale = name == format!("{SNAPSHOT_MANIFEST}.tmp")
            || (name.starts_with("snapshot-") && name.ends_with(".pages.tmp"));
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn write_manifest(path: &Path, manifest: &SnapshotManifest) -> Result<()> {
    let manifest_path = path.join(SNAPSHOT_MANIFEST);
    let manifest_tmp = path.join(format!("{SNAPSHOT_MANIFEST}.tmp"));
    fs::write(
        &manifest_tmp,
        serde_json::to_vec(&json!({
            "file": manifest.file,
            "head": manifest.head.0,
            "seq": manifest.seq,
            "format": SNAPSHOT_FORMAT_VERSION,
            "deltas": manifest.deltas.iter().map(|id| id.0).collect::<Vec<_>>(),
        }))?,
    )?;
    fs::rename(&manifest_tmp, &manifest_path)?;
    Ok(())
}

fn invalid_data(message: &str) -> MateoDBError {
    MateoDBError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message.to_string(),
    ))
}

fn encode_snapshot(key: Option<SecretKey>, snapshot: &Value) -> Result<Vec<u8>> {
    Ok(match key {
        Some(key) => {
            let compressed = compress(&serde_json::to_vec(snapshot)?)?;
            let mut out = b"MDB1".to_vec();
            out.extend_from_slice(encrypt_bytes(key, &compressed)?.as_bytes());
            out
        }
        None => serde_json::to_vec(snapshot)?,
    })
}

fn decode_snapshot(key: Option<SecretKey>, raw: &[u8]) -> Result<Vec<u8>> {
    if raw.starts_with(b"MDB1") {
        let hex = String::from_utf8_lossy(&raw[4..]);
        let decrypted = decrypt_bytes(key, hex.trim())?;
        decompress(&decrypted)
    } else {
        Ok(raw.to_vec())
    }
}

/// Parses a 64-character hex string into a 32-byte encryption key.
#[must_use]
pub fn key_from_hex(value: &str) -> Option<[u8; 32]> {
    let bytes = from_hex(value)?;
    bytes.try_into().ok()
}

fn encrypt_bytes(key: SecretKey, plaintext: &[u8]) -> Result<String> {
    let cipher = ChaCha20Poly1305::new_from_slice(&key.0)
        .map_err(|_| MateoDBError::Crypto("invalid key".to_string()))?;
    let mut nonce_bytes = [0u8; 12];
    getrandom::getrandom(&mut nonce_bytes).map_err(|err| MateoDBError::Crypto(err.to_string()))?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let sealed = cipher
        .encrypt(nonce, plaintext)
        .map_err(|_| MateoDBError::Crypto("encryption failed".to_string()))?;
    let mut payload = nonce_bytes.to_vec();
    payload.extend_from_slice(&sealed);
    Ok(to_hex(&payload))
}

fn decrypt_bytes(key: Option<SecretKey>, hex: &str) -> Result<Vec<u8>> {
    let Some(key) = key else {
        return Err(MateoDBError::Crypto(
            "encrypted data found but no key was provided".to_string(),
        ));
    };
    let payload =
        from_hex(hex).ok_or_else(|| MateoDBError::Crypto("invalid hex payload".to_string()))?;
    if payload.len() < 12 {
        return Err(MateoDBError::Crypto("payload is too short".to_string()));
    }
    let (nonce_bytes, sealed) = payload.split_at(12);
    let cipher = ChaCha20Poly1305::new_from_slice(&key.0)
        .map_err(|_| MateoDBError::Crypto("invalid key".to_string()))?;
    cipher
        .decrypt(Nonce::from_slice(nonce_bytes), sealed)
        .map_err(|_| {
            MateoDBError::Crypto("decryption failed: wrong key or corrupted data".to_string())
        })
}

fn compress(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

fn decompress(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out)?;
    Ok(out)
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut index = 0;
    while index < bytes.len() {
        let high = hex_digit(bytes[index])?;
        let low = hex_digit(bytes[index + 1])?;
        out.push(high * 16 + low);
        index += 2;
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

type IndexCache = HashMap<(String, String), CachedIndex>;
type Collections = HashMap<String, HashMap<String, Value>>;
type VersionedCollections = HashMap<String, HashMap<String, Vec<Version>>>;

/// Newest version visible at the given sequence.
fn visible_version(versions: &[Version], seq: u64) -> Option<&Version> {
    versions.iter().rev().find(|version| version.seq <= seq)
}

/// Turns plain snapshot values into single-version chains.
fn versioned(collections: Collections) -> VersionedCollections {
    collections
        .into_iter()
        .map(|(collection, entries)| {
            let entries = entries
                .into_iter()
                .map(|(key, value)| {
                    (
                        key,
                        vec![Version {
                            seq: 0,
                            value: Some(value),
                        }],
                    )
                })
                .collect();
            (collection, entries)
        })
        .collect()
}

fn parse_snapshot(value: Value) -> Result<(Collections, IndexCache)> {
    let format = value.get("format").and_then(Value::as_u64).unwrap_or(1);
    if format > u64::from(SNAPSHOT_FORMAT_VERSION) {
        return Err(MateoDBError::Format(format!(
            "snapshot format {format} is newer than the supported format {SNAPSHOT_FORMAT_VERSION}"
        )));
    }
    let collections = value
        .get("collections")
        .cloned()
        .unwrap_or_else(|| json!({}));
    Ok((
        serde_json::from_value(collections)?,
        parse_indexes(value.get("indexes")),
    ))
}

fn parse_delta(value: Value) -> Result<Vec<Value>> {
    let format = value
        .get("format")
        .and_then(Value::as_u64)
        .unwrap_or(u64::from(SNAPSHOT_FORMAT_VERSION));
    if format > u64::from(SNAPSHOT_FORMAT_VERSION) {
        return Err(MateoDBError::Format(format!(
            "checkpoint delta format {format} is newer than the supported format {SNAPSHOT_FORMAT_VERSION}"
        )));
    }
    Ok(value
        .get("records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

fn indexes_to_value(indexes: &IndexCache) -> Value {
    Value::Array(
        indexes
            .iter()
            .map(|((collection, column), cached)| {
                json!({
                    "collection": collection,
                    "column": column,
                    "columns": cached.columns,
                    "index": cached.index,
                })
            })
            .collect(),
    )
}

fn parse_indexes(value: Option<&Value>) -> IndexCache {
    let mut indexes = IndexCache::new();
    let Some(Value::Array(entries)) = value else {
        return indexes;
    };
    for entry in entries {
        let collection = entry.get("collection").and_then(Value::as_str);
        let column = entry.get("column").and_then(Value::as_str);
        let columns = entry
            .get("columns")
            .cloned()
            .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok());
        let index = entry
            .get("index")
            .cloned()
            .and_then(|value| serde_json::from_value::<SecondaryIndex>(value).ok());
        if let (Some(collection), Some(column), Some(columns), Some(index)) =
            (collection, column, columns, index)
        {
            indexes.insert(
                (collection.to_string(), column.to_string()),
                CachedIndex { columns, index },
            );
        }
    }
    indexes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mateodb-test-{name}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn persists_across_reopen() {
        let dir = temp_dir("persist");
        {
            let mut db = MateoDB::open(&dir).unwrap();
            db.set("users", "1", json!({"name": "Mateo"})).unwrap();
            db.set("users", "2", json!({"name": "Ada"})).unwrap();
            db.delete("users", "2").unwrap();
        }
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("users", "1"), Some(&json!({"name": "Mateo"})));
        assert_eq!(db.get("users", "2"), None);
        assert_eq!(db.len("users"), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_is_maintained_incrementally() {
        let mut db = MateoDB::in_memory();
        db.set(
            INDEX_COLLECTION,
            "users_age",
            json!({ "table": "users", "columns": ["age"], "unique": false }),
        )
        .unwrap();
        db.set("users", "1", json!({ "age": 20 })).unwrap();
        assert_eq!(
            db.ensure_index("users", "age").exact(&[json!(20)]),
            vec!["1"]
        );
        db.set("users", "1", json!({ "age": 30 })).unwrap();
        assert!(db
            .ensure_index("users", "age")
            .exact(&[json!(20)])
            .is_empty());
        assert_eq!(
            db.ensure_index("users", "age").exact(&[json!(30)]),
            vec!["1"]
        );
        db.delete("users", "1").unwrap();
        assert!(db
            .ensure_index("users", "age")
            .exact(&[json!(30)])
            .is_empty());
    }

    #[test]
    fn index_is_persisted_by_compact_and_replayed_from_wal() {
        let dir = temp_dir("index-persist");
        {
            let mut db = MateoDB::open(&dir).unwrap();
            db.set(
                INDEX_COLLECTION,
                "users_age",
                json!({ "table": "users", "columns": ["age"], "unique": false }),
            )
            .unwrap();
            db.set("users", "1", json!({ "age": 20 })).unwrap();
            db.ensure_index("users", "age");
            db.compact().unwrap();
            db.set("users", "2", json!({ "age": 20 })).unwrap();
            db.delete("users", "1").unwrap();
        }
        let mut db = MateoDB::open(&dir).unwrap();
        assert!(db
            .indexes
            .contains_key(&("users".to_string(), "age".to_string())));
        assert_eq!(
            db.ensure_index("users", "age").exact(&[json!(20)]),
            vec!["2"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_metadata_change_clears_cache() {
        let mut db = MateoDB::in_memory();
        db.set(
            INDEX_COLLECTION,
            "users_age",
            json!({ "table": "users", "columns": ["age"], "unique": false }),
        )
        .unwrap();
        db.set("users", "1", json!({ "age": 20 })).unwrap();
        db.ensure_index("users", "age");
        db.delete(INDEX_COLLECTION, "users_age").unwrap();
        assert!(db.indexes.is_empty());
    }

    #[test]
    fn compact_keeps_data_and_replays_new_writes() {
        let dir = temp_dir("compact");
        let mut db = MateoDB::open(&dir).unwrap();
        db.set("c", "k", json!(1)).unwrap();
        db.compact().unwrap();
        db.set("c", "k2", json!(2)).unwrap();
        drop(db);
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("c", "k"), Some(&json!(1)));
        assert_eq!(db.get("c", "k2"), Some(&json!(2)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transaction_commit_persists() {
        let dir = temp_dir("tx-commit");
        {
            let mut db = MateoDB::open(&dir).unwrap();
            db.begin().unwrap();
            db.set("users", "1", json!({"name": "Mateo"})).unwrap();
            assert!(db.in_transaction());
            db.commit().unwrap();
            assert!(!db.in_transaction());
        }
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("users", "1"), Some(&json!({"name": "Mateo"})));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_restores_previous_state() {
        let dir = temp_dir("tx-rollback");
        {
            let mut db = MateoDB::open(&dir).unwrap();
            db.set("users", "1", json!("original")).unwrap();
            db.begin().unwrap();
            db.set("users", "1", json!("changed")).unwrap();
            db.set("users", "2", json!("new")).unwrap();
            db.delete("users", "1").unwrap();
            // Reads inside the transaction see its own writes.
            assert_eq!(db.get("users", "1"), None);
            assert_eq!(db.get("users", "2"), Some(&json!("new")));
            db.rollback().unwrap();
            assert_eq!(db.get("users", "1"), Some(&json!("original")));
            assert_eq!(db.get("users", "2"), None);
        }
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("users", "1"), Some(&json!("original")));
        assert_eq!(db.get("users", "2"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transaction_state_errors() {
        let mut db = MateoDB::in_memory();
        assert!(matches!(
            db.commit(),
            Err(MateoDBError::NoActiveTransaction)
        ));
        assert!(matches!(
            db.rollback(),
            Err(MateoDBError::NoActiveTransaction)
        ));
        db.begin().unwrap();
        assert!(matches!(
            db.begin(),
            Err(MateoDBError::TransactionAlreadyActive)
        ));
        db.commit().unwrap();
    }

    fn inject_committed_version(db: &mut MateoDB, collection: &str, key: &str, value: Value) {
        let seq = db.commit_seq + 1;
        db.last_write_seq.insert(collection.to_string(), seq);
        db.collections
            .entry(collection.to_string())
            .or_default()
            .entry(key.to_string())
            .or_default()
            .push(Version {
                seq,
                value: Some(value),
            });
        db.commit_seq = seq;
    }

    #[test]
    fn commit_detects_write_conflict() {
        let mut db = MateoDB::in_memory();
        db.set("c", "k", json!(1)).unwrap();
        db.begin().unwrap();
        db.set("c", "k", json!(2)).unwrap();
        // Simulate a concurrent writer modifying the committed state.
        inject_committed_version(&mut db, "c", "k", json!(99));
        assert!(matches!(db.commit(), Err(MateoDBError::Conflict { .. })));
        db.rollback().unwrap();
        assert_eq!(db.get("c", "k"), Some(&json!(99)));
    }

    #[test]
    fn incomplete_transaction_is_ignored_on_replay() {
        let dir = temp_dir("tx-incomplete");
        fs::create_dir_all(&dir).unwrap();
        let wal = "{\"op\":\"tx_begin\"}\n{\"op\":\"set\",\"collection\":\"c\",\"key\":\"k\",\"value\":1}\n";
        fs::write(dir.join(WAL_FILE), wal).unwrap();
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("c", "k"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_is_rejected_inside_transaction() {
        let mut db = MateoDB::in_memory();
        db.begin().unwrap();
        assert!(matches!(db.compact(), Err(MateoDBError::TransactionOpen)));
        db.rollback().unwrap();
    }

    #[test]
    fn automatic_checkpoint_keeps_the_wal_small() {
        let dir = temp_dir("checkpoint");
        let mut db = MateoDB::open(&dir).unwrap();
        let checkpoint_bytes = StorageOptions::default().checkpoint_bytes;
        let big = "x".repeat(checkpoint_bytes as usize + 1);
        db.set("c", "k", json!(big)).unwrap();
        let wal_size = fs::metadata(dir.join(WAL_FILE)).unwrap().len();
        assert!(
            wal_size < 1024,
            "wal should have been checkpointed, was {wal_size}"
        );
        drop(db);
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(
            db.get("c", "k").and_then(Value::as_str).map(str::len),
            Some(checkpoint_bytes as usize + 1)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_storage_options_control_checkpointing() {
        let dir = temp_dir("checkpoint-options");
        let options = StorageOptions {
            checkpoint_bytes: 256,
            ..StorageOptions::default()
        };
        let mut db = MateoDB::open_with_options(&dir, options).unwrap();
        db.set("c", "k", json!("y".repeat(512))).unwrap();
        let wal_size = fs::metadata(dir.join(WAL_FILE)).unwrap().len();
        assert!(wal_size < 256, "wal should have been checkpointed");
        let stats = db.storage_stats().unwrap();
        assert_eq!(stats.wal_bytes, wal_size);
        assert!(stats.snapshot_bytes > 0);
        drop(db);
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(
            db.get("c", "k").and_then(Value::as_str).map(str::len),
            Some(512)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_records_the_current_format() {
        let dir = temp_dir("format-manifest");
        let mut db = MateoDB::open(&dir).unwrap();
        db.set("c", "k", json!(1)).unwrap();
        db.compact().unwrap();
        let raw = fs::read(dir.join(SNAPSHOT_MANIFEST)).unwrap();
        let manifest: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            manifest.get("format").and_then(Value::as_u64),
            Some(u64::from(SNAPSHOT_FORMAT_VERSION))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_unversioned_snapshot_is_still_read() {
        let dir = temp_dir("format-legacy");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(SNAPSHOT_FILE),
            serde_json::to_vec(&json!({
                "collections": { "users": { "1": { "name": "Mateo" } } }
            }))
            .unwrap(),
        )
        .unwrap();
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("users", "1"), Some(&json!({ "name": "Mateo" })));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn newer_snapshot_format_is_rejected() {
        let dir = temp_dir("format-future");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(SNAPSHOT_FILE),
            serde_json::to_vec(&json!({
                "format": SNAPSHOT_FORMAT_VERSION + 1,
                "collections": {}
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(MateoDB::open(&dir), Err(MateoDBError::Format(_))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn newer_manifest_format_is_rejected() {
        let dir = temp_dir("format-manifest-future");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("snapshot-1.pages"), b"").unwrap();
        fs::write(
            dir.join(SNAPSHOT_MANIFEST),
            serde_json::to_vec(&json!({
                "file": "snapshot-1.pages",
                "head": 0,
                "seq": 1,
                "format": SNAPSHOT_FORMAT_VERSION + 1,
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(MateoDB::open(&dir), Err(MateoDBError::Format(_))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_checkpoints_accumulate_and_replay() {
        let dir = temp_dir("incremental");
        let options = StorageOptions {
            checkpoint_bytes: 200,
            ..StorageOptions::default()
        };
        {
            let mut db = MateoDB::open_with_options(&dir, options).unwrap();
            db.set("c", "k1", json!("a".repeat(300))).unwrap();
            db.set("c", "k2", json!("b".repeat(300))).unwrap();
            db.set("c", "k3", json!("c".repeat(300))).unwrap();
            let manifest = read_manifest(&dir).unwrap().unwrap();
            assert_eq!(manifest.deltas.len(), 2);
            assert_eq!(fs::metadata(dir.join(WAL_FILE)).unwrap().len(), 0);
        }
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.len("c"), 3);
        for key in ["k1", "k2", "k3"] {
            assert!(db.get("c", key).is_some(), "missing {key}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_collapses_checkpoint_deltas() {
        let dir = temp_dir("incremental-compact");
        let options = StorageOptions {
            checkpoint_bytes: 200,
            ..StorageOptions::default()
        };
        let mut db = MateoDB::open_with_options(&dir, options).unwrap();
        db.set("c", "k1", json!("a".repeat(300))).unwrap();
        db.set("c", "k2", json!("b".repeat(300))).unwrap();
        assert!(!read_manifest(&dir).unwrap().unwrap().deltas.is_empty());
        db.compact().unwrap();
        assert!(read_manifest(&dir).unwrap().unwrap().deltas.is_empty());
        drop(db);
        let db = MateoDB::open(&dir).unwrap();
        assert!(db.get("c", "k1").is_some());
        assert!(db.get("c", "k2").is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_temporary_files_are_removed_on_open() {
        let dir = temp_dir("stale-tmp");
        fs::create_dir_all(&dir).unwrap();
        let meta_tmp = dir.join(format!("{SNAPSHOT_MANIFEST}.tmp"));
        let pages_tmp = dir.join("snapshot-9.pages.tmp");
        fs::write(&meta_tmp, b"half written").unwrap();
        fs::write(&pages_tmp, b"half written").unwrap();
        let db = MateoDB::open(&dir).unwrap();
        drop(db);
        assert!(!meta_tmp.exists());
        assert!(!pages_tmp.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_snapshot_file_is_reported() {
        let dir = temp_dir("missing-snapshot");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(SNAPSHOT_MANIFEST),
            serde_json::to_vec(&json!({
                "file": "snapshot-1.pages",
                "head": 0,
                "seq": 1,
                "format": SNAPSHOT_FORMAT_VERSION,
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(MateoDB::open(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replaying_a_checkpointed_record_twice_is_idempotent() {
        let dir = temp_dir("idempotent");
        let options = StorageOptions {
            checkpoint_bytes: 200,
            ..StorageOptions::default()
        };
        let value = json!("z".repeat(300));
        {
            let mut db = MateoDB::open_with_options(&dir, options).unwrap();
            db.set("c", "k1", value.clone()).unwrap();
            db.set("c", "k2", value.clone()).unwrap();
            assert_eq!(read_manifest(&dir).unwrap().unwrap().deltas.len(), 1);
            // Simulate a crash after the manifest update and before the WAL
            // truncation: the same record is still in the log.
            let mut line = serde_json::to_vec(&json!({
                "op": "set",
                "collection": "c",
                "key": "k2",
                "value": value,
            }))
            .unwrap();
            line.push(b'\n');
            fs::write(dir.join(WAL_FILE), line).unwrap();
        }
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("c", "k2"), Some(&value));
        assert_eq!(db.len("c"), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_files_never_panic() {
        let source = temp_dir("fuzz-source");
        {
            let mut db = MateoDB::open(&source).unwrap();
            db.set("users", "1", json!({ "name": "Mateo", "age": 20 }))
                .unwrap();
            db.set("users", "2", json!({ "name": "Ada", "age": 36 }))
                .unwrap();
            db.compact().unwrap();
            db.set("users", "3", json!({ "name": "Linus", "age": 54 }))
                .unwrap();
            db.set(
                INDEX_COLLECTION,
                "users_age",
                json!({ "table": "users", "columns": ["age"], "unique": false }),
            )
            .unwrap();
            db.ensure_index("users", "age");
        }
        let originals: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(&source)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .map(|path| {
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        assert!(originals.len() >= 3);
        let target = temp_dir("fuzz-target");
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed
        };
        for trial in 0..120 {
            fs::create_dir_all(&target).unwrap();
            for (path, _) in &originals {
                fs::copy(path, target.join(path.file_name().unwrap())).unwrap();
            }
            for _ in 0..=trial % 3 {
                let (path, original) = &originals[(next() as usize) % originals.len()];
                if original.is_empty() {
                    continue;
                }
                let mut bytes = original.clone();
                for _ in 0..=next() % 4 {
                    let position = (next() as usize) % bytes.len();
                    bytes[position] ^= 1 << (next() % 8);
                }
                fs::write(target.join(path.file_name().unwrap()), bytes).unwrap();
            }
            // Opening corrupted files must return Ok or Err, never panic.
            if let Ok(db) = MateoDB::open(&target) {
                let _ = db.storage_stats();
                let _ = db.collections();
            }
            fs::remove_dir_all(&target).unwrap();
        }
        let _ = fs::remove_dir_all(&source);
    }

    #[test]
    fn in_memory_storage_stats_are_zero() {
        let db = MateoDB::in_memory();
        assert_eq!(db.storage_stats().unwrap(), StorageStats::default());
    }

    #[test]
    fn corrupt_wal_is_reported() {
        let dir = temp_dir("corrupt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(WAL_FILE), "{\"op\":\"set\"}\nnot json\n").unwrap();
        assert!(matches!(
            MateoDB::open(&dir),
            Err(MateoDBError::Corrupt { .. })
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_trailing_record_is_ignored() {
        let dir = temp_dir("partial");
        fs::create_dir_all(&dir).unwrap();
        let wal = "{\"op\":\"set\",\"collection\":\"c\",\"key\":\"k\",\"value\":1}\n{\"op\":\"set\",\"collect";
        fs::write(dir.join(WAL_FILE), wal).unwrap();
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("c", "k"), Some(&json!(1)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn encrypted_store_roundtrip() {
        let dir = temp_dir("encrypted");
        let key = [7u8; 32];
        {
            let mut db = MateoDB::open_with_key(&dir, key).unwrap();
            db.set("c", "k", json!({"secret": "value"})).unwrap();
            db.compact().unwrap();
            db.set("c", "k2", json!("another")).unwrap();
        }
        let raw = fs::read(dir.join(WAL_FILE)).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("another"), "WAL must not leak plaintext");

        let db = MateoDB::open_with_key(&dir, key).unwrap();
        assert_eq!(db.get("c", "k"), Some(&json!({"secret": "value"})));
        assert_eq!(db.get("c", "k2"), Some(&json!("another")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_key_fails() {
        let dir = temp_dir("wrong-key");
        {
            let mut db = MateoDB::open_with_key(&dir, [1u8; 32]).unwrap();
            db.set("c", "k", json!(1)).unwrap();
        }
        assert!(MateoDB::open_with_key(&dir, [2u8; 32]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn savepoints_roll_back_partial_work() {
        let dir = temp_dir("savepoint");
        {
            let mut db = MateoDB::open(&dir).unwrap();
            db.begin().unwrap();
            db.set("c", "a", json!(1)).unwrap();
            db.savepoint("s1").unwrap();
            db.set("c", "b", json!(2)).unwrap();
            db.delete("c", "a").unwrap();
            db.rollback_to_savepoint("s1").unwrap();
            assert_eq!(db.get("c", "a"), Some(&json!(1)));
            assert_eq!(db.get("c", "b"), None);
            db.set("c", "c", json!(3)).unwrap();
            db.release_savepoint("s1").unwrap();
            db.commit().unwrap();
        }
        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("c", "a"), Some(&json!(1)));
        assert_eq!(db.get("c", "b"), None);
        assert_eq!(db.get("c", "c"), Some(&json!(3)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn savepoint_errors() {
        let mut db = MateoDB::in_memory();
        assert!(matches!(
            db.savepoint("s"),
            Err(MateoDBError::NoActiveTransaction)
        ));
        db.begin().unwrap();
        assert!(matches!(
            db.rollback_to_savepoint("missing"),
            Err(MateoDBError::SavepointNotFound(_))
        ));
        db.rollback().unwrap();
    }

    #[test]
    fn snapshot_is_stored_in_pages() {
        let dir = temp_dir("paged-snapshot");
        let mut db = MateoDB::open(&dir).unwrap();
        db.set("c", "k", json!({ "v": 1 })).unwrap();
        db.compact().unwrap();
        assert!(dir.join(SNAPSHOT_MANIFEST).exists());
        assert!(fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| entry.file_name().to_string_lossy().ends_with(".pages")));
        drop(db);

        let db = MateoDB::open(&dir).unwrap();
        assert_eq!(db.get("c", "k"), Some(&json!({ "v": 1 })));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_committed_sees_external_changes() {
        let mut db = MateoDB::in_memory();
        db.set("c", "k", json!(1)).unwrap();

        db.begin_with(IsolationLevel::ReadCommitted).unwrap();
        inject_committed_version(&mut db, "c", "k", json!(2));
        assert_eq!(db.get("c", "k"), Some(&json!(2)));
        db.rollback().unwrap();

        db.begin().unwrap();
        inject_committed_version(&mut db, "c", "k", json!(3));
        assert_eq!(db.get("c", "k"), Some(&json!(2)));
        db.rollback().unwrap();
    }

    #[test]
    fn snapshot_reads_old_versions_without_copying() {
        let mut db = MateoDB::in_memory();
        db.set("c", "k", json!(1)).unwrap();
        db.begin().unwrap();
        db.set("c", "k", json!(2)).unwrap();
        inject_committed_version(&mut db, "c", "k", json!(3));
        // Own write wins, then the version visible at begin.
        assert_eq!(db.get("c", "k"), Some(&json!(2)));
        db.rollback().unwrap();
        assert_eq!(db.get("c", "k"), Some(&json!(3)));
        assert_eq!(db.collections["c"]["k"].len(), 1);
    }

    #[test]
    fn serializable_detects_read_write_conflicts() {
        let mut db = MateoDB::in_memory();
        db.set("c", "a", json!(1)).unwrap();
        db.begin_with(IsolationLevel::Serializable).unwrap();
        assert_eq!(db.get("c", "a"), Some(&json!(1)));
        inject_committed_version(&mut db, "c", "a", json!(9));
        assert!(matches!(
            db.commit(),
            Err(MateoDBError::SerializationConflict(_))
        ));
        db.rollback().unwrap();
        assert_eq!(db.get("c", "a"), Some(&json!(9)));
    }

    #[test]
    fn serializable_commits_without_conflicts() {
        let mut db = MateoDB::in_memory();
        db.set("c", "a", json!(1)).unwrap();
        db.begin_with(IsolationLevel::Serializable).unwrap();
        assert_eq!(db.get("c", "a"), Some(&json!(1)));
        db.set("c", "b", json!(2)).unwrap();
        db.commit().unwrap();
        assert_eq!(db.get("c", "b"), Some(&json!(2)));
    }

    #[test]
    fn vacuum_keeps_versions_needed_by_open_transactions() {
        let mut db = MateoDB::in_memory();
        db.set("c", "k", json!(1)).unwrap();
        db.begin().unwrap();
        inject_committed_version(&mut db, "c", "k", json!(2));
        assert_eq!(db.get("c", "k"), Some(&json!(1)));
        assert_eq!(db.collections["c"]["k"].len(), 2);
        db.rollback().unwrap();
        assert_eq!(db.collections["c"]["k"].len(), 1);
        assert_eq!(db.get("c", "k"), Some(&json!(2)));
    }

    #[test]
    fn wal_rotates_into_segments() {
        let dir = temp_dir("segments");
        let mut db = MateoDB::open(&dir).unwrap();
        let big = "y".repeat(600_000);
        db.set("c", "a", json!(big)).unwrap();
        db.set("c", "b", json!(big)).unwrap();

        let segments = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(WAL_PREFIX) && name.ends_with(WAL_SUFFIX)
            })
            .count();
        assert!(
            segments >= 2,
            "expected WAL rotation, found {segments} segments"
        );

        drop(db);
        let db = MateoDB::open(&dir).unwrap();
        assert!(db.get("c", "a").is_some());
        assert!(db.get("c", "b").is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_memory_store_works() {
        let mut db = MateoDB::in_memory();
        db.set("c", "k", json!("v")).unwrap();
        assert_eq!(db.get("c", "k"), Some(&json!("v")));
        assert!(db.delete("c", "k").unwrap());
        assert!(!db.delete("c", "k").unwrap());
        assert!(db.is_empty("c"));
    }
}
