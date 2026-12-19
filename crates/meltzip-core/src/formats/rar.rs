use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use unrar_rs::{CachedArchiveHeaders, RarArchive, RarError, ReadSeek, StaticVolumeProvider};

use crate::error::{Result, MeltzipError};
use crate::format::ArchiveFormat;
use crate::formats::{
    ExtractOptions, ExtractOutcome, OverwritePolicy, ProgressEvent, build_protected_keys,
    check_pre_overwrite, create_dir_all_long, finalize_part_file, write_damaged_log,
};
use crate::fs_ops::{
    SPARSE_ALIGN_BYTES, align_down, atomic_write, mark_sparse, open_archive_rw, open_sequential_ro,
    punch_hole_aligned, query_volume_info, remove_file_retry, rename_retry, same_volume,
    truncate_and_sync, win_long_path,
};
use crate::journal::{DamagedEntryRecord, Journal, cleanup_sidecars, journal_path, tail_path};
use crate::path_safe::{append_suffix, check_not_protected, normalize_for_compare, safe_join};
use crate::plan::{ArchiveReport, EntrySummary, ExtractionStrategy};
use crate::verify::HashingWriter;

const SAFETY_MARGIN_BYTES: u64 = 16 * 1024 * 1024;
const COPY_BUF_SIZE: usize = 1024 * 1024;

#[derive(Debug, Clone)]
struct RarMemberMeta {
    name: String,
    is_dir: bool,
    is_redirection: bool,
    segments: Vec<(usize, u64, u64)>,
    unpacked_size: u64,
    mtime: Option<SystemTime>,
}

fn extract_member_meta(cached: &CachedArchiveHeaders) -> Vec<RarMemberMeta> {
    cached
        .members
        .iter()
        .map(|m| RarMemberMeta {
            name: m.name.clone(),
            is_dir: m.is_directory,
            is_redirection: m.redirection_type.is_some(),
            segments: m
                .segments
                .iter()
                .map(|s| (s.volume_index, s.data_offset, s.data_size))
                .collect(),
            unpacked_size: m.unpacked_size.unwrap_or(0),
            mtime: m
                .mtime_ns
                .filter(|&ns| ns > 0)
                .and_then(|ns| UNIX_EPOCH.checked_add(Duration::from_nanos(ns))),
        })
        .collect()
}

/// Open a single- or multi-volume RAR archive, passing the password to volume 0 first so
/// multi-volume archives with encrypted headers (`-hp`) decrypt cleanly.
fn open_rar_from_readers(
    mut readers: Vec<Box<dyn ReadSeek>>,
    password: &Option<String>,
) -> Result<RarArchive> {
    if readers.is_empty() {
        return Err(MeltzipError::InvalidArchive("no RAR volumes provided".to_string()));
    }
    let first = readers.remove(0);
    let mut archive = if let Some(pw) = password {
        RarArchive::open_with_password(first, pw)
    } else {
        RarArchive::open(first)
    }
    .map_err(|e| map_rar_err(e, "open volume 0"))?;

    if let Some(pw) = password {
        archive.set_password(pw);
    }
    for (idx, r) in readers.into_iter().enumerate() {
        archive
            .add_volume(idx + 1, r)
            .map_err(|e| map_rar_err(e, &format!("add volume {}", idx + 1)))?;
    }
    archive.set_verify(true);
    Ok(archive)
}

fn open_rar_readonly(volumes: &[PathBuf], password: &Option<String>) -> Result<RarArchive> {
    let mut readers: Vec<Box<dyn ReadSeek>> = Vec::with_capacity(volumes.len());
    for v in volumes {
        readers.push(Box::new(open_sequential_ro(v)?));
    }
    open_rar_from_readers(readers, password)
}

pub fn list(volumes: &[PathBuf], password: &Option<String>) -> Result<Vec<EntrySummary>> {
    let archive = open_rar_readonly(volumes, password)?;
    let mut out = Vec::with_capacity(archive.len());
    for (i, m) in archive.entries().enumerate() {
        out.push(EntrySummary {
            index: i,
            name: m.name,
            is_dir: m.is_directory,
            uncompressed_size: m.unpacked_size,
            compressed_size: Some(m.compressed_size),
            encrypted: m.is_encrypted,
            method: format!("{:?}", m.compression.method),
        });
    }
    Ok(out)
}

