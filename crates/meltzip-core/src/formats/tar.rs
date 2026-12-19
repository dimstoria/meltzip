use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bzip2::read::MultiBzDecoder;
use flate2::read::MultiGzDecoder;
use lzma_rust2::{XzReader, xz_uncompressed_size};
use ruzstd::decoding::StreamingDecoder;
use tar::{Archive as TarArchive, EntryType};

use crate::error::{Result, MeltzipError};
use crate::format::ArchiveFormat;
use crate::formats::zip::open_readonly_concat;
use crate::formats::{
    ExtractOptions, ExtractOutcome, IMMEDIATE_COMMIT_ENTRY_BYTES, JOURNAL_BATCH_BYTES,
    JOURNAL_BATCH_FILES, ProgressEvent, StreamWriteResult, build_protected_keys,
    check_pre_overwrite, create_dir_all_long, extract_reader_to_file,
    extract_reader_to_file_with_flush_hook, finalize_part_file, write_damaged_log,
};
use crate::fs_ops::{
    SPARSE_ALIGN_BYTES, align_down, align_up, query_volume_info, rename_retry, same_volume,
    win_long_path,
};
use crate::journal::{
    ByteRange, DamagedEntryRecord, InProgressStoredEntry, Journal, cleanup_sidecars, journal_path,
};
use crate::path_safe::{append_suffix, check_not_protected, safe_join};
use crate::plan::{ArchiveReport, EntrySummary, ExtractionStrategy};
use crate::reader::{MultiVolumeStorage, PunchTrackingReader};
use crate::verify::hash_whole_file;

const SAFETY_MARGIN_BYTES: u64 = 16 * 1024 * 1024;

pub fn list(volumes: &[PathBuf], format: ArchiveFormat) -> Result<Vec<EntrySummary>> {
    let raw = open_readonly_concat(volumes)?;
    match format {
        ArchiveFormat::Tar => list_from_reader(raw),
        ArchiveFormat::TarGz => list_from_reader(MultiGzDecoder::new(raw)),
        ArchiveFormat::TarBz2 => list_from_reader(MultiBzDecoder::new(raw)),
        ArchiveFormat::TarXz => list_from_reader(XzReader::new(raw, true)),
        ArchiveFormat::TarZst => {
            let dec = StreamingDecoder::new(raw)
                .map_err(|e| MeltzipError::InvalidArchive(format!("invalid zstd stream: {e}")))?;
            list_from_reader(dec)
        }
        _ => Err(MeltzipError::Unsupported(format!("not a tar format: {format}"))),
    }
}

fn list_from_reader<R: Read>(reader: R) -> Result<Vec<EntrySummary>> {
    let mut archive = TarArchive::new(reader);
    let mut out = Vec::new();
    for (idx, entry_res) in archive.entries()?.enumerate() {
        let entry = entry_res?;
        let path = entry.path()?.to_string_lossy().into_owned();
        let size = entry.size();
        let is_dir = entry.header().entry_type() == EntryType::Directory;
        out.push(EntrySummary {
            index: idx,
            name: path,
            is_dir,
            uncompressed_size: Some(size),
            compressed_size: None,
            encrypted: false,
            method: "tar".to_string(),
        });
    }
    Ok(out)
}

