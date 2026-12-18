pub mod error;
pub mod format;
pub mod formats;
pub mod fs_ops;
pub mod journal;
pub mod path_safe;
pub mod plan;
pub mod reader;
pub mod verify;

use std::path::Path;

use error::{Result, MeltzipError};
use format::{ArchiveFormat, detect_format, discover_volumes};
use formats::{DEFAULT_PUNCH_CHUNK_BYTES, ExtractOptions, ExtractOutcome};
use fs_ops::{query_volume_info, same_volume};
use journal::{Journal, journal_path};
use plan::{
    ArchiveReport, EntrySummary, ExtractionStrategy, PendingResumeInfo, SOLID_BLOCK_SCAN_THRESHOLD,
};

#[derive(Debug, Clone)]
pub struct CheckOptions {
    pub password: Option<String>,
    pub punch_chunk_bytes: u64,
    pub solid_block_scan_threshold: u64,
}

impl Default for CheckOptions {
    fn default() -> Self {
        Self {
            password: None,
            punch_chunk_bytes: DEFAULT_PUNCH_CHUNK_BYTES,
            solid_block_scan_threshold: SOLID_BLOCK_SCAN_THRESHOLD,
        }
    }
}

/// Inspect an archive without modifying it and report peak storage, strategy,
/// pending resume journal state, and (for large 7z solid blocks) LZMA2 restart points.
pub fn check_archive(
    archive_path: &Path,
    output_dir: &Path,
    opts: &CheckOptions,
) -> Result<ArchiveReport> {
    if let Some(j) = find_pending_journal(archive_path)? {
        return build_pending_journal_report(&j, output_dir);
    }

    let volumes = discover_volumes(archive_path)?;
    if volumes.is_empty() || !volumes[0].exists() {
        return Err(MeltzipError::NotFound(archive_path.to_path_buf()));
    }
    let format = detect_format(&volumes[0])?;
    let mut report = match format {
        ArchiveFormat::Zip => formats::zip::check(&volumes, output_dir, opts.punch_chunk_bytes),
        ArchiveFormat::SevenZ => formats::sevenz::check(
            &volumes,
            output_dir,
            &opts.password,
            opts.solid_block_scan_threshold,
        ),
        f if f.is_tar_family() => formats::tar::check(&volumes, f, output_dir),
        f if f.is_rar_family() => formats::rar::check(&volumes, f, output_dir, &opts.password),
        _ => Err(MeltzipError::UnsupportedFormat(archive_path.to_path_buf())),
    }?;

    if !report.same_volume_as_output {
        report.warnings.push(format!(
            "Archive ({}) and output ({}) are on different volumes; `meltzip` will still shrink \
             and delete the source archive on {} as it extracts.",
            report.source_volume.volume_root,
            report.output_volume.volume_root,
            report.source_volume.volume_root
        ));
    }

    Ok(report)
}

/// List entries inside an archive without modifying it.
pub fn list_archive(archive_path: &Path, password: &Option<String>) -> Result<Vec<EntrySummary>> {
    let volumes = discover_volumes(archive_path)?;
    if volumes.is_empty() || !volumes[0].exists() {
        return Err(MeltzipError::NotFound(archive_path.to_path_buf()));
    }
    let format = detect_format(&volumes[0])?;
    match format {
        ArchiveFormat::Zip => formats::zip::list(&volumes),
        ArchiveFormat::SevenZ => formats::sevenz::list(&volumes, password),
        f if f.is_tar_family() => formats::tar::list(&volumes, f),
        f if f.is_rar_family() => formats::rar::list(&volumes, password),
        _ => Err(MeltzipError::UnsupportedFormat(archive_path.to_path_buf())),
    }
}