pub fn check(
    volumes: &[PathBuf],
    format: ArchiveFormat,
    output_dir: &Path,
    password: &Option<String>,
) -> Result<ArchiveReport> {
    let primary = &volumes[0];
    let archive_size: u64 = volumes
        .iter()
        .map(|p| Ok(std::fs::metadata(win_long_path(p))?.len()))
        .collect::<Result<Vec<u64>>>()?
        .into_iter()
        .sum();

    let archive = open_rar_readonly(volumes, password)?;
    let is_solid = archive.is_solid();
    let entries: Vec<_> = archive.entries().collect();
    let file_count = entries.iter().filter(|m| !m.is_directory).count();
    let dir_count = entries.len() - file_count;
    let total_uncompressed: u64 = entries.iter().filter_map(|m| m.unpacked_size).sum();

    let source_volume = query_volume_info(primary)?;
    let output_volume = query_volume_info(output_dir)?;
    let on_same_vol = same_volume(primary, output_dir);

    let mut warnings = Vec::new();
    let (strategy, resumable) = if !is_solid {
        (ExtractionStrategy::ReverseTruncate, true)
    } else if source_volume.supports_sparse {
        warnings.push(
            "Solid RAR archive: extracts forward with NTFS sparse hole-punching. \
             Cannot resume mid-stream if interrupted after hole-punching begins."
                .to_string(),
        );
        (ExtractionStrategy::ForwardHolePunch, false)
    } else {
        warnings.push(format!(
            "Solid RAR on {} (no sparse support): space cannot be freed mid-extraction.",
            source_volume.filesystem
        ));
        (ExtractionStrategy::ForwardStandard, false)
    };

    let (extra_needed, peak_total) = if !is_solid && on_same_vol {
        let cached = archive.export_headers();
        let mut remaining = archive_size;
        let mut written = 0u64;
        let mut peak = archive_size;
        let mut order: Vec<(usize, (usize, u64))> = cached
            .members
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let key = m
                    .segments
                    .iter()
                    .map(|s| (s.volume_index, s.data_offset))
                    .max()
                    .unwrap_or((0, 0));
                (i, key)
            })
            .collect();
        order.sort_by_key(|&(_, k)| k);
        for &(i, _) in order.iter().rev() {
            let m = &entries[i];
            let sz = m.unpacked_size.unwrap_or(0);
            peak = peak.max(remaining.saturating_add(written).saturating_add(sz));
            written = written.saturating_add(sz);
            remaining = remaining.saturating_sub(m.compressed_size);
        }
        (peak.saturating_sub(archive_size), peak)
    } else if on_same_vol && is_solid && source_volume.supports_sparse {
        (
            total_uncompressed.saturating_sub(archive_size),
            total_uncompressed.max(archive_size),
        )
    } else {
        (
            total_uncompressed,
            if on_same_vol {
                archive_size.saturating_add(total_uncompressed)
            } else {
                total_uncompressed
            },
        )
    };

    let fits = output_volume.available_bytes
        >= extra_needed.saturating_add(SAFETY_MARGIN_BYTES.min(archive_size));

    Ok(ArchiveReport {
        archive: primary.clone(),
        volumes: volumes.to_vec(),
        format,
        archive_size,
        entry_count: entries.len(),
        file_count,
        dir_count,
        total_uncompressed_size: Some(total_uncompressed),
        is_solid,
        strategy,
        same_volume_as_output: on_same_vol,
        source_volume,
        output_volume,
        estimated_extra_bytes_needed: Some(extra_needed),
        estimated_peak_total_bytes: Some(peak_total),
        fits: Some(fits),
        resumable,
        has_pending_journal: journal_path(primary).exists(),
        pending_resume: None,
        solid_blocks: Vec::new(),
        warnings,
    })
}

