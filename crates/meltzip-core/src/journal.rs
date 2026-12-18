use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, MeltzipError};
use crate::format::ArchiveFormat;
use crate::fs_ops::atomic_write_opt;
use crate::path_safe::append_suffix;
use crate::verify::hash_file_prefix;

pub const JOURNAL_VERSION: u32 = 1;
pub const FINGERPRINT_BYTES: usize = 64 * 1024;
pub const SMALL_FINGERPRINT_BYTES: usize = 4 * 1024;
pub const TINY_FINGERPRINT_BYTES: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DamagedEntryRecord {
    pub index: usize,
    pub name: String,
    pub saved_as: Option<String>,
    pub reason: String,
}

/// State persisted for a single huge uncompressed entry being extracted with mid-entry hole-punching.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InProgressStoredEntry {
    pub entry_index: usize,
    pub name: String,
    pub bytes_written: u64,
    pub punched_up_to: u64,
    /// Full BLAKE3 hex hash saved right before renaming `.meltzip-part` -> `dest`.
    /// If a crash happens after rename (while the archive payload was already hole-punched),
    /// resume verifies `dest` against this hash instead of re-reading punched zeros.
    #[serde(default)]
    pub expected_hash: Option<String>,
}

/// Last committed LZMA2 dictionary-reset restart point inside a large 7z solid block.
/// Allows lossless resume even after earlier chunks of the solid block were hole-punched.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SevenZRestartState {
    pub block_index: usize,
    pub packed_offset: u64,
    pub unpacked_offset: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Journal {
    pub version: u32,
    pub format: ArchiveFormat,
    /// Ordered paths of the archive volumes (1 element for single-file archives).
    pub volumes: Vec<PathBuf>,
    /// Original byte length of each volume before any truncation.
    pub original_volume_sizes: Vec<u64>,
    /// Combined original length across all volumes.
    pub original_total_size: u64,
    /// Destination directory where files are extracted.
    pub output_dir: PathBuf,
    /// BLAKE3 hex hash of the untouched first bytes (up to `fingerprint_len`) of volume 0.
    pub prefix_hash: String,
    pub prefix_len: usize,
    /// Smaller fallback prefix hashes so validation still works when `< 64 KiB` remains.
    #[serde(default)]
    pub small_prefix_hash: Option<String>,
    #[serde(default)]
    pub small_prefix_len: usize,
    #[serde(default)]
    pub tiny_prefix_hash: Option<String>,
    #[serde(default)]
    pub tiny_prefix_len: usize,
    /// Offset where the saved tail sidecar begins (for ZIP/7z). `None` for RAR cached headers / TAR.
    pub tail_offset: Option<u64>,
    /// Current logical total length after reverse truncation (starts at `original_total_size`).
    pub truncated_to: u64,
    /// Byte ranges punched via sparse hole-punching (forward / mid-entry).
    #[serde(default)]
    pub punched_ranges: Vec<ByteRange>,
    /// Highest offset punched forward (for streaming formats).
    #[serde(default)]
    pub punched_up_to: u64,
    /// Whether forward non-resumable hole-punching has already occurred (e.g. inside `.tar.gz`).
    #[serde(default)]
    pub non_resumable_punched: bool,
    /// Completed entry indices (or block indices for 7z).
    #[serde(default)]
    pub completed: BTreeSet<usize>,
    /// Completed individual entry indices inside a partially-completed 7z solid block.
    #[serde(default)]
    pub completed_files: BTreeSet<usize>,
    /// Optional in-progress uncompressed entry for mid-file resume.
    #[serde(default)]
    pub in_progress_stored: Option<InProgressStoredEntry>,
    /// Optional LZMA2 restart point for mid-solid-block 7z resume after hole-punching.
    #[serde(default)]
    pub active_7z_restart: Option<SevenZRestartState>,
    /// Damaged entries skipped under `--skip-damaged`.
    #[serde(default)]
    pub damaged: Vec<DamagedEntryRecord>,
}

pub fn journal_path(primary_archive: &Path) -> PathBuf {
    append_suffix(primary_archive, ".meltzip-journal")
}

pub fn tail_path(primary_archive: &Path) -> PathBuf {
    append_suffix(primary_archive, ".meltzip-tail")
}