/// Extract an archive **in place**, shrinking/deleting the source archive progressively
/// as files are safely flushed and verified. Automatically resumes if a matching
/// `.meltzip-journal` sidecar is present.
pub fn extract_archive(archive_path: &Path, options: &ExtractOptions) -> Result<ExtractOutcome> {
    let (volumes, format, existing_journal) = if let Some(j) = find_pending_journal(archive_path)? {
        (j.volumes.clone(), j.format, Some(j))
    } else {
        let vols = discover_volumes(archive_path)?;
        if vols.is_empty() {
            return Err(MeltzipError::NotFound(archive_path.to_path_buf()));
        }
        let fmt = detect_format(&vols[0])?;
        (vols, fmt, None)
    };

    match format {
        ArchiveFormat::Zip => formats::zip::extract(volumes, existing_journal, options),
        ArchiveFormat::SevenZ => formats::sevenz::extract(volumes, existing_journal, options),
        f if f.is_tar_family() => formats::tar::extract(volumes, f, existing_journal, options),
        f if f.is_rar_family() => formats::rar::extract(volumes, f, existing_journal, options),
        _ => Err(MeltzipError::UnsupportedFormat(archive_path.to_path_buf())),
    }
}

fn find_pending_journal(archive_path: &Path) -> Result<Option<Journal>> {
    let direct_j = journal_path(archive_path);
    if direct_j.exists() {
        return Ok(Some(Journal::load(&direct_j)?));
    }
    if let Ok(vols) = discover_volumes(archive_path)
        && let Some(primary) = vols.first()
    {
        let primary_j = journal_path(primary);
        if primary_j.exists() {
            return Ok(Some(Journal::load(&primary_j)?));
        }
    }
    Ok(None)
}

fn build_pending_journal_report(j: &Journal, output_dir: &Path) -> Result<ArchiveReport> {
    let primary = j
        .volumes
        .first()
        .cloned()
        .unwrap_or_else(|| j.output_dir.clone());
    let probe_src = if primary.exists() {
        primary.as_path()
    } else {
        primary.parent().unwrap_or_else(|| Path::new("."))
    };
    let source_volume = query_volume_info(probe_src)?;
    let output_volume =
        query_volume_info(&j.output_dir).or_else(|_| query_volume_info(output_dir))?;
    let on_same_vol = same_volume(probe_src, &j.output_dir);
    let punched_bytes: u64 = j
        .punched_ranges
        .iter()
        .map(|r| r.end.saturating_sub(r.start))
        .sum();
    let can_resume = !j.non_resumable_punched;

    let mut warnings = Vec::new();
    if can_resume {
        warnings.push(format!(
            "Pending journal found: {} unit(s) completed, {} bytes remaining. \
             Re-run `meltzip extract \"{}\" -o \"{}\"` to resume.",
            j.completed.len(),
            j.truncated_to,
            primary.display(),
            j.output_dir.display()
        ));
    } else {
        warnings.push(
            "Pending journal indicates non-resumable hole-punching already occurred; \
             this archive cannot be safely resumed."
                .to_string(),
        );
    }

    let strategy = if j.format.is_tar_family() {
        if source_volume.supports_sparse {
            ExtractionStrategy::ForwardHolePunch
        } else {
            ExtractionStrategy::ForwardStandard
        }
    } else if punched_bytes > 0 {
        ExtractionStrategy::ReverseTruncateWithHolePunch
    } else {
        ExtractionStrategy::ReverseTruncate
    };

    Ok(ArchiveReport {
        archive: primary,
        volumes: j.volumes.clone(),
        format: j.format,
        archive_size: j.original_total_size,
        entry_count: j.completed.len(),
        file_count: j.completed_files.len(),
        dir_count: 0,
        total_uncompressed_size: None,
        is_solid: j.active_7z_restart.is_some(),
        strategy,
        same_volume_as_output: on_same_vol,
        source_volume,
        output_volume,
        estimated_extra_bytes_needed: None,
        estimated_peak_total_bytes: None,
        fits: None,
        resumable: can_resume,
        has_pending_journal: true,
        pending_resume: Some(PendingResumeInfo {
            completed_units: j.completed.len(),
            completed_files: j.completed_files.len(),
            remaining_bytes: j.truncated_to,
            original_total_bytes: j.original_total_size,
            punched_bytes,
            output_dir: j.output_dir.clone(),
            can_resume,
            damaged_so_far: j.damaged.len(),
        }),
        solid_blocks: Vec::new(),
        warnings,
    })
}
