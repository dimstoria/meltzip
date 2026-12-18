use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{Result, MeltzipError};
use crate::fs_ops::{
    mark_sparse, open_archive_rw, punch_hole_aligned, remove_file_retry, truncate_and_sync,
};

/// A contiguous read-write logical file spanning 1 or more split archive volumes.
/// Truncating across volume boundaries deletes completed trailing volumes automatically.
#[derive(Debug)]
pub struct MultiVolumeStorage {
    paths: Vec<PathBuf>,
    original_sizes: Vec<u64>,
    /// Cumulative start offset of each volume.
    starts: Vec<u64>,
    files: Vec<Option<File>>,
    logical_len: u64,
    original_total: u64,
    pos: u64,
    sparse_enabled: bool,
    bytes_freed_truncate: u64,
    bytes_freed_punch: u64,
    /// Monotonically incremented on every `truncate` or `punch_hole` so `OverlayReader`
    /// read-ahead caches invalidate immediately when storage shrinks or becomes sparse.
    generation: Arc<AtomicU64>,
}

impl MultiVolumeStorage {
    pub fn open_rw(
        paths: Vec<PathBuf>,
        original_sizes: Vec<u64>,
        current_logical_len: u64,
        enable_sparse: bool,
    ) -> Result<Self> {
        let mut starts = Vec::with_capacity(original_sizes.len());
        let mut acc = 0u64;
        for &sz in &original_sizes {
            starts.push(acc);
            acc += sz;
        }
        let original_total = acc;

        let mut files = Vec::with_capacity(paths.len());
        let mut sparse_enabled = enable_sparse;
        // Clamp `logical_len` to the actual remaining bytes on disk so resuming after a crash
        // between `truncate()` and a subsequent journal update stays exact.
        let mut actual_total: u64 = 0;
        for (i, p) in paths.iter().enumerate() {
            let vol_start = starts[i];
            if vol_start >= current_logical_len || !p.exists() {
                files.push(None);
                continue;
            }
            let f = open_archive_rw(p)?;
            let on_disk_len = f.metadata()?.len();
            actual_total = actual_total.max(vol_start.saturating_add(on_disk_len));
            if sparse_enabled && mark_sparse(&f).is_err() {
                sparse_enabled = false;
            }
            files.push(Some(f));
        }
        let effective_len = current_logical_len.min(original_total).min(actual_total);

        Ok(Self {
            paths,
            original_sizes,
            starts,
            files,
            logical_len: effective_len,
            original_total,
            pos: 0,
            sparse_enabled,
            bytes_freed_truncate: 0,
            bytes_freed_punch: 0,
            generation: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn generation_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    pub fn original_total(&self) -> u64 {
        self.original_total
    }

    pub fn logical_len(&self) -> u64 {
        self.logical_len
    }

    pub fn sparse_enabled(&self) -> bool {
        self.sparse_enabled
    }

    pub fn bytes_freed_truncate(&self) -> u64 {
        self.bytes_freed_truncate
    }

    pub fn bytes_freed_punch(&self) -> u64 {
        self.bytes_freed_punch
    }

    pub fn total_bytes_freed(&self) -> u64 {
        self.bytes_freed_truncate + self.bytes_freed_punch
    }

    /// Current cursor offset inside the logical volume stream.
    pub fn position(&self) -> u64 {
        self.pos
    }

    fn locate_volume(&self, offset: u64) -> Option<(usize, u64)> {
        let idx = self.starts.partition_point(|&s| s <= offset);
        if idx == 0 {
            return None;
        }
        let v = idx - 1;
        let local = offset - self.starts[v];
        if local <= self.original_sizes[v] {
            Some((v, local))
        } else {
            None
        }
    }

    /// Read exact slice starting at logical `offset` (without requiring callers to handle splits).
    pub fn read_at(&mut self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<usize> {
        let mut total = 0usize;
        while !buf.is_empty() && offset < self.logical_len {
            let Some((v, local)) = self.locate_volume(offset) else {
                break;
            };
            let vol_avail = self.original_sizes[v]
                .saturating_sub(local)
                .min(self.logical_len - offset);
            if vol_avail == 0 {
                break;
            }
            let Some(file) = self.files[v].as_mut() else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("volume {v} was already truncated/removed"),
                ));
            };
            file.seek(SeekFrom::Start(local))?;
            let want = buf.len().min(vol_avail as usize);
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            offset += n as u64;
            total += n;
            buf = &mut buf[n..];
        }
        Ok(total)
    }

    /// Shrink the logical archive to `new_len`, truncating the active trailing volume
    /// and deleting any completely emptied trailing volumes.
    pub fn truncate(&mut self, new_len: u64) -> io::Result<()> {
        if new_len >= self.logical_len {
            return Ok(());
        }
        let old_len = self.logical_len;
        for v in (0..self.paths.len()).rev() {
            let vol_start = self.starts[v];
            let vol_end = vol_start + self.original_sizes[v];
            if new_len <= vol_start {
                // Entire volume can be closed and deleted.
                self.files[v] = None;
                let _ = remove_file_retry(&self.paths[v]);
            } else if new_len < vol_end {
                let target_local = new_len - vol_start;
                if let Some(file) = self.files[v].as_ref() {
                    truncate_and_sync(file, target_local)?;
                }
                break;
            } else {
                break;
            }
        }
        self.logical_len = new_len;
        self.bytes_freed_truncate += old_len - new_len;
        self.generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Punch a sparse zero hole across `[start, end)` (aligned to 64 KiB per volume).
    pub fn punch_hole(&mut self, start: u64, end: u64) -> io::Result<u64> {
        if !self.sparse_enabled || end <= start {
            return Ok(0);
        }
        let clamped_end = end.min(self.logical_len);
        let mut freed = 0u64;
        for v in 0..self.paths.len() {
            let vol_start = self.starts[v];
            let vol_end = vol_start + self.original_sizes[v];
            let s = start.max(vol_start);
            let e = clamped_end.min(vol_end);
            if e <= s {
                continue;
            }
            if let Some(file) = self.files[v].as_ref() {
                freed += punch_hole_aligned(file, s - vol_start, e - vol_start)?;
            }
        }
        if freed > 0 {
            self.generation.fetch_add(1, Ordering::Release);
        }
        self.bytes_freed_punch += freed;
        Ok(freed)
    }

    /// Delete any remaining volume files after successful extraction completion.
    pub fn remove_all_volumes(&mut self) {
        for v in 0..self.paths.len() {
            self.files[v] = None;
            let _ = remove_file_retry(&self.paths[v]);
        }
        self.logical_len = 0;
    }

    /// Copy `[offset..original_total)` out of the archive into a `Vec<u8>`.
    pub fn read_tail(&mut self, tail_offset: u64) -> Result<Vec<u8>> {
        if tail_offset > self.original_total {
            return Err(MeltzipError::InvalidArchive(format!(
                "tail offset {tail_offset} exceeds archive size {}",
                self.original_total
            )));
        }
        let len = (self.original_total - tail_offset) as usize;
        let mut buf = vec![0u8; len];
        let mut filled = 0usize;
        while filled < len {
            let n = self.read_at(tail_offset + filled as u64, &mut buf[filled..])?;
            if n == 0 {
                return Err(MeltzipError::InvalidArchive(
                    "unexpected EOF while reading archive tail index".to_string(),
                ));
            }
            filled += n;
        }
        Ok(buf)
    }
}

const OVERLAY_READAHEAD_BYTES: usize = 1024 * 1024; // 1 MiB read-ahead cache

/// Presents a truncated `MultiVolumeStorage` plus an in-memory tail sidecar
/// as if it were the original full-length archive.
/// Includes a 1 MiB read-ahead buffer (auto-invalidated on truncate/punch) so decoders that
/// perform small `read()` calls avoid thousands of `Mutex` locks and Win32 `ReadFile` syscalls.
pub struct OverlayReader {
    storage: Arc<Mutex<MultiVolumeStorage>>,
    storage_gen: Arc<AtomicU64>,
    original_total: u64,
    tail_offset: u64,
    tail_bytes: Arc<Vec<u8>>,
    pos: u64,
    /// Cached slice `[buf_start .. buf_start + buf_len)` fetched from `storage`.
    buf: Vec<u8>,
    buf_start: u64,
    buf_len: usize,
    buf_gen: u64,
    /// Optional high-water mark of logical bytes read (used to track streaming consumption).
    max_read_pos: Arc<Mutex<u64>>,
    /// When true, reads inside the truncated gap `[logical_len .. tail_offset)` return zeros
    /// instead of an error. Enabled strictly during end-of-file index/EOCD scans on resume,
    /// and disabled immediately afterward so real payload reads can never silently read zeros.
    allow_gap_zeros: Arc<AtomicBool>,
}

impl Clone for OverlayReader {
    fn clone(&self) -> Self {
        Self {
            storage: Arc::clone(&self.storage),
            storage_gen: Arc::clone(&self.storage_gen),
            original_total: self.original_total,
            tail_offset: self.tail_offset,
            tail_bytes: Arc::clone(&self.tail_bytes),
            pos: self.pos,
            buf: Vec::new(),
            buf_start: 0,
            buf_len: 0,
            buf_gen: 0,
            max_read_pos: Arc::clone(&self.max_read_pos),
            allow_gap_zeros: Arc::clone(&self.allow_gap_zeros),
        }
    }
}

impl OverlayReader {
    pub fn new(
        storage: Arc<Mutex<MultiVolumeStorage>>,
        tail_offset: u64,
        tail_bytes: Vec<u8>,
    ) -> Self {
        let (original_total, storage_gen) = {
            let st = storage.lock().unwrap();
            (st.original_total(), st.generation_handle())
        };
        Self {
            storage,
            storage_gen,
            original_total,
            tail_offset,
            tail_bytes: Arc::new(tail_bytes),
            pos: 0,
            buf: Vec::new(),
            buf_start: 0,
            buf_len: 0,
            buf_gen: 0,
            max_read_pos: Arc::new(Mutex::new(0)),
            allow_gap_zeros: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn gap_zeros_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.allow_gap_zeros)
    }

    pub fn without_tail(storage: Arc<Mutex<MultiVolumeStorage>>) -> Self {
        let original_total = storage.lock().unwrap().original_total();
        Self::new(storage, original_total, Vec::new())
    }

    pub fn storage(&self) -> &Arc<Mutex<MultiVolumeStorage>> {
        &self.storage
    }

    pub fn max_read_pos(&self) -> u64 {
        *self.max_read_pos.lock().unwrap()
    }

    pub fn reset_max_read_pos(&self, val: u64) {
        *self.max_read_pos.lock().unwrap() = val;
    }

    pub fn pos(&self) -> u64 {
        self.pos
    }
}

impl Read for OverlayReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.original_total {
            return Ok(0);
        }
        // Serve tail region from in-memory sidecar.
        if self.pos >= self.tail_offset {
            let rel = (self.pos - self.tail_offset) as usize;
            if rel >= self.tail_bytes.len() {
                return Ok(0);
            }
            let n = buf.len().min(self.tail_bytes.len() - rel);
            buf[..n].copy_from_slice(&self.tail_bytes[rel..rel + n]);
            self.pos += n as u64;
            return Ok(n);
        }
        // Serve body region via 1 MiB read-ahead cache, stopping before tail_offset.
        let cur_gen = self.storage_gen.load(Ordering::Acquire);
        if self.buf_gen != cur_gen {
            self.buf_len = 0;
        }
        let body_limit = (self.tail_offset - self.pos) as usize;
        let want = buf.len().min(body_limit);

        if self.pos >= self.buf_start && self.pos < self.buf_start + self.buf_len as u64 {
            let rel = (self.pos - self.buf_start) as usize;
            let n = want.min(self.buf_len - rel);
            buf[..n].copy_from_slice(&self.buf[rel..rel + n]);
            self.pos += n as u64;
            let mut m = self.max_read_pos.lock().unwrap();
            if self.pos > *m {
                *m = self.pos;
            }
            return Ok(n);
        }

        // Large direct read (>= 1 MiB) bypasses double-copying through the cache.
        if want >= OVERLAY_READAHEAD_BYTES {
            let (n, logical) = {
                let mut st = self.storage.lock().unwrap();
                let n = st.read_at(self.pos, &mut buf[..want])?;
                (n, st.logical_len())
            };
            if n == 0 && self.pos >= logical {
                if self.allow_gap_zeros.load(Ordering::Acquire) {
                    let z = buf.len().min((self.tail_offset - self.pos) as usize);
                    buf[..z].fill(0);
                    self.pos += z as u64;
                    return Ok(z);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "attempted to read already-truncated region at offset {} (logical_len={})",
                        self.pos, logical
                    ),
                ));
            }
            self.pos += n as u64;
            let mut m = self.max_read_pos.lock().unwrap();
            if self.pos > *m {
                *m = self.pos;
            }
            return Ok(n);
        }

        // Refill read-ahead buffer from `self.pos`.
        if self.buf.len() < OVERLAY_READAHEAD_BYTES {
            self.buf.resize(OVERLAY_READAHEAD_BYTES, 0);
        }
        let refill_want = OVERLAY_READAHEAD_BYTES.min(body_limit);
        let (filled, logical, gen_after) = {
            let mut st = self.storage.lock().unwrap();
            let n = st.read_at(self.pos, &mut self.buf[..refill_want])?;
            (n, st.logical_len(), st.generation.load(Ordering::Acquire))
        };
        if filled == 0 {
            if self.pos >= logical {
                if self.allow_gap_zeros.load(Ordering::Acquire) {
                    let z = buf.len().min((self.tail_offset - self.pos) as usize);
                    buf[..z].fill(0);
                    self.pos += z as u64;
                    return Ok(z);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "attempted to read already-truncated region at offset {} (logical_len={})",
                        self.pos, logical
                    ),
                ));
            }
            return Ok(0);
        }
        self.buf_start = self.pos;
        self.buf_len = filled;
        self.buf_gen = gen_after;

        let n = want.min(filled);
        buf[..n].copy_from_slice(&self.buf[..n]);
        self.pos += n as u64;
        {
            let mut m = self.max_read_pos.lock().unwrap();
            if self.pos > *m {
                *m = self.pos;
            }
        }
        Ok(n)
    }
}