pub fn extract(
    volumes: Vec<PathBuf>,
    format: ArchiveFormat,
    existing_journal: Option<Journal>,
    options: &ExtractOptions,
) -> Result<ExtractOutcome> {
    let primary = volumes[0].clone();
    let j_path = journal_path(&primary);
    let t_path = tail_path(&primary);

    let (mut journal, cached, resumed) = if let Some(j) = existing_journal {
        j.validate_output_dir(&options.output_dir)?;
        j.validate_prefix(&primary)?;
        let raw = std::fs::read(win_long_path(&t_path)).map_err(|e| {
            MeltzipError::ResumeMismatch(format!(
                "missing cached RAR header sidecar {}: {e}",
                t_path.display()
            ))
        })?;
        let cached: CachedArchiveHeaders = serde_json::from_slice(&raw)?;
        (j, cached, true)
    } else {
        let orig_sizes: Vec<u64> = volumes
            .iter()
            .map(|p| Ok(std::fs::metadata(win_long_path(p))?.len()))
            .collect::<Result<_>>()?;
        if !options.force {
            let report = check(&volumes, format, &options.output_dir, &options.password)?;
            if report.fits == Some(false) {
                return Err(MeltzipError::InsufficientSpace {
                    needed: report.estimated_extra_bytes_needed.unwrap_or(report.archive_size),
                    available: report.output_volume.available_bytes,
                    filesystem: report.output_volume.filesystem,
                });
            }
        }
        let protected = build_protected_keys(&volumes);
        let cached = {
            let arch = open_rar_readonly(&volumes, &options.password)?;
            arch.export_headers()
        };
        for m in &cached.members {
            let dest = safe_join(&options.output_dir, &m.name)?;
            check_not_protected(&dest, &protected)?;
            if !m.is_directory
                && m.redirection_type.is_none()
                && options.overwrite == OverwritePolicy::Error
                && win_long_path(&dest).exists()
            {
                return Err(MeltzipError::AlreadyExists(dest));
            }
        }
        let bytes = serde_json::to_vec(&cached)?;
        atomic_write(&t_path, &bytes)?;

        let j = Journal::new(
            format,
            volumes.clone(),
            orig_sizes,
            options.output_dir.clone(),
            None,
        )?;
        j.save(&j_path)?;
        (j, cached, false)
    };

    let protected = build_protected_keys(&journal.volumes);
    for m in &cached.members {
        let dest = safe_join(&options.output_dir, &m.name)?;
        check_not_protected(&dest, &protected)?;
    }
    create_dir_all_long(&options.output_dir)?;

    if !cached.is_solid {
        extract_non_solid_reverse(cached, &mut journal, &j_path, &primary, format, resumed, options)
    } else {
        extract_solid_forward(cached, &mut journal, &j_path, &primary, format, resumed, options)
    }
}