pub fn check(
    volumes: &[PathBuf],
    format: ArchiveFormat,
    output_dir: &Path,
) -> Result<ArchiveReport> {
    let primary = &volumes[0];
    let archive_size: u64 = volumes
        .iter()
        .map(|p| Ok(std::fs::metadata(win_long_path(p))?.len()))
        .collect::<Result<Vec<u64>>>()?
        .into_iter()
        .sum();

    let source_volume = query_volume_info(primary)?;
    let output_volume = query_volume_info(output_dir)?;
    let on_same_vol = same_volume(primary, output_dir);

    let (strategy, mut warnings) = if source_volume.supports_sparse {
        (ExtractionStrategy::ForwardHolePunch, Vec::new())
    } else {
        (
            ExtractionStrategy::ForwardStandard,
            vec![format!(
                "Source volume ({}) does not support sparse hole-punching; {} archives \
                 cannot free space mid-extraction on this filesystem.",
                source_volume.filesystem, format
            )],
        )
    };

    let resumable = format == ArchiveFormat::Tar;
    if !resumable && source_volume.supports_sparse {
        warnings.push(format!(
            "{} is a single compressed forward stream. Hole-punching will free disk space \
             as it reads (including mid-entry for huge files), but a sudden power loss \
             mid-stream cannot be resumed.",
            format
        ));
    }

    let (entry_count, file_count, dir_count, total_uncompressed) = match format {
        ArchiveFormat::Tar => {
            let entries = list(volumes, format)?;
            let fc = entries.iter().filter(|e| !e.is_dir).count();
            let dc = entries.len() - fc;
            let tot: u64 = entries.iter().filter_map(|e| e.uncompressed_size).sum();
            (entries.len(), fc, dc, Some(tot))
        }
        ArchiveFormat::TarXz => {
            let mut ro = open_readonly_concat(volumes)?;
            let sz = xz_uncompressed_size(&mut ro).ok();
            (0, 0, 0, sz)
        }
        _ => (0, 0, 0, None),
    };

    let (extra_needed, peak_total, fits) = match total_uncompressed {
        Some(uncomp) => {
            let extra = if on_same_vol && source_volume.supports_sparse {
                uncomp.saturating_sub(archive_size)
            } else {
                uncomp
            };
            let peak = if on_same_vol && !source_volume.supports_sparse {
                archive_size.saturating_add(uncomp)
            } else {
                uncomp
            };
            let ok = output_volume.available_bytes
                >= extra.saturating_add(SAFETY_MARGIN_BYTES.min(archive_size));
            (Some(extra), Some(peak), Some(ok))
        }
        None => (None, None, None),
    };

    Ok(ArchiveReport {
        archive: primary.clone(),
        volumes: volumes.to_vec(),
        format,
        archive_size,
        entry_count,
        file_count,
        dir_count,
        total_uncompressed_size: total_uncompressed,
        is_solid: format != ArchiveFormat::Tar,
        strategy,
        same_volume_as_output: on_same_vol,
        source_volume,
        output_volume,
        estimated_extra_bytes_needed: extra_needed,
        estimated_peak_total_bytes: peak_total,
        fits,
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

    let (mut journal, resumed) = if let Some(j) = existing_journal {
        j.validate_output_dir(&options.output_dir)?;
        j.validate_prefix(&primary)?;
        if format != ArchiveFormat::Tar {
            return Err(MeltzipError::ResumeMismatch(format!(
                "compressed {} stream cannot be resumed after interruption",
                format
            )));
        }
        (j, true)
    } else {
        let orig_sizes: Vec<u64> = volumes
            .iter()
            .map(|p| Ok(std::fs::metadata(win_long_path(p))?.len()))
            .collect::<Result<_>>()?;
        if !options.force {
            let report = check(&volumes, format, &options.output_dir)?;
            if report.fits == Some(false) {
                return Err(MeltzipError::InsufficientSpace {
                    needed: report.estimated_extra_bytes_needed.unwrap_or(report.archive_size),
                    available: report.output_volume.available_bytes,
                    filesystem: report.output_volume.filesystem,
                });
            }
        }
        let j = Journal::new(
            format,
            volumes.clone(),
            orig_sizes,
            options.output_dir.clone(),
            None,
        )?;
        j.save(&j_path)?;
        (j, false)
    };

    create_dir_all_long(&options.output_dir)?;
    let protected = build_protected_keys(&journal.volumes);

    let source_vol = query_volume_info(&primary).ok();
    let want_sparse = source_vol.as_ref().is_some_and(|v| v.supports_sparse);

    let storage = Arc::new(Mutex::new(MultiVolumeStorage::open_rw(
        journal.volumes.clone(),
        journal.original_volume_sizes.clone(),
        journal.truncated_to,
        want_sparse,
    )?));
    let sparse_active = storage.lock().unwrap().sparse_enabled();

    let strategy = if sparse_active {
        ExtractionStrategy::ForwardHolePunch
    } else {
        ExtractionStrategy::ForwardStandard
    };

    options.emit(ProgressEvent::Started {
        format,
        strategy,
        total_entries: None,
        total_bytes: None,
        resumed,
    });

    let tracker = PunchTrackingReader::new(Arc::clone(&storage));
    let consumed = tracker.consumed_handle();

    let (files_extracted, files_skipped, dirs_created, bytes_written) = match format {
        ArchiveFormat::Tar => {
            extract_plain_tar_resumable(&storage, &mut journal, &j_path, &protected, resumed, options)?
        }
        ArchiveFormat::TarGz => extract_tar_stream(
            MultiGzDecoder::new(tracker),
            consumed,
            &storage,
            &mut journal,
            &j_path,
            &protected,
            resumed,
            options,
            "TAR.GZ",
        )?,
        ArchiveFormat::TarBz2 => extract_tar_stream(
            MultiBzDecoder::new(tracker),
            consumed,
            &storage,
            &mut journal,
            &j_path,
            &protected,
            resumed,
            options,
            "TAR.BZ2",
        )?,
        ArchiveFormat::TarXz => extract_tar_stream(
            XzReader::new(tracker, true),
            consumed,
            &storage,
            &mut journal,
            &j_path,
            &protected,
            resumed,
            options,
            "TAR.XZ",
        )?,
        ArchiveFormat::TarZst => {
            let dec = StreamingDecoder::new(tracker)
                .map_err(|e| MeltzipError::InvalidArchive(format!("invalid zstd stream: {e}")))?;
            extract_tar_stream(
                dec,
                consumed,
                &storage,
                &mut journal,
                &j_path,
                &protected,
                resumed,
                options,
                "TAR.ZST",
            )?
        }
        _ => unreachable!(),
    };

    let (freed_trunc, freed_punch) = {
        let mut st = storage.lock().unwrap();
        let remaining_unpunched = st.logical_len().saturating_sub(st.bytes_freed_punch());
        if options.remove_archive_on_finish {
            st.remove_all_volumes();
        }
        (
            st.bytes_freed_truncate()
                + if options.remove_archive_on_finish {
                    remaining_unpunched
                } else {
                    0
                },
            st.bytes_freed_punch(),
        )
    };

    let damaged = journal.damaged.clone();
    let damaged_log_path = write_damaged_log(&options.output_dir, &damaged)?;

    if options.remove_archive_on_finish {
        cleanup_sidecars(&primary);
    }

    Ok(ExtractOutcome {
        format,
        strategy,
        files_extracted,
        files_skipped,
        dirs_created,
        bytes_written,
        bytes_freed_truncate: freed_trunc,
        bytes_freed_punch: freed_punch,
        original_archive_size: journal.original_total_size,
        resumed,
        damaged,
        damaged_log_path,
    })
}

fn tar_mtime(header: &tar::Header) -> Option<SystemTime> {
    header
        .mtime()
        .ok()
        .filter(|&s| s > 0)
        .and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)))
}

