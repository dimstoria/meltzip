use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::format::ArchiveFormat;
use crate::fs_ops::VolumeInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionStrategy {
    /// Extract from back to front and truncate the tail (`SetEndOfFile`).
    /// Works on all filesystems including FAT32/exFAT; fully crash-resumable.
    ReverseTruncate,
    /// Extract from back to front, plus mid-entry NTFS hole-punching for huge entries.
    ReverseTruncateWithHolePunch,
    /// Extract forward and punch sparse holes (`FSCTL_SET_ZERO_DATA`) behind the reader.
    ForwardHolePunch,
    /// Forward extraction without hole-punching (filesystem does not support sparse files).
    ForwardStandard,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntrySummary {
    pub index: usize,
    pub name: String,
    pub is_dir: bool,
    pub uncompressed_size: Option<u64>,
    pub compressed_size: Option<u64>,
    pub encrypted: bool,
    pub method: String,
}

/// Details about a large 7z solid block and any LZMA2 dictionary-reset restart points.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SolidBlockReport {
    pub block_index: usize,
    pub file_count: usize,
    pub packed_offset: u64,
    pub packed_size: u64,
    pub unpacked_size: u64,
    pub codec: String,
    /// Number of LZMA2 dictionary-reset points found (including offset 0).
    pub restart_points: Option<usize>,
    /// True if block can free space progressively during extraction via restart points + hole-punch.
    pub supports_progressive_free: bool,
}

/// Summary of an interrupted extraction discovered via `.meltzip-journal`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingResumeInfo {
    pub completed_units: usize,
    pub completed_files: usize,
    pub remaining_bytes: u64,
    pub original_total_bytes: u64,
    pub punched_bytes: u64,
    pub output_dir: PathBuf,
    pub can_resume: bool,
    pub damaged_so_far: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveReport {
    pub archive: PathBuf,
    pub volumes: Vec<PathBuf>,
    pub format: ArchiveFormat,
    pub archive_size: u64,
    pub entry_count: usize,
    pub file_count: usize,
    pub dir_count: usize,
    pub total_uncompressed_size: Option<u64>,
    pub is_solid: bool,
    pub strategy: ExtractionStrategy,
    pub same_volume_as_output: bool,
    pub source_volume: VolumeInfo,
    pub output_volume: VolumeInfo,
    /// Estimated additional free bytes needed beyond the existing archive on the target volume.
    pub estimated_extra_bytes_needed: Option<u64>,
    /// Estimated peak total bytes (remaining archive + extracted output) if same volume.
    pub estimated_peak_total_bytes: Option<u64>,
    /// Whether the extraction is expected to fit right now (with a small safety margin).
    pub fits: Option<bool>,
    /// Whether an interrupted run can be safely resumed mid-archive.
    pub resumable: bool,
    /// Whether a `.meltzip-journal` already exists for this archive.
    pub has_pending_journal: bool,
    #[serde(default)]
    pub pending_resume: Option<PendingResumeInfo>,
    #[serde(default)]
    pub solid_blocks: Vec<SolidBlockReport>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Default threshold for reporting & scanning 7z solid-block restart points (512 MiB).
pub const SOLID_BLOCK_SCAN_THRESHOLD: u64 = 512 * 1024 * 1024;