fn extract_non_solid_reverse(
    cached: CachedArchiveHeaders,
    journal: &mut Journal,
    j_path: &Path,
    primary: &Path,
    format: ArchiveFormat,
    resumed: bool,
    options: &ExtractOptions,
) -> Result<ExtractOutcome> {
    let member_meta = extract_member_meta(&cached);
    let total_uncompressed: u64 = member_meta.iter().map(|m| m.unpacked_size).sum();

    let mut order: Vec<usize> = (0..member_meta.len()).collect();
    order.sort_by_key(|&i| {
        member_meta[i]
            .segments
            .iter()
            .map(|&(v, off, _)| (v, off))
            .max()
            .unwrap_or((0, 0))
    });

    let mut seen_paths: HashSet<String> = HashSet::new();
    for (i, m) in member_meta.iter().enumerate() {
        if !m.is_dir && !m.is_redirection && journal.completed.contains(&i) {
            let dest = safe_join(&options.output_dir, &m.name)?;
            seen_paths.insert(normalize_for_compare(&dest));
        }
    }

    let mut archive = if let Some(pw) = &options.password {
        RarArchive::from_cached_headers_with_password(cached, pw.clone())
    } else {
        RarArchive::from_cached_headers(cached)
    };
    archive.set_verify(true);

    let provider = StaticVolumeProvider::from_ordered(journal.volumes.clone());

    options.emit(ProgressEvent::Started {
        format,
        strategy: ExtractionStrategy::ReverseTruncate,
        total_entries: Some(member_meta.len()),
        total_bytes: Some(total_uncompressed),
        resumed,
    });

    let mut files_extracted = 0usize;
    let mut files_skipped = 0usize;
    let mut dirs_created = 0usize;
    let mut bytes_written_total = 0u64;
    let mut bytes_freed_truncate = 0u64;
    let mut entries_done = journal.completed.len();

    let mut vol_lens: Vec<u64> = journal
        .volumes
        .iter()
        .map(|p| std::fs::metadata(win_long_path(p)).map(|m| m.len()).unwrap_or(0))
        .collect();

    for &idx in order.iter().rev() {
        options.checkpoint("before_entry")?;
        if journal.completed.contains(&idx) {
            continue;
        }
        let meta = &member_meta[idx];
        let dest = safe_join(&options.output_dir, &meta.name)?;

        if meta.is_redirection {
            files_skipped += 1;
            journal.completed.insert(idx);
            journal.save_opt(j_path, options.fsync)?;
            entries_done += 1;
            options.emit(ProgressEvent::EntrySkipped {
                name: meta.name.clone(),
                reason: "symlink/hardlink entry",
            });
            truncate_rar_volumes(
                &member_meta,
                journal,
                j_path,
                &mut vol_lens,
                &mut bytes_freed_truncate,
                options,
            )?;
            continue;
        }

        if meta.is_dir {
            create_dir_all_long(&dest)?;
            dirs_created += 1;
            journal.completed.insert(idx);
            journal.save_opt(j_path, options.fsync)?;
            entries_done += 1;
            continue;
        }

        let dest_key = normalize_for_compare(&dest);
        if !seen_paths.insert(dest_key) {
            files_skipped += 1;
            journal.completed.insert(idx);
            journal.save_opt(j_path, options.fsync)?;
            entries_done += 1;
            options.emit(ProgressEvent::EntrySkipped {
                name: meta.name.clone(),
                reason: "older duplicate entry",
            });
            truncate_rar_volumes(
                &member_meta,
                journal,
                j_path,
                &mut vol_lens,
                &mut bytes_freed_truncate,
                options,
            )?;
            continue;
        }

        if check_pre_overwrite(&dest, options, resumed)? {
            files_skipped += 1;
            journal.completed.insert(idx);
            journal.save_opt(j_path, options.fsync)?;
            entries_done += 1;
            options.emit(ProgressEvent::EntrySkipped {
                name: meta.name.clone(),
                reason: "already exists",
            });
            truncate_rar_volumes(
                &member_meta,
                journal,
                j_path,
                &mut vol_lens,
                &mut bytes_freed_truncate,
                options,
            )?;
            continue;
        }

        if let Some(p) = dest.parent() {
            create_dir_all_long(p)?;
        }
        let part_path = append_suffix(&dest, ".meltzip-part");
        let lp_part = win_long_path(&part_path);
        let out_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&lp_part)?;
        let mut writer = super::ProgressWriter::new(
            HashingWriter::new(BufWriter::with_capacity(COPY_BUF_SIZE, out_file)),
            options,
        );

        let copy_res = {
            let entry = archive
                .by_index_via(idx, &provider)
                .map_err(|e| map_rar_err(e, &meta.name))?;
            entry.copy_to(&mut writer)
        };

        writer.flush()?;
        let (buf_writer, hash, bytes_written) = writer.into_inner().finish();
        let inner = buf_writer
            .into_inner()
            .map_err(|e| MeltzipError::Io(e.into_error()))?;
        if copy_res.is_ok()
            && options.preserve_mtime
            && let Some(t) = meta.mtime
        {
            let _ = inner.set_modified(t);
        }
        if options.fsync {
            inner.sync_all()?;
        }
        drop(inner);

        match copy_res {
            Ok(_) => {
                finalize_part_file(&part_path, &dest, bytes_written, &hash, meta.mtime, resumed, options)?;
                files_extracted += 1;
                bytes_written_total += bytes_written;
                journal.completed.insert(idx);
                journal.save_opt(j_path, options.fsync)?;
                entries_done += 1;
                options.emit(ProgressEvent::EntryDone {
                    name: meta.name.clone(),
                    bytes_written,
                    entries_done,
                    total_freed: bytes_freed_truncate,
                });
            }
            Err(e) if options.skip_damaged && !is_password_err(&e) => {
                let damaged_path = append_suffix(&dest, ".damaged");
                rename_retry(&part_path, &damaged_path)?;
                let reason = e.to_string();
                journal.damaged.push(DamagedEntryRecord {
                    index: idx,
                    name: meta.name.clone(),
                    saved_as: Some(damaged_path.to_string_lossy().into_owned()),
                    reason: reason.clone(),
                });
                journal.completed.insert(idx);
                journal.save_opt(j_path, options.fsync)?;
                entries_done += 1;
                options.emit(ProgressEvent::EntryDamaged {
                    name: meta.name.clone(),
                    saved_as: Some(damaged_path.to_string_lossy().into_owned()),
                    reason,
                });
            }
            Err(e) => {
                let _ = remove_file_retry(&part_path);
                return Err(map_rar_err(e, &meta.name));
            }
        }

        options.checkpoint("after_journal_before_truncate")?;
        truncate_rar_volumes(
            &member_meta,
            journal,
            j_path,
            &mut vol_lens,
            &mut bytes_freed_truncate,
            options,
        )?;
        options.checkpoint("after_entry_complete")?;
    }

    if options.remove_archive_on_finish {
        for (v, p) in journal.volumes.iter().enumerate() {
            let lp = win_long_path(p);
            if lp.exists() {
                bytes_freed_truncate += vol_lens[v];
                let _ = std::fs::remove_file(&lp);
            }
        }
        cleanup_sidecars(primary);
    }

    let damaged = journal.damaged.clone();
    let damaged_log_path = write_damaged_log(&options.output_dir, &damaged)?;

    Ok(ExtractOutcome {
        format,
        strategy: ExtractionStrategy::ReverseTruncate,
        files_extracted,
        files_skipped,
        dirs_created,
        bytes_written: bytes_written_total,
        bytes_freed_truncate,
        bytes_freed_punch: 0,
        original_archive_size: journal.original_total_size,
        resumed,
        damaged,
        damaged_log_path,
    })
}

