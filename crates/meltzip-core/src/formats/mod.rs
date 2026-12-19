pub mod rar;
pub mod sevenz;
pub mod tar;
pub mod zip;

use std::fs::OpenOptions;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::error::{Result, MeltzipError};
use crate::format::ArchiveFormat;
use crate::fs_ops::{atomic_write, remove_file_retry, rename_retry, win_long_path};
use crate::journal::{DamagedEntryRecord, journal_path, tail_path};
use crate::path_safe::{append_suffix, normalize_for_compare};
use crate::plan::{ExtractionStrategy, SOLID_BLOCK_SCAN_THRESHOLD};
use crate::verify::{HashingWriter, hash_whole_file, verify_file_on_disk};

pub const DEFAULT_PUNCH_CHUNK_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB
/// Entries at or above this size commit the journal and truncate immediately.
/// Smaller entries are batched up to `JOURNAL_BATCH_FILES` / `JOURNAL_BATCH_BYTES`
/// so archives with tens of thousands of tiny files avoid thousands of fsync+rename cycles.
pub const IMMEDIATE_COMMIT_ENTRY_BYTES: u64 = 64 * 1024; // 64 KiB
pub const JOURNAL_BATCH_FILES: usize = 256;
pub const JOURNAL_BATCH_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB
const COPY_BUF_SIZE: usize = 1024 * 1024; // 1 MiB streaming/write buffer
/// Minimum byte increment before emitting `ProgressEvent::BytesProgress` (keeps hot loops fast).
pub const PROGRESS_BYTE_INTERVAL: u64 = 2 * 1024 * 1024; // 2 MiB
/// Cap speculative NTFS pre-allocation so a lying header (zip bomb) cannot claim terabytes.
const MAX_PREALLOC_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OverwritePolicy {
    /// Fail if the destination file already exists (safe default).
    /// When resuming after a crash, an existing file with the exact same BLAKE3 hash is accepted.
    #[default]
    Error,
    /// Keep existing destination files untouched and skip extracting those entries.
    Skip,
    /// Atomically replace existing destination files.
    Overwrite,
}

#[derive(Debug, Clone)]
pub enum ProgressEvent {
    Started {
        format: ArchiveFormat,
        strategy: ExtractionStrategy,
        total_entries: Option<usize>,
        total_bytes: Option<u64>,
        resumed: bool,
    },
    EntryDone {
        name: String,
        bytes_written: u64,
        entries_done: usize,
        total_freed: u64,
    },
    EntrySkipped {
        name: String,
        reason: &'static str,
    },
    EntryDamaged {
        name: String,
        saved_as: Option<String>,
        reason: String,
    },
    SpaceFreed {
        freed_delta: u64,
        total_freed: u64,
        via: &'static str,
    },
    /// Incremental decompressed/written byte count emitted during entry streaming
    /// (batched in ~2 MiB chunks plus a final remainder per entry).
    BytesProgress {
        delta: u64,
    },
}

/// Low-overhead batched reporter for [`ProgressEvent::BytesProgress`].
pub struct ByteProgressReporter<'a> {
    options: &'a ExtractOptions,
    pending: u64,
    active: bool,
}

impl<'a> ByteProgressReporter<'a> {
    #[inline]
    pub fn new(options: &'a ExtractOptions) -> Self {
        Self {
            options,
            pending: 0,
            active: options.on_progress.is_some(),
        }
    }

    #[inline]
    pub fn add(&mut self, bytes: u64) {
        if !self.active {
            return;
        }
        self.pending = self.pending.saturating_add(bytes);
        if self.pending >= PROGRESS_BYTE_INTERVAL {
            let delta = self.pending;
            self.pending = 0;
            self.options.emit(ProgressEvent::BytesProgress { delta });
        }
    }

    #[inline]
    pub fn flush(&mut self) {
        if self.active && self.pending > 0 {
            let delta = self.pending;
            self.pending = 0;
            self.options.emit(ProgressEvent::BytesProgress { delta });
        }
    }
}

impl Drop for ByteProgressReporter<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/// `Write` adapter that forwards bytes to `W` while reporting batched byte progress.
pub struct ProgressWriter<'a, W: Write> {
    inner: W,
    reporter: ByteProgressReporter<'a>,
}

impl<'a, W: Write> ProgressWriter<'a, W> {
    pub fn new(inner: W, options: &'a ExtractOptions) -> Self {
        Self {
            inner,
            reporter: ByteProgressReporter::new(options),
        }
    }

