//! Variable-length blob storage on top of the [BufferPool].
//!
//! A blob is stored as a singly linked chain of pages. Each page starts with
//! an 8-byte next-page pointer (u64::MAX means none), a 4-byte used length and
//! then the payload bytes.

use std::collections::HashSet;
use std::path::Path;

use crate::buffer::{BufferPool, PageId, PAGE_SIZE};
use crate::error::{MateoDBError, Result};

const NONE_PAGE: PageId = PageId(u64::MAX);
const HEADER: usize = 12;
const CHUNK: usize = PAGE_SIZE - HEADER;

/// Stores byte blobs across pages of a data file.
#[derive(Debug)]
pub struct PageStore {
    pool: BufferPool,
    free_list: Vec<PageId>,
}

impl PageStore {
    /// Opens (or creates) the data file with a buffer pool of the given size.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be opened or capacity is zero.
    pub fn open(path: impl AsRef<Path>, capacity: usize) -> Result<Self> {
        Ok(Self {
            pool: BufferPool::open(path, capacity)?,
            free_list: Vec::new(),
        })
    }

    /// Writes a blob and returns the head page of its chain.
    ///
    /// # Errors
    ///
    /// Returns an error when a page cannot be written.
    pub fn write_blob(&mut self, bytes: &[u8]) -> Result<PageId> {
        let chunks: Vec<&[u8]> = bytes.chunks(CHUNK).collect();
        let page_count = chunks.len().max(1);
        let mut pages = Vec::with_capacity(page_count);
        for _ in 0..page_count {
            pages.push(self.allocate_page()?);
        }
        for (index, page) in pages.iter().enumerate() {
            let chunk = chunks.get(index).copied().unwrap_or(&[]);
            let next = pages.get(index + 1).copied().unwrap_or(NONE_PAGE);
            let data = self.pool.fetch_page_mut(*page)?;
            data[0..8].copy_from_slice(&next.0.to_le_bytes());
            data[8..12].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            data[12..12 + chunk.len()].copy_from_slice(chunk);
            self.pool.unpin_page(*page, true);
        }
        Ok(pages[0])
    }

    /// Reads a blob starting at the head page.
    ///
    /// # Errors
    ///
    /// Returns an error when a page cannot be read or the chain is corrupted.
    pub fn read_blob(&mut self, head: PageId) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        let mut current = head;
        while current != NONE_PAGE {
            if !visited.insert(current) {
                return Err(MateoDBError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("page chain loops back to page {}", current.0),
                )));
            }
            let next = {
                let data = self.pool.fetch_page(current)?;
                let next = PageId(u64::from_le_bytes(
                    data[0..8].try_into().expect("slice is 8 bytes"),
                ));
                let length =
                    u32::from_le_bytes(data[8..12].try_into().expect("slice is 4 bytes")) as usize;
                if length > CHUNK {
                    return Err(MateoDBError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("page {} has an invalid length {length}", current.0),
                    )));
                }
                out.extend_from_slice(&data[12..12 + length]);
                next
            };
            self.pool.unpin_page(current, false);
            current = next;
        }
        Ok(out)
    }

    /// Releases every page of a blob chain for reuse in this session.
    ///
    /// # Errors
    ///
    /// Returns an error when a page cannot be read.
    pub fn free_blob(&mut self, head: PageId) -> Result<()> {
        let mut visited = HashSet::new();
        let mut current = head;
        while current != NONE_PAGE {
            if !visited.insert(current) {
                return Err(MateoDBError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("page chain loops back to page {}", current.0),
                )));
            }
            let next = {
                let data = self.pool.fetch_page(current)?;
                PageId(u64::from_le_bytes(
                    data[0..8].try_into().expect("slice is 8 bytes"),
                ))
            };
            self.pool.unpin_page(current, false);
            self.free_list.push(current);
            current = next;
        }
        Ok(())
    }

    /// Writes every dirty page back to disk.
    ///
    /// # Errors
    ///
    /// Returns an error when a page cannot be written.
    pub fn flush(&mut self) -> Result<()> {
        self.pool.flush_all()
    }

    fn allocate_page(&mut self) -> Result<PageId> {
        match self.free_list.pop() {
            Some(id) => Ok(id),
            None => self.pool.new_page(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_file(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mateodb-pager-{name}-{}-{unique}.db",
            std::process::id()
        ))
    }

    #[test]
    fn roundtrip_large_blob_across_pages() {
        let path = temp_file("large");
        let payload: Vec<u8> = (0..10_000u32).map(|value| (value % 251) as u8).collect();
        let head = {
            let mut store = PageStore::open(&path, 8).unwrap();
            let head = store.write_blob(&payload).unwrap();
            store.flush().unwrap();
            head
        };
        let mut store = PageStore::open(&path, 8).unwrap();
        assert_eq!(store.read_blob(head).unwrap(), payload);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn empty_blob() {
        let path = temp_file("empty");
        let mut store = PageStore::open(&path, 4).unwrap();
        let head = store.write_blob(&[]).unwrap();
        assert_eq!(store.read_blob(head).unwrap(), Vec::<u8>::new());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn cyclic_chain_is_reported() {
        let path = temp_file("cycle");
        let mut store = PageStore::open(&path, 4).unwrap();
        let page = store.pool.new_page().unwrap();
        {
            let data = store.pool.fetch_page_mut(page).unwrap();
            data[0..8].copy_from_slice(&page.0.to_le_bytes());
            data[8..12].copy_from_slice(&4u32.to_le_bytes());
            data[12..16].copy_from_slice(b"loop");
        }
        store.pool.unpin_page(page, true);
        assert!(matches!(store.read_blob(page), Err(MateoDBError::Io(_))));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn freed_pages_are_reused() {
        let path = temp_file("reuse");
        let mut store = PageStore::open(&path, 4).unwrap();
        let first = store.write_blob(b"hello world").unwrap();
        store.free_blob(first).unwrap();
        let second = store.write_blob(b"second").unwrap();
        assert_eq!(second, first);
        assert_eq!(store.read_blob(second).unwrap(), b"second");
        let _ = fs::remove_file(&path);
    }
}