fn truncate_rar_volumes(
    member_meta: &[RarMemberMeta],
    journal: &mut Journal,
    j_path: &Path,
    vol_lens: &mut [u64],
    bytes_freed_truncate: &mut u64,
    options: &ExtractOptions,
) -> Result<()> {
    let mut needed_per_vol = vec![0u64; journal.volumes.len()];
    for (m_idx, m) in member_meta.iter().enumerate() {
        if journal.completed.contains(&m_idx) {
            continue;
        }
        for &(v, off, sz) in &m.segments {
            if v < needed_per_vol.len() {
                let end = off.saturating_add(sz);
                if end > needed_per_vol[v] {
                    needed_per_vol[v] = end;
                }
            }
        }
    }

    for v in (0..journal.volumes.len()).rev() {
        let need = needed_per_vol[v];
        if need == 0 && vol_lens[v] > 0 {
            let lp = win_long_path(&journal.volumes[v]);
            if lp.exists() {
                let _ = remove_file_retry(&journal.volumes[v]);
            }
            let delta = vol_lens[v];
            vol_lens[v] = 0;
            *bytes_freed_truncate += delta;
            options.emit(ProgressEvent::SpaceFreed {
                freed_delta: delta,
                total_freed: *bytes_freed_truncate,
                via: "truncate",
            });
        } else if need < vol_lens[v] {
            if let Ok(f) = open_archive_rw(&journal.volumes[v]) {
                truncate_and_sync(&f, need)?;
            }
            let delta = vol_lens[v] - need;
            vol_lens[v] = need;
            *bytes_freed_truncate += delta;
            options.emit(ProgressEvent::SpaceFreed {
                freed_delta: delta,
                total_freed: *bytes_freed_truncate,
                via: "truncate",
            });
        }
    }

    journal.truncated_to = vol_lens.iter().sum();
    journal.save_opt(j_path, options.fsync)?;
    Ok(())
}

/// Shared read-write volume wrapper enabling NTFS hole-punching during forward solid RAR extraction.
struct SharedPunchFile {
    file: Arc<Mutex<File>>,
    pos: u64,
}