    pub fn into_inner(mut self) -> W {
        self.reporter.flush();
        self.inner
    }
}

impl<W: Write> Write for ProgressWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.reporter.add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub type ProgressCallback = Arc<dyn Fn(&ProgressEvent) + Send + Sync>;
pub type CheckpointHook = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

#[derive(Clone)]
pub struct ExtractOptions {
    pub output_dir: PathBuf,
    pub password: Option<String>,
    pub skip_damaged: bool,
    pub verify: bool,
    /// If true (default), call `sync_all()` (`FlushFileBuffers`) on extracted files and journals
    /// before truncating the archive (protects against sudden power loss).
    /// If false (`--fast`), rely on OS-cached writes like WinRAR/tar (still safe against Ctrl+C,
    /// app crash, and antivirus quarantine via journal + BLAKE3 read-back verify, and much faster).
    pub fsync: bool,
    pub overwrite: OverwritePolicy,
    pub preserve_mtime: bool,
    pub punch_chunk_bytes: u64,
    pub solid_block_scan_threshold: u64,
    pub threads: u32,
    pub force: bool,
    /// If true, delete the source archive and sidecars once extraction finishes (default: true).
    pub remove_archive_on_finish: bool,
    /// Optional cooperative cancellation flag (set by Ctrl+C handler).
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub on_progress: Option<ProgressCallback>,
    /// Optional hook invoked at deterministic safety points (used by crash/AV tests).
    pub on_checkpoint: Option<CheckpointHook>,
}

impl ExtractOptions {
    pub fn new(output_dir: impl Into<PathBuf>) -> Self {
        Self {
            output_dir: output_dir.into(),
            password: None,
            skip_damaged: false,
            verify: true,
            fsync: true,
            overwrite: OverwritePolicy::Error,
            preserve_mtime: true,
            punch_chunk_bytes: DEFAULT_PUNCH_CHUNK_BYTES,
            solid_block_scan_threshold: SOLID_BLOCK_SCAN_THRESHOLD,
            threads: 0, // 0 = auto (up to 4 threads)
            force: false,
            remove_archive_on_finish: true,
            cancel_flag: None,
            on_progress: None,
            on_checkpoint: None,
        }
    }

    pub fn emit(&self, event: ProgressEvent) {
        if let Some(cb) = &self.on_progress {
            cb(&event);
        }
    }

