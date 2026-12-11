//! Disk pages and a buffer pool.
//!
//! This is the storage foundation: a data file is split into fixed-size
//! [PAGE_SIZE] pages and a [BufferPool] caches the hottest ones in memory with
//! an LRU eviction policy and pin counts.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::error::{MateoDBError, Result};

/// Size of a database page in bytes.
pub const PAGE_SIZE: usize = 4096;

/// Identifier of a page in the data file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageId(pub u64);

#[derive(Debug)]
struct DiskManager {
    file: File,
    page_count: u64,
}

impl DiskManager {
    fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let page_count = file.metadata()?.len() / PAGE_SIZE as u64;
        Ok(Self { file, page_count })
    }

    fn read_page(&mut self, id: PageId, buffer: &mut [u8; PAGE_SIZE]) -> Result<()> {
        if id.0 >= self.page_count {
            return Err(MateoDBError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("page {} does not exist", id.0),
            )));
        }
        self.file.seek(SeekFrom::Start(id.0 * PAGE_SIZE as u64))?;
        self.file.read_exact(buffer)?;
        Ok(())
    }

    fn write_page(&mut self, id: PageId, buffer: &[u8; PAGE_SIZE]) -> Result<()> {
        self.file.seek(SeekFrom::Start(id.0 * PAGE_SIZE as u64))?;
        self.file.write_all(buffer)?;
        self.file.sync_data()?;
        Ok(())
    }

    fn allocate(&mut self) -> Result<PageId> {
        let id = PageId(self.page_count);
        self.page_count += 1;
        self.write_page(id, &[0u8; PAGE_SIZE])?;
        Ok(id)
    }

    fn page_count(&self) -> u64 {
        self.page_count
    }
}

#[derive(Debug)]
struct Frame {
    page_id: Option<PageId>,
    data: Box<[u8; PAGE_SIZE]>,
    dirty: bool,
    pin_count: usize,
    last_used: u64,
}

impl Frame {
    fn new() -> Self {
        Self {
            page_id: None,
            data: Box::new([0u8; PAGE_SIZE]),
            dirty: false,
            pin_count: 0,
            last_used: 0,
        }
    }
}

/// A fixed-size cache of disk pages.
#[derive(Debug)]
pub struct BufferPool {
    disk: DiskManager,
    frames: Vec<Frame>,
    clock: u64,
}