impl Seek for OverlayReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next: i128 = match style {
            SeekFrom::Start(o) => o as i128,
            SeekFrom::End(d) => self.original_total as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative position",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

/// Forward-only reader over `MultiVolumeStorage` that tracks exact consumed bytes
/// and exposes a helper to punch holes behind the read cursor.
pub struct PunchTrackingReader {
    storage: Arc<Mutex<MultiVolumeStorage>>,
    pos: u64,
    total: u64,
    consumed: Arc<Mutex<u64>>,
}

impl PunchTrackingReader {
    pub fn new(storage: Arc<Mutex<MultiVolumeStorage>>) -> Self {
        let total = storage.lock().unwrap().original_total();
        Self {
            storage,
            pos: 0,
            total,
            consumed: Arc::new(Mutex::new(0)),
        }
    }

    pub fn consumed_handle(&self) -> Arc<Mutex<u64>> {
        Arc::clone(&self.consumed)
    }

    pub fn storage(&self) -> &Arc<Mutex<MultiVolumeStorage>> {
        &self.storage
    }
}

impl Read for PunchTrackingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.total {
            return Ok(0);
        }
        let n = self.storage.lock().unwrap().read_at(self.pos, buf)?;
        self.pos += n as u64;
        *self.consumed.lock().unwrap() = self.pos;
        Ok(n)
    }
}