    pub fn checkpoint(&self, label: &str) -> Result<()> {
        if let Some(flag) = &self.cancel_flag
            && flag.load(Ordering::Acquire)
        {
            return Err(MeltzipError::Interrupted(
                "cancelled by user (Ctrl+C); progress saved — re-run `meltzip extract` to resume"
                    .to_string(),
            ));
        }
        if let Some(hook) = &self.on_checkpoint {
            hook(label)?;
        }
        Ok(())
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Acquire))
    }

    pub fn effective_threads(&self) -> usize {
        if self.threads == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 4)
        } else {
            (self.threads as usize).clamp(1, 32)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractOutcome {
    pub format: ArchiveFormat,
    pub strategy: ExtractionStrategy,
    pub files_extracted: usize,
    pub files_skipped: usize,
    pub dirs_created: usize,
    pub bytes_written: u64,
    pub bytes_freed_truncate: u64,
    pub bytes_freed_punch: u64,
    pub original_archive_size: u64,
    pub resumed: bool,
    pub damaged: Vec<DamagedEntryRecord>,
    pub damaged_log_path: Option<PathBuf>,
}

pub enum StreamWriteResult {
    Ok {
        bytes_written: u64,
        hash: [u8; 32],
    },
    Skipped,
    Damaged {
        bytes_written: u64,
        saved_as: Option<String>,
        reason: String,
    },
}

/// Build the normalized list of paths that no archive entry may ever overwrite
/// (every archive volume, plus the `.meltzip-journal` and `.meltzip-tail` sidecars).
pub fn build_protected_keys(volumes: &[PathBuf]) -> Vec<String> {
    let mut keys: Vec<String> = volumes.iter().map(|p| normalize_for_compare(p)).collect();
    if let Some(primary) = volumes.first() {
        keys.push(normalize_for_compare(&journal_path(primary)));
        keys.push(normalize_for_compare(&tail_path(primary)));
    }
    keys
}

/// Check overwrite policy *before* decoding an entry.
/// Returns `Ok(true)` if the entry should be skipped, `Ok(false)` to proceed, or `Err(AlreadyExists)`.
pub fn check_pre_overwrite(dest: &Path, options: &ExtractOptions, resumed: bool) -> Result<bool> {
    let lp = win_long_path(dest);
    if !lp.exists() {
        return Ok(false);
    }
    match options.overwrite {
        OverwritePolicy::Overwrite => Ok(false),
        OverwritePolicy::Skip => Ok(true),
        OverwritePolicy::Error => {
            if resumed {
                // During resume, allow proceeding to write `.meltzip-part` and compare BLAKE3
                // against the existing file in `finalize_part_file` in case the previous crash
                // happened right after `rename` before `journal.save()`.
                Ok(false)
            } else {
                Err(MeltzipError::AlreadyExists(dest.to_path_buf()))
            }
        }
    }
}

/// Create directory tree with Windows `\\?\` long-path support.
pub fn create_dir_all_long(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(win_long_path(path))
}

/// Safely write a reader stream to `dest` via a sibling `.meltzip-part` file,
/// syncing to disk, renaming atomically to `dest`, and verifying via read-back BLAKE3
/// before returning.
pub fn extract_reader_to_file<R: Read + ?Sized>(
    reader: &mut R,
    dest: &Path,
    options: &ExtractOptions,
    format_label: &'static str,
    mtime: Option<SystemTime>,
    resumed: bool,
) -> Result<StreamWriteResult> {
    extract_reader_to_file_with_flush_hook(
        reader,
        dest,
        options,
        format_label,
        mtime,
        resumed,
        0,
        |_| Ok(()),
    )
}

/// Variant of [`extract_reader_to_file`] that pre-allocates `expected_size` bytes on NTFS
/// (capped at `MAX_PREALLOC_BYTES` and trimmed on early EOF) to reduce MFT fragmentation.
pub fn extract_reader_to_file_sized<R: Read + ?Sized>(
    reader: &mut R,
    dest: &Path,
    expected_size: u64,
    options: &ExtractOptions,
    format_label: &'static str,
    mtime: Option<SystemTime>,
    resumed: bool,
) -> Result<StreamWriteResult> {
    extract_reader_to_file_inner(
        reader,
        dest,
        Some(expected_size),
        options,
        format_label,
        mtime,
        resumed,
        0,
        |_| Ok(()),
    )
}

/// Same as [`extract_reader_to_file`], plus an optional periodic hook invoked every
/// `flush_interval` bytes after flushing and syncing the `.meltzip-part` file.
#[allow(clippy::too_many_arguments)]
pub fn extract_reader_to_file_with_flush_hook<R, F>(
    reader: &mut R,
    dest: &Path,
    options: &ExtractOptions,
    format_label: &'static str,
    mtime: Option<SystemTime>,
    resumed: bool,
    flush_interval: u64,
    on_chunk_flushed: F,
) -> Result<StreamWriteResult>
where
    R: Read + ?Sized,
    F: FnMut(u64) -> Result<()>,
{
    extract_reader_to_file_inner(
        reader,
        dest,
        None,
        options,
        format_label,
        mtime,
        resumed,
        flush_interval,
        on_chunk_flushed,
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_reader_to_file_inner<R, F>(
    reader: &mut R,
    dest: &Path,
    expected_size: Option<u64>,
    options: &ExtractOptions,
    format_label: &'static str,
    mtime: Option<SystemTime>,
    resumed: bool,
    flush_interval: u64,
    mut on_chunk_flushed: F,
) -> Result<StreamWriteResult>
where
    R: Read + ?Sized,
    F: FnMut(u64) -> Result<()>,
{
    if check_pre_overwrite(dest, options, resumed)? {
        return Ok(StreamWriteResult::Skipped);
    }

    if let Some(parent) = dest.parent() {
        create_dir_all_long(parent)?;
    }

    let part_path = append_suffix(dest, ".meltzip-part");
    let lp_part = win_long_path(&part_path);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&lp_part)?;
    let mut preallocated = 0u64;
    if let Some(sz) = expected_size
        && (64 * 1024..=MAX_PREALLOC_BYTES).contains(&sz)
        && file.set_len(sz).is_ok()
    {
        preallocated = sz;
    }
    let mut writer = HashingWriter::new(BufWriter::with_capacity(COPY_BUF_SIZE, file));
    let mut progress = ByteProgressReporter::new(options);
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut read_err: Option<io::Error> = None;
    let mut since_flush = 0u64;

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                writer.write_all(&buf[..n])?;
                progress.add(n as u64);
                since_flush += n as u64;
                if flush_interval > 0 && since_flush >= flush_interval {
                    progress.flush();
                    writer.flush()?;
                    if options.fsync {
                        writer.inner_mut().get_ref().sync_all()?;
                    }
                    on_chunk_flushed(writer.bytes_written())?;
                    since_flush = 0;
                    options.checkpoint("after_stream_chunk")?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        }
    }

    progress.flush();
    writer.flush()?;
    let (buf_writer, hash, bytes_written) = writer.finish();
    let inner_file = buf_writer
        .into_inner()
        .map_err(|e| MeltzipError::Io(e.into_error()))?;
    if preallocated > bytes_written {
        let _ = inner_file.set_len(bytes_written);
    }
    // Set `mtime` on the already-open handle BEFORE closing so we don't re-open the renamed
    // file for writing (which would trigger a redundant second antivirus scan on Windows).
    if read_err.is_none()
        && options.preserve_mtime
        && let Some(t) = mtime
    {
        let _ = inner_file.set_modified(t);
    }
    if options.fsync {
        inner_file.sync_all()?;
    }
    drop(inner_file);

    if let Some(err) = read_err {
        if options.skip_damaged {
            let damaged_path = append_suffix(dest, ".damaged");
            rename_retry(&part_path, &damaged_path)?;
            return Ok(StreamWriteResult::Damaged {
                bytes_written,
                saved_as: Some(damaged_path.to_string_lossy().into_owned()),
                reason: err.to_string(),
            });
        } else {
            let _ = remove_file_retry(&part_path);
            return Err(MeltzipError::Codec {
                format: format_label,
                message: err.to_string(),
            });
        }
    }

    finalize_part_file(&part_path, dest, bytes_written, &hash, mtime, resumed, options)?;
    Ok(StreamWriteResult::Ok {
        bytes_written,
        hash,
    })
}

/// Rename a synced `.meltzip-part` file to `dest`, optionally preserve `mtime`, and run
/// post-extraction read-back verification. Verification runs *after* renaming and closing
/// so antivirus scanners (e.g. Windows Defender) are caught before archive bytes are truncated.
pub fn finalize_part_file(
    part_path: &Path,
    dest: &Path,
    bytes_written: u64,
    hash: &[u8; 32],
    _mtime: Option<SystemTime>,
    resumed: bool,
    options: &ExtractOptions,
) -> Result<()> {
    let lp_dest = win_long_path(dest);

    if lp_dest.exists() {
        match options.overwrite {
            OverwritePolicy::Skip => {
                let _ = remove_file_retry(part_path);
                return Ok(());
            }
            OverwritePolicy::Error => {
                if resumed
                    && let Ok((existing_hash, existing_len)) = hash_whole_file(dest)
                    && existing_len == bytes_written
                    && &existing_hash == hash
                {
                    // Identical file already landed just before a previous crash; safe to keep.
                    let _ = remove_file_retry(part_path);
                    return Ok(());
                }
                let _ = remove_file_retry(part_path);
                return Err(MeltzipError::AlreadyExists(dest.to_path_buf()));
            }
            OverwritePolicy::Overwrite => {}
        }
    }

    options.checkpoint("before_rename")?;
    rename_retry(part_path, dest)?;
    options.checkpoint("before_verify")?;
    if options.verify {
        verify_file_on_disk(dest, bytes_written, hash)?;
    }
    Ok(())
}

/// Persist `meltzip-damaged-entries.txt` inside `output_dir` when `--skip-damaged` recorded issues.
pub fn write_damaged_log(
    output_dir: &Path,
    damaged: &[DamagedEntryRecord],
) -> Result<Option<PathBuf>> {
    if damaged.is_empty() {
        return Ok(None);
    }
    create_dir_all_long(output_dir)?;
    let log_path = output_dir.join("meltzip-damaged-entries.txt");
    let mut text = String::new();
    text.push_str("# Damaged entries skipped by meltzip (--skip-damaged)\n");
    for rec in damaged {
        let saved = rec.saved_as.as_deref().unwrap_or("<none>");
        text.push_str(&format!(
            "[{}] {} -> {} (reason: {})\n",
            rec.index, rec.name, saved, rec.reason
        ));
    }
    atomic_write(&log_path, text.as_bytes())?;
    Ok(Some(log_path))
}