impl BufferPool {
    /// Opens (or creates) the data file and allocates capacity frames.
    ///
    /// # Errors
    ///
    /// Returns an error when capacity is zero or the file cannot be opened.
    pub fn open(path: impl AsRef<Path>, capacity: usize) -> Result<Self> {
        if capacity == 0 {
            return Err(MateoDBError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "buffer pool capacity must be greater than zero",
            )));
        }
        Ok(Self {
            disk: DiskManager::open(path)?,
            frames: (0..capacity).map(|_| Frame::new()).collect(),
            clock: 0,
        })
    }

    /// Number of pages stored in the data file.
    #[must_use]
    pub fn page_count(&self) -> u64 {
        self.disk.page_count()
    }

    /// Number of frames in the pool.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.frames.len()
    }

    /// Allocates a new zeroed page on disk and returns its id.
    ///
    /// # Errors
    ///
    /// Returns an error when the page cannot be written.
    pub fn new_page(&mut self) -> Result<PageId> {
        self.disk.allocate()
    }

    /// Loads a page and pins it for reading.
    ///
    /// The caller must call [BufferPool::unpin_page] when done.
    ///
    /// # Errors
    ///
    /// Returns an error when the page does not exist or cannot be loaded.
    pub fn fetch_page(&mut self, id: PageId) -> Result<&[u8]> {
        let index = self.ensure_loaded(id)?;
        self.frames[index].pin_count += 1;
        self.touch(index);
        Ok(&self.frames[index].data[..])
    }

    /// Loads a page, pins it and marks it dirty for writing.
    ///
    /// The caller must call [BufferPool::unpin_page] when done.
    ///
    /// # Errors
    ///
    /// Returns an error when the page does not exist or cannot be loaded.
    pub fn fetch_page_mut(&mut self, id: PageId) -> Result<&mut [u8]> {
        let index = self.ensure_loaded(id)?;
        self.frames[index].pin_count += 1;
        self.frames[index].dirty = true;
        self.touch(index);
        Ok(&mut self.frames[index].data[..])
    }

    /// Releases a pin, optionally marking the page dirty.
    pub fn unpin_page(&mut self, id: PageId, dirty: bool) {
        if let Some(index) = self.find_frame(id) {
            let frame = &mut self.frames[index];
            frame.pin_count = frame.pin_count.saturating_sub(1);
            if dirty {
                frame.dirty = true;
            }
        }
    }

    /// Writes a dirty page back to disk.
    ///
    /// # Errors
    ///
    /// Returns an error when the page cannot be written.
    pub fn flush_page(&mut self, id: PageId) -> Result<()> {
        let Some(index) = self.find_frame(id) else {
            return Ok(());
        };
        let (disk, frames) = (&mut self.disk, &mut self.frames);
        let frame = &mut frames[index];
        if frame.dirty {
            disk.write_page(id, &frame.data)?;
            frame.dirty = false;
        }
        Ok(())
    }

    /// Writes every dirty page back to disk.
    ///
    /// # Errors
    ///
    /// Returns an error when a page cannot be written.
    pub fn flush_all(&mut self) -> Result<()> {
        let ids: Vec<PageId> = self
            .frames
            .iter()
            .filter_map(|frame| frame.page_id)
            .collect();
        for id in ids {
            self.flush_page(id)?;
        }
        Ok(())
    }

    fn find_frame(&self, id: PageId) -> Option<usize> {
        self.frames
            .iter()
            .position(|frame| frame.page_id == Some(id))
    }

    fn touch(&mut self, index: usize) {
        self.clock += 1;
        self.frames[index].last_used = self.clock;
    }

    fn ensure_loaded(&mut self, id: PageId) -> Result<usize> {
        if let Some(index) = self.find_frame(id) {
            return Ok(index);
        }
        let Some(index) = self.evict()? else {
            return Err(MateoDBError::Io(std::io::Error::other(
                "buffer pool is full: every page is pinned",
            )));
        };
        self.disk.read_page(id, &mut self.frames[index].data)?;
        self.frames[index].page_id = Some(id);
        self.frames[index].dirty = false;
        self.frames[index].pin_count = 0;
        Ok(index)
    }

    fn evict(&mut self) -> Result<Option<usize>> {
        if let Some(index) = self
            .frames
            .iter()
            .position(|frame| frame.page_id.is_none() && frame.pin_count == 0)
        {
            return Ok(Some(index));
        }
        let candidate = self
            .frames
            .iter()
            .enumerate()
            .filter(|(_, frame)| frame.pin_count == 0 && frame.page_id.is_some())
            .min_by_key(|(_, frame)| frame.last_used)
            .map(|(index, _)| index);
        let Some(index) = candidate else {
            return Ok(None);
        };
        let (disk, frames) = (&mut self.disk, &mut self.frames);
        let frame = &mut frames[index];
        if frame.dirty {
            if let Some(id) = frame.page_id {
                disk.write_page(id, &frame.data)?;
            }
            frame.dirty = false;
        }
        frame.page_id = None;
        frame.pin_count = 0;
        Ok(Some(index))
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
            "mateodb-buffer-{name}-{}-{unique}.db",
            std::process::id()
        ))
    }

    #[test]
    fn write_and_read_pages() {
        let path = temp_file("pages");
        let mut pool = BufferPool::open(&path, 4).unwrap();
        let id = pool.new_page().unwrap();
        pool.fetch_page_mut(id).unwrap()[..5].copy_from_slice(b"hello");
        pool.unpin_page(id, true);
        pool.flush_all().unwrap();
        drop(pool);

        let mut pool = BufferPool::open(&path, 4).unwrap();
        assert_eq!(&pool.fetch_page(id).unwrap()[..5], b"hello");
        assert_eq!(pool.page_count(), 1);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn evicts_least_recently_used_page() {
        let path = temp_file("lru");
        let mut pool = BufferPool::open(&path, 2).unwrap();
        let a = pool.new_page().unwrap();
        let b = pool.new_page().unwrap();
        let c = pool.new_page().unwrap();

        pool.fetch_page_mut(a).unwrap()[0] = 1;
        pool.unpin_page(a, true);
        pool.fetch_page_mut(b).unwrap()[0] = 2;
        pool.unpin_page(b, true);

        // Touch a so that b becomes the least recently used page.
        pool.fetch_page(a).unwrap();
        pool.unpin_page(a, false);

        pool.fetch_page(c).unwrap();
        pool.unpin_page(c, false);

        // b was evicted (and written back because it was dirty).
        assert_eq!(pool.fetch_page(b).unwrap()[0], 2);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn pinned_pages_are_not_evicted() {
        let path = temp_file("pinned");
        let mut pool = BufferPool::open(&path, 1).unwrap();
        let a = pool.new_page().unwrap();
        let b = pool.new_page().unwrap();

        let _ = pool.fetch_page(a).unwrap(); // stays pinned
        assert!(pool.fetch_page(b).is_err());

        pool.unpin_page(a, false);
        assert!(pool.fetch_page(b).is_ok());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn zero_capacity_is_rejected() {
        let path = temp_file("zero");
        assert!(BufferPool::open(&path, 0).is_err());
        let _ = fs::remove_file(&path);
    }
}