struct OffsetStorageReader {
    storage: Arc<Mutex<MultiVolumeStorage>>,
    pos: u64,
    total: u64,
}

impl Read for OffsetStorageReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.total || buf.is_empty() {
            return Ok(0);
        }
        let n = self.storage.lock().unwrap().read_at(self.pos, buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

fn extract_plain_tar_resumable(
    storage: &Arc<Mutex<MultiVolumeStorage>>,
    journal: &mut Journal,
    j_path: &Path,
    protected: &[String],
    resumed: bool,
    options: &ExtractOptions,
) -> Result<(usize, usize, usize, u64)> {
    let total = storage.lock().unwrap().original_total();
    let sparse_active = storage.lock().unwrap().sparse_enabled();
    let threshold = options.punch_chunk_bytes.max(SPARSE_ALIGN_BYTES);
    // `tail_offset` holds the exact next unread 512-byte TAR header offset for plain TAR resume.
    let start_offset = journal.tail_offset.unwrap_or(0);
    let reader = OffsetStorageReader {
        storage: Arc::clone(storage),
        pos: start_offset,
        total,
    };

    let mut archive = TarArchive::new(reader);
    let mut files_extracted = 0usize;
    let mut files_skipped = 0usize;
    let mut dirs_created = 0usize;
    let mut bytes_written_total = 0u64;
    let mut entries_done = journal.completed.len();
    let mut last_punched = journal.punched_up_to;
    let mut entry_idx = entries_done;
    let mut pending_files = 0usize;
    let mut pending_bytes = 0u64;

    for entry_res in archive.entries()? {
        if options.is_cancelled() && pending_files > 0 {
            journal.save_opt(j_path, options.fsync)?;
            pending_files = 0;
            pending_bytes = 0;
        }
        options.checkpoint("before_entry")?;
        let mut entry = entry_res?;
        let raw_name = entry.path()?.to_string_lossy().into_owned();
        let entry_type = entry.header().entry_type();
        let mtime = tar_mtime(entry.header());
        let data_abs = start_offset + entry.raw_file_position();
        let safe_punch_floor = align_up(data_abs, SPARSE_ALIGN_BYTES);
        let entry_size = entry.size();
        let padded_size = entry_size.div_ceil(512) * 512;
        let next_header_offset = data_abs + padded_size;

        let dest = safe_join(&options.output_dir, &raw_name)?;
        check_not_protected(&dest, protected)?;

        let mut mid_punched_end: Option<u64> = None;
        let mut was_damaged = false;

        match entry_type {
            EntryType::Directory => {
                create_dir_all_long(&dest)?;
                dirs_created += 1;
            }
            EntryType::Regular | EntryType::Continuous => {
                let use_chunked = sparse_active && entry_size >= threshold;
                let res = if use_chunked {
                    let (r, punched) = extract_tar_entry_chunked(
                        storage,
                        entry_idx,
                        &raw_name,
                        data_abs,
                        entry_size,
                        &dest,
                        mtime,
                        journal,
                        j_path,
                        resumed,
                        options,
                    )?;
                    mid_punched_end = punched;
                    r
                } else {
                    extract_reader_to_file(&mut entry, &dest, options, "TAR", mtime, resumed)?
                };
                match res {
                    StreamWriteResult::Ok { bytes_written, .. } => {
                        files_extracted += 1;
                        bytes_written_total += bytes_written;
                        options.emit(ProgressEvent::EntryDone {
                            name: raw_name,
                            bytes_written,
                            entries_done: entries_done + 1,
                            total_freed: storage.lock().unwrap().total_bytes_freed(),
                        });
                    }
                    StreamWriteResult::Skipped => {
                        files_skipped += 1;
                        options.emit(ProgressEvent::EntrySkipped {
                            name: raw_name,
                            reason: "already exists",
                        });
                    }
                    StreamWriteResult::Damaged {
                        bytes_written,
                        saved_as,
                        reason,
                    } => {
                        was_damaged = true;
                        bytes_written_total += bytes_written;
                        journal.damaged.push(DamagedEntryRecord {
                            index: entry_idx,
                            name: raw_name.clone(),
                            saved_as: saved_as.clone(),
                            reason: reason.clone(),
                        });
                        options.emit(ProgressEvent::EntryDamaged {
                            name: raw_name,
                            saved_as,
                            reason,
                        });
                    }
                }
            }
            _ => {
                files_skipped += 1;
                options.emit(ProgressEvent::EntrySkipped {
                    name: raw_name,
                    reason: "symlink/hardlink/special entry",
                });
                continue;
            }
        }

        journal.completed.insert(entry_idx);
        journal.in_progress_stored = None;
        journal.tail_offset = Some(next_header_offset);
        entries_done += 1;
        entry_idx += 1;
        pending_files += 1;
        pending_bytes += entry_size;

        let punch_end = align_down(next_header_offset, SPARSE_ALIGN_BYTES);
        let should_punch = punch_end >= last_punched + threshold || mid_punched_end.is_some();
        let should_commit = should_punch
            || was_damaged
            || entry_size >= IMMEDIATE_COMMIT_ENTRY_BYTES
            || pending_files >= JOURNAL_BATCH_FILES
            || pending_bytes >= JOURNAL_BATCH_BYTES;

        if should_commit {
            journal.save_opt(j_path, options.fsync)?;
            pending_files = 0;
            pending_bytes = 0;
            options.checkpoint("after_journal_before_punch")?;
        }

        // Punch only the UN-PUNCHED spans (never re-punching the middle range already punched
        // by `extract_tar_entry_chunked`, which previously caused double-counted metrics).
        if should_punch {
            let mut spans: Vec<(u64, u64)> = Vec::new();
            if let Some(mid_end) = mid_punched_end {
                let hdr_end = safe_punch_floor.min(punch_end);
                if hdr_end > last_punched {
                    spans.push((last_punched, hdr_end));
                }
                let tail_start = mid_end.max(last_punched);
                if punch_end > tail_start {
                    spans.push((tail_start, punch_end));
                }
            } else if punch_end >= last_punched + threshold {
                spans.push((last_punched, punch_end));
            }

            let mut total_freed_delta = 0u64;
            for (s, e) in spans {
                let freed = storage.lock().unwrap().punch_hole(s, e)?;
                if freed > 0 {
                    journal.punched_ranges.push(ByteRange { start: s, end: e });
                    total_freed_delta += freed;
                }
            }
            if punch_end > last_punched && (total_freed_delta > 0 || mid_punched_end.is_some()) {
                last_punched = punch_end;
                journal.punched_up_to = punch_end;
                journal.save_opt(j_path, options.fsync)?;
            }
            if total_freed_delta > 0 {
                options.emit(ProgressEvent::SpaceFreed {
                    freed_delta: total_freed_delta,
                    total_freed: storage.lock().unwrap().total_bytes_freed(),
                    via: "hole_punch",
                });
            }
        }
        options.checkpoint("after_entry_complete")?;
    }

    if pending_files > 0 {
        journal.save_opt(j_path, options.fsync)?;
    }

    Ok((files_extracted, files_skipped, dirs_created, bytes_written_total))
}

/// Extract a single large plain TAR file with mid-entry NTFS hole-punching and exact resume.
/// Keeps the entry's header (everything `< align_up(data_abs, 64 KiB)`) intact until completion
/// so `tar::Archive` can re-read the header cleanly after a crash.
#[allow(clippy::too_many_arguments)]
fn extract_tar_entry_chunked(
    storage: &Arc<Mutex<MultiVolumeStorage>>,
    entry_idx: usize,
    name: &str,
    data_abs: u64,
    total_len: u64,
    dest: &Path,
    mtime: Option<SystemTime>,
    journal: &mut Journal,
    j_path: &Path,
    resumed: bool,
    options: &ExtractOptions,
) -> Result<(StreamWriteResult, Option<u64>)> {
    let part_path = append_suffix(dest, ".meltzip-part");
    let lp_part = win_long_path(&part_path);
    let lp_dest = win_long_path(dest);
    let safe_punch_floor = align_up(data_abs, SPARSE_ALIGN_BYTES);

    // If a previous crash occurred right AFTER renaming `.meltzip-part` -> `dest` (before advancing
    // `journal.tail_offset`), verify `dest` directly instead of re-reading already-punched zeros!
    if let Some(ip) = &journal.in_progress_stored
        && ip.entry_index == entry_idx
        && !lp_part.exists()
    {
        let prior_punched = (ip.punched_up_to > safe_punch_floor).then_some(ip.punched_up_to);
        if ip.bytes_written == total_len
            && lp_dest.exists()
            && let Some(ref exp_hex) = ip.expected_hash
        {
            let (actual_hash, actual_len) = hash_whole_file(dest)?;
            let actual_hex = blake3::Hash::from(actual_hash).to_hex().to_string();
            if actual_len == total_len && &actual_hex == exp_hex {
                return Ok((
                    StreamWriteResult::Ok {
                        bytes_written: total_len,
                        hash: actual_hash,
                    },
                    prior_punched,
                ));
            }
            return Err(MeltzipError::VerificationFailed {
                path: dest.to_path_buf(),
                reason: "TAR file landed before crash but no longer matches saved BLAKE3 hash"
                    .to_string(),
            });
        }
        if prior_punched.is_some() {
            return Err(MeltzipError::ResumeMismatch(format!(
                "missing partial file {} after TAR entry {name} was already hole-punched",
                part_path.display()
            )));
        }
    }

    if check_pre_overwrite(dest, options, resumed)? {
        return Ok((StreamWriteResult::Skipped, None));
    }

    if let Some(parent) = dest.parent() {
        create_dir_all_long(parent)?;
    }

    let (mut written, mut punched_abs) = match &journal.in_progress_stored {
        Some(ip) if ip.entry_index == entry_idx && lp_part.exists() => {
            (ip.bytes_written, ip.punched_up_to.max(safe_punch_floor))
        }
        _ => (0u64, safe_punch_floor),
    };

    {
        let mut out = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lp_part)?;
        out.set_len(written)?;
        out.seek(SeekFrom::Start(written))?;

        let chunk_size = options.punch_chunk_bytes.max(SPARSE_ALIGN_BYTES);
        let mut buf = vec![0u8; (1024 * 1024).min(chunk_size as usize)];
        let mut progress = super::ByteProgressReporter::new(options);

        while written < total_len {
            let chunk_target = (written + chunk_size).min(total_len);
            while written < chunk_target {
                let want = ((chunk_target - written) as usize).min(buf.len());
                let got = storage
                    .lock()
                    .unwrap()
                    .read_at(data_abs + written, &mut buf[..want])?;
                if got == 0 {
                    if options.skip_damaged {
                        if options.fsync {
            out.sync_all()?;
        }
                        drop(out);
                        let damaged_path = append_suffix(dest, ".damaged");
                        rename_retry(&part_path, &damaged_path)?;
                        let mid = (punched_abs > safe_punch_floor).then_some(punched_abs);
                        return Ok((
                            StreamWriteResult::Damaged {
                                bytes_written: written,
                                saved_as: Some(damaged_path.to_string_lossy().into_owned()),
                                reason: "unexpected EOF inside TAR entry".to_string(),
                            },
                            mid,
                        ));
                    }
                    return Err(MeltzipError::InvalidArchive(format!(
                        "unexpected EOF inside TAR entry {name}"
                    )));
                }
                out.write_all(&buf[..got])?;
                written += got as u64;
                progress.add(got as u64);
            }
            if options.fsync {
            out.sync_all()?;
        }
            journal.in_progress_stored = Some(InProgressStoredEntry {
                entry_index: entry_idx,
                name: name.to_string(),
                bytes_written: written,
                punched_up_to: punched_abs,
                expected_hash: None,
            });
            journal.save_opt(j_path, options.fsync)?;

            let punch_end = align_down(data_abs + written, SPARSE_ALIGN_BYTES);
            if punch_end > punched_abs {
                let freed = storage.lock().unwrap().punch_hole(punched_abs, punch_end)?;
                if freed > 0 {
                    journal.punched_ranges.push(ByteRange {
                        start: punched_abs,
                        end: punch_end,
                    });
                    punched_abs = punch_end;
                    if let Some(ip) = journal.in_progress_stored.as_mut() {
                        ip.punched_up_to = punched_abs;
                    }
                    journal.save_opt(j_path, options.fsync)?;
                    options.emit(ProgressEvent::SpaceFreed {
                        freed_delta: freed,
                        total_freed: storage.lock().unwrap().total_bytes_freed(),
                        via: "hole_punch",
                    });
                }
            }
            options.checkpoint("after_tar_chunk")?;
        }
        if options.preserve_mtime
            && let Some(t) = mtime
        {
            let _ = out.set_modified(t);
        }
        if options.fsync {
            out.sync_all()?;
        }
    }

    let (hash, _) = hash_whole_file(&part_path)?;
    // Persist `expected_hash` BEFORE renaming `.meltzip-part` -> `dest` so a crash right after
    // rename can verify `dest` directly instead of re-reading already-punched TAR zeros.
    journal.in_progress_stored = Some(InProgressStoredEntry {
        entry_index: entry_idx,
        name: name.to_string(),
        bytes_written: written,
        punched_up_to: punched_abs,
        expected_hash: Some(blake3::Hash::from(hash).to_hex().to_string()),
    });
    journal.save(j_path)?;

    finalize_part_file(&part_path, dest, written, &hash, mtime, resumed, options)?;
    let mid = (punched_abs > safe_punch_floor).then_some(punched_abs);
    Ok((
        StreamWriteResult::Ok {
            bytes_written: written,
            hash,
        },
        mid,
    ))
}