impl Read for SharedPunchFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(self.pos))?;
        let n = f.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for SharedPunchFile {
    fn seek(&mut self, style: SeekFrom) -> std::io::Result<u64> {
        let mut f = self.file.lock().unwrap();
        let next = match style {
            SeekFrom::Start(o) => f.seek(SeekFrom::Start(o))?,
            SeekFrom::End(d) => f.seek(SeekFrom::End(d))?,
            SeekFrom::Current(d) => {
                let target = self.pos as i128 + d as i128;
                if target < 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "seek before start",
                    ));
                }
                f.seek(SeekFrom::Start(target as u64))?
            }
        };
        self.pos = next;
        Ok(next)
    }
}

fn extract_solid_forward(
    cached: CachedArchiveHeaders,
    journal: &mut Journal,
    j_path: &Path,
    primary: &Path,
    format: ArchiveFormat,
    resumed: bool,
    options: &ExtractOptions,
) -> Result<ExtractOutcome> {
    if resumed && journal.non_resumable_punched {
        return Err(MeltzipError::ResumeMismatch(
            "solid RAR was already hole-punched in an earlier interrupted run".to_string(),
        ));
    }

    let member_meta = extract_member_meta(&cached);

    let source_vol = query_volume_info(primary).ok();
    let mut sparse_active = source_vol.as_ref().is_some_and(|v| v.supports_sparse);

    let mut handles: Vec<Arc<Mutex<File>>> = Vec::with_capacity(journal.volumes.len());
    for v in &journal.volumes {
        let f = open_archive_rw(v)?;
        if sparse_active && mark_sparse(&f).is_err() {
            sparse_active = false;
        }
        handles.push(Arc::new(Mutex::new(f)));
    }

    let readers: Vec<Box<dyn ReadSeek>> = handles
        .iter()
        .map(|h| {
            Box::new(SharedPunchFile {
                file: Arc::clone(h),
                pos: 0,
            }) as Box<dyn ReadSeek>
        })
        .collect();
    let mut archive = open_rar_from_readers(readers, &options.password)?;

    let strategy = if sparse_active {
        ExtractionStrategy::ForwardHolePunch
    } else {
        ExtractionStrategy::ForwardStandard
    };
    let total_uncompressed: u64 = member_meta.iter().map(|m| m.unpacked_size).sum();
    options.emit(ProgressEvent::Started {
        format,
        strategy,
        total_entries: Some(member_meta.len()),
        total_bytes: Some(total_uncompressed),
        resumed,
    });

    let mut files_extracted = 0usize;
    let mut files_skipped = 0usize;
    let mut dirs_created = 0usize;
    let mut bytes_written_total = 0u64;
    let mut bytes_freed_punch = 0u64;
    let mut punched_per_vol = vec![0u64; handles.len()];
    let threshold = options.punch_chunk_bytes.max(SPARSE_ALIGN_BYTES);

    for (idx, meta) in member_meta.iter().enumerate() {
        options.checkpoint("before_entry")?;
        if meta.is_redirection {
            files_skipped += 1;
            options.emit(ProgressEvent::EntrySkipped {
                name: meta.name.clone(),
                reason: "symlink/hardlink entry",
            });
            continue;
        }
        let dest = safe_join(&options.output_dir, &meta.name)?;
        if meta.is_dir {
            create_dir_all_long(&dest)?;
            dirs_created += 1;
            continue;
        }
        if check_pre_overwrite(&dest, options, resumed)? {
            // Advance the solid dictionary across the skipped entry so later entries decode cleanly.
            archive
                .by_index(idx)
                .map_err(|e| map_rar_err(e, &meta.name))?
                .skip()
                .map_err(|e| map_rar_err(e, &meta.name))?;
            files_skipped += 1;
            journal.completed.insert(idx);
            journal.save_opt(j_path, options.fsync)?;
            options.emit(ProgressEvent::EntrySkipped {
                name: meta.name.clone(),
                reason: "already exists",
            });
            continue;
        }

        if let Some(p) = dest.parent() {
            create_dir_all_long(p)?;
        }
        let part_path = append_suffix(&dest, ".meltzip-part");
        let lp_part = win_long_path(&part_path);
        let out_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&lp_part)?;
        let mut writer = super::ProgressWriter::new(
            HashingWriter::new(BufWriter::with_capacity(COPY_BUF_SIZE, out_file)),
            options,
        );

        let copy_res = {
            let entry = archive.by_index(idx).map_err(|e| map_rar_err(e, &meta.name))?;
            entry.copy_to(&mut writer)
        };

        writer.flush()?;
        let (buf_writer, hash, bytes_written) = writer.into_inner().finish();
        let inner = buf_writer
            .into_inner()
            .map_err(|e| MeltzipError::Io(e.into_error()))?;
        if copy_res.is_ok()
            && options.preserve_mtime
            && let Some(t) = meta.mtime
        {
            let _ = inner.set_modified(t);
        }
        if options.fsync {
            inner.sync_all()?;
        }
        drop(inner);

        match copy_res {
            Ok(_) => {
                finalize_part_file(&part_path, &dest, bytes_written, &hash, meta.mtime, resumed, options)?;
                files_extracted += 1;
                bytes_written_total += bytes_written;
                journal.completed.insert(idx);
            }
            Err(e) if options.skip_damaged && !is_password_err(&e) => {
                let damaged_path = append_suffix(&dest, ".damaged");
                rename_retry(&part_path, &damaged_path)?;
                let reason = format!("{e} (solid RAR dictionary poisoned; stopping block)");
                journal.damaged.push(DamagedEntryRecord {
                    index: idx,
                    name: meta.name.clone(),
                    saved_as: Some(damaged_path.to_string_lossy().into_owned()),
                    reason: reason.clone(),
                });
                journal.save_opt(j_path, options.fsync)?;
                options.emit(ProgressEvent::EntryDamaged {
                    name: meta.name.clone(),
                    saved_as: Some(damaged_path.to_string_lossy().into_owned()),
                    reason,
                });
                break;
            }
            Err(e) => {
                let _ = remove_file_retry(&part_path);
                return Err(map_rar_err(e, &meta.name));
            }
        }

        if sparse_active {
            for &(v, off, sz) in &meta.segments {
                let end = align_down(off.saturating_add(sz), SPARSE_ALIGN_BYTES);
                if end >= punched_per_vol[v] + threshold {
                    let punch_res = {
                        let f = handles[v].lock().unwrap();
                        punch_hole_aligned(&f, punched_per_vol[v], end)
                    };
                    if let Ok(freed) = punch_res
                        && freed > 0
                    {
                        punched_per_vol[v] = end;
                        bytes_freed_punch += freed;
                        journal.non_resumable_punched = true;
                        options.emit(ProgressEvent::SpaceFreed {
                            freed_delta: freed,
                            total_freed: bytes_freed_punch,
                            via: "hole_punch",
                        });
                    }
                }
            }
        }
        journal.save_opt(j_path, options.fsync)?;
        options.emit(ProgressEvent::EntryDone {
            name: meta.name.clone(),
            bytes_written,
            entries_done: idx + 1,
            total_freed: bytes_freed_punch,
        });
        options.checkpoint("after_entry_complete")?;
    }

    drop(archive);
    drop(handles);

    let mut bytes_freed_truncate = 0u64;
    if options.remove_archive_on_finish {
        for p in &journal.volumes {
            let lp = win_long_path(p);
            if let Ok(m) = std::fs::metadata(&lp) {
                bytes_freed_truncate += m.len();
            }
            let _ = std::fs::remove_file(&lp);
        }
        bytes_freed_truncate = bytes_freed_truncate.saturating_sub(bytes_freed_punch);
        cleanup_sidecars(primary);
    }

    let damaged = journal.damaged.clone();
    let damaged_log_path = write_damaged_log(&options.output_dir, &damaged)?;

    Ok(ExtractOutcome {
        format,
        strategy,
        files_extracted,
        files_skipped,
        dirs_created,
        bytes_written: bytes_written_total,
        bytes_freed_truncate,
        bytes_freed_punch,
        original_archive_size: journal.original_total_size,
        resumed,
        damaged,
        damaged_log_path,
    })
}

fn is_password_err(e: &RarError) -> bool {
    let s = e.to_string().to_ascii_lowercase();
    s.contains("password") || s.contains("encrypted") || s.contains("decrypt")
}

fn map_rar_err(e: RarError, ctx: &str) -> MeltzipError {
    if is_password_err(&e) {
        MeltzipError::PasswordRequired(format!("{ctx}: {e}"))
    } else {
        MeltzipError::Codec {
            format: "RAR",
            message: format!("{ctx}: {e}"),
        }
    }
}