impl Journal {
    pub fn new(
        format: ArchiveFormat,
        volumes: Vec<PathBuf>,
        original_volume_sizes: Vec<u64>,
        output_dir: PathBuf,
        tail_offset: Option<u64>,
    ) -> Result<Self> {
        let primary = &volumes[0];
        let (prefix_hash, prefix_len) = hash_file_prefix(primary, FINGERPRINT_BYTES)?;
        let (small_hash, small_len) = hash_file_prefix(primary, SMALL_FINGERPRINT_BYTES)?;
        let (tiny_hash, tiny_len) = hash_file_prefix(primary, TINY_FINGERPRINT_BYTES)?;
        let original_total_size: u64 = original_volume_sizes.iter().sum();
        Ok(Self {
            version: JOURNAL_VERSION,
            format,
            volumes,
            original_volume_sizes,
            original_total_size,
            output_dir,
            prefix_hash,
            prefix_len,
            small_prefix_hash: Some(small_hash),
            small_prefix_len: small_len,
            tiny_prefix_hash: Some(tiny_hash),
            tiny_prefix_len: tiny_len,
            tail_offset,
            truncated_to: original_total_size,
            punched_ranges: Vec::new(),
            punched_up_to: 0,
            non_resumable_punched: false,
            completed: BTreeSet::new(),
            completed_files: BTreeSet::new(),
            in_progress_stored: None,
            active_7z_restart: None,
            damaged: Vec::new(),
        })
    }

    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path)?;
        let j: Self = serde_json::from_slice(&data)?;
        if j.version != JOURNAL_VERSION {
            return Err(MeltzipError::ResumeMismatch(format!(
                "unsupported journal version {} (expected {})",
                j.version, JOURNAL_VERSION
            )));
        }
        Ok(j)
    }

    pub fn save_opt(&self, path: &Path, fsync: bool) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        atomic_write_opt(path, &bytes, fsync)?;
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_opt(path, true)
    }

    /// Validate that the remaining archive prefix still matches the journal fingerprint
    /// (unless the prefix itself was already punched or truncated away).
    pub fn validate_prefix(&self, primary_archive: &Path) -> Result<()> {
        if self.non_resumable_punched {
            return Err(MeltzipError::ResumeMismatch(
                "previous run punched holes inside a non-resumable compressed stream; \
                 the archive cannot be safely resumed"
                    .to_string(),
            ));
        }
        if !primary_archive.exists() {
            if self.truncated_to == 0 {
                return Ok(());
            }
            return Err(MeltzipError::ResumeMismatch(format!(
                "archive {} is missing while {} bytes remain unprocessed",
                primary_archive.display(),
                self.truncated_to
            )));
        }
        let current_len = std::fs::metadata(primary_archive)?.len();
        let avail_len = (current_len as usize).min(self.truncated_to as usize);

        // Pick the largest saved fingerprint whose window has not been truncated or punched.
        let candidates: [(usize, Option<&str>); 3] = [
            (self.prefix_len, Some(self.prefix_hash.as_str())),
            (self.small_prefix_len, self.small_prefix_hash.as_deref()),
            (self.tiny_prefix_len, self.tiny_prefix_hash.as_deref()),
        ];

        for (win_len, expected_opt) in candidates {
            let Some(expected) = expected_opt else {
                continue;
            };
            if win_len == 0 || avail_len < win_len {
                continue;
            }
            let untouched = !self
                .punched_ranges
                .iter()
                .any(|r| r.start < win_len as u64 && r.end > r.start)
                && self.punched_up_to == 0;
            if untouched {
                let (actual, _) = hash_file_prefix(primary_archive, win_len)?;
                if actual != expected {
                    return Err(MeltzipError::ResumeMismatch(format!(
                        "archive prefix hash ({win_len} bytes) does not match journal \
                         (file was replaced or modified)"
                    )));
                }
                break;
            }
        }
        Ok(())
    }

    /// Ensure the caller's `--output` matches the original `output_dir` stored in the journal.
    pub fn validate_output_dir(&self, requested: &Path) -> Result<()> {
        let a = crate::path_safe::normalize_for_compare(&self.output_dir);
        let b = crate::path_safe::normalize_for_compare(requested);
        if a != b {
            return Err(MeltzipError::ResumeMismatch(format!(
                "output directory mismatch: previous run extracted to '{}', but '{}' was requested. \
                 Pass `-o \"{}\"` to safely resume into the original destination.",
                self.output_dir.display(),
                requested.display(),
                self.output_dir.display()
            )));
        }
        Ok(())
    }
}

/// Remove journal and tail sidecars if present.
pub fn cleanup_sidecars(primary_archive: &Path) {
    let _ = crate::fs_ops::remove_file_retry(&tail_path(primary_archive));
    let _ = crate::fs_ops::remove_file_retry(&journal_path(primary_archive));
}