#[allow(clippy::too_many_arguments)]
fn extract_tar_stream<R: Read>(
    reader: R,
    consumed: Arc<Mutex<u64>>,
    storage: &Arc<Mutex<MultiVolumeStorage>>,
    journal: &mut Journal,
    j_path: &Path,
    protected: &[String],
    resumed: bool,
    options: &ExtractOptions,
    format_label: &'static str,
) -> Result<(usize, usize, usize, u64)> {
    let mut archive = TarArchive::new(reader);
    let mut files_extracted = 0usize;
    let mut files_skipped = 0usize;
    let mut dirs_created = 0usize;
    let mut bytes_written_total = 0u64;
    let mut entries_done = 0usize;
    let mut last_punched = journal.punched_up_to;
    let threshold = options.punch_chunk_bytes.max(SPARSE_ALIGN_BYTES);
    let sparse_active = storage.lock().unwrap().sparse_enabled();

    let try_punch = |journal: &mut Journal, last_punched: &mut u64| -> Result<()> {
        if !sparse_active {
            return Ok(());
        }
        let now_consumed = *consumed.lock().unwrap();
        let punch_end = align_down(now_consumed, SPARSE_ALIGN_BYTES);
        if punch_end >= *last_punched + threshold {
            let freed = storage.lock().unwrap().punch_hole(*last_punched, punch_end)?;
            if freed > 0 {
                journal.punched_ranges.push(ByteRange {
                    start: *last_punched,
                    end: punch_end,
                });
                journal.punched_up_to = punch_end;
                journal.non_resumable_punched = true;
                *last_punched = punch_end;
                journal.save_opt(j_path, options.fsync)?;
                options.emit(ProgressEvent::SpaceFreed {
                    freed_delta: freed,
                    total_freed: storage.lock().unwrap().total_bytes_freed(),
                    via: "hole_punch",
                });
            }
        }
        Ok(())
    };

    for (idx, entry_res) in archive.entries()?.enumerate() {
        options.checkpoint("before_entry")?;
        let mut entry = entry_res?;
        let raw_name = entry.path()?.to_string_lossy().into_owned();
        let entry_type = entry.header().entry_type();
        let mtime = tar_mtime(entry.header());
        let dest = safe_join(&options.output_dir, &raw_name)?;
        check_not_protected(&dest, protected)?;

        match entry_type {
            EntryType::Directory => {
                create_dir_all_long(&dest)?;
                dirs_created += 1;
            }
            EntryType::Regular | EntryType::Continuous => {
                let flush_interval = if sparse_active { threshold } else { 0 };
                let res = extract_reader_to_file_with_flush_hook(
                    &mut entry,
                    &dest,
                    options,
                    format_label,
                    mtime,
                    resumed,
                    flush_interval,
                    |_written_so_far| try_punch(journal, &mut last_punched),
                )?;
                match res {
                    StreamWriteResult::Ok { bytes_written, .. } => {
                        files_extracted += 1;
                        bytes_written_total += bytes_written;
                        options.emit(ProgressEvent::EntryDone {
                            name: raw_name,
                            bytes_written,
                            entries_done: entries_done + 1,
                            total_freed: storage.lock().unwrap().total_bytes_freed(),
                        });
                    }
                    StreamWriteResult::Skipped => {
                        files_skipped += 1;
                        options.emit(ProgressEvent::EntrySkipped {
                            name: raw_name,
                            reason: "already exists",
                        });
                    }
                    StreamWriteResult::Damaged {
                        bytes_written,
                        saved_as,
                        reason,
                    } => {
                        bytes_written_total += bytes_written;
                        journal.damaged.push(DamagedEntryRecord {
                            index: idx,
                            name: raw_name.clone(),
                            saved_as: saved_as.clone(),
                            reason: reason.clone(),
                        });
                        options.emit(ProgressEvent::EntryDamaged {
                            name: raw_name,
                            saved_as,
                            reason,
                        });
                    }
                }
            }
            _ => {
                files_skipped += 1;
                options.emit(ProgressEvent::EntrySkipped {
                    name: raw_name,
                    reason: "symlink/hardlink/special entry",
                });
                continue;
            }
        }

        entries_done += 1;
        journal.completed.insert(idx);
        try_punch(journal, &mut last_punched)?;
        journal.save_opt(j_path, options.fsync)?;
        options.checkpoint("after_entry_complete")?;
    }

    Ok((files_extracted, files_skipped, dirs_created, bytes_written_total))
}
