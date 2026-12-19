use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use zip::CompressionMethod;
use zip::ZipArchive;

use crate::error::{Result, MeltzipError};
use crate::format::ArchiveFormat;
use crate::formats::{
    ExtractOptions, ExtractOutcome, IMMEDIATE_COMMIT_ENTRY_BYTES, JOURNAL_BATCH_BYTES,
    JOURNAL_BATCH_FILES, OverwritePolicy, ProgressEvent, StreamWriteResult, build_protected_keys,
    check_pre_overwrite, create_dir_all_long, extract_reader_to_file_sized, finalize_part_file,
    write_damaged_log,
};
use crate::fs_ops::{
    SPARSE_ALIGN_BYTES, align_down, atomic_write, local_datetime_to_system_time,
    open_sequential_ro, query_volume_info, rename_retry, retry_transient_io, same_volume,
    win_long_path,
};
use crate::journal::{
    ByteRange, DamagedEntryRecord, InProgressStoredEntry, Journal, cleanup_sidecars, journal_path,
    tail_path,
};
use crate::path_safe::{append_suffix, check_not_protected, normalize_for_compare, safe_join};
use crate::plan::{ArchiveReport, EntrySummary, ExtractionStrategy};
use crate::reader::{MultiVolumeStorage, OverlayReader};

const SAFETY_MARGIN_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB headroom

#[derive(Debug, Clone)]
struct ZipPlanEntry {
    index: usize,
    name: String,
    is_dir: bool,
    header_start: u64,
    compressed_size: u64,
    uncompressed_size: u64,
    crc32: u32,
    method: CompressionMethod,
    encrypted: bool,
    mtime: Option<SystemTime>,
}

fn collect_entries<R: Read + Seek>(archive: &ZipArchive<R>) -> Result<Vec<ZipPlanEntry>> {
    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let e = archive.by_index_data(i).map_err(|err| MeltzipError::Codec {
            format: "ZIP",
            message: err.to_string(),
        })?;
        let name = e
            .name()
            .map_err(|err| MeltzipError::Codec {
                format: "ZIP",
                message: err.to_string(),
            })?
            .into_owned();
        let mtime = e.last_modified().and_then(|dt| {
            local_datetime_to_system_time(
                i64::from(dt.year()),
                u32::from(dt.month()),
                u32::from(dt.day()),
                u32::from(dt.hour()),
                u32::from(dt.minute()),
                u32::from(dt.second()),
            )
        });
        entries.push(ZipPlanEntry {
            index: i,
            name,
            is_dir: e.is_dir(),
            header_start: e.header_start(),
            compressed_size: e.compressed_size(),
            uncompressed_size: e.size(),
            crc32: e.crc32(),
            method: e.compression(),
            encrypted: e.encrypted(),
            mtime,
        });
    }
    Ok(entries)
}

pub fn list(volumes: &[PathBuf]) -> Result<Vec<EntrySummary>> {
    let reader = open_readonly_concat(volumes)?;
    let archive = ZipArchive::new(reader).map_err(|e| MeltzipError::InvalidArchive(e.to_string()))?;
    let mut out = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let e = archive
            .by_index_data(i)
            .map_err(|e| MeltzipError::InvalidArchive(e.to_string()))?;
        let name = e
            .name()
            .map_err(|e| MeltzipError::InvalidArchive(e.to_string()))?
            .into_owned();
        out.push(EntrySummary {
            index: i,
            name,
            is_dir: e.is_dir(),
            uncompressed_size: Some(e.size()),
            compressed_size: Some(e.compressed_size()),
            encrypted: e.encrypted(),
            method: format!("{:?}", e.compression()),
        });
    }
    Ok(out)
}

pub fn check(
    volumes: &[PathBuf],
    output_dir: &Path,
    punch_chunk_bytes: u64,
) -> Result<ArchiveReport> {
    let primary = &volumes[0];
    let sizes: Vec<u64> = volumes
        .iter()
        .map(|p| Ok(std::fs::metadata(win_long_path(p))?.len()))
        .collect::<Result<_>>()?;
    let archive_size: u64 = sizes.iter().sum();

    let reader = open_readonly_concat(volumes)?;
    let archive = ZipArchive::new(reader).map_err(|e| MeltzipError::InvalidArchive(e.to_string()))?;
    let entries = collect_entries(&archive)?;
    let cd_start = archive.central_directory_start();
    let tail_size = archive_size.saturating_sub(cd_start);

    let mut file_count = 0usize;
    let mut dir_count = 0usize;
    let mut total_uncompressed = 0u64;
    let mut has_huge_stored = false;
    let mut warnings = Vec::new();

    for e in &entries {
        if e.is_dir {
            dir_count += 1;
        } else {
            file_count += 1;
            total_uncompressed = total_uncompressed.saturating_add(e.uncompressed_size);
            if e.method == CompressionMethod::Stored && e.compressed_size >= punch_chunk_bytes {
                has_huge_stored = true;
            }
        }
    }

    let source_volume = query_volume_info(primary)?;
    let output_volume = query_volume_info(output_dir)?;
    let on_same_vol = same_volume(primary, output_dir);

    let strategy = if has_huge_stored && source_volume.supports_sparse {
        ExtractionStrategy::ReverseTruncateWithHolePunch
    } else {
        ExtractionStrategy::ReverseTruncate
    };

    if has_huge_stored && !source_volume.supports_sparse {
        warnings.push(format!(
            "Source volume ({}) does not support sparse hole-punching; huge stored entries \
             will only free space after each entry completes.",
            source_volume.filesystem
        ));
    }

    let mut sorted = entries.clone();
    sorted.sort_by_key(|e| e.header_start);
    let mut remaining_archive = cd_start;
    let mut written_so_far = 0u64;
    let mut peak_total = archive_size + tail_size;

    for e in sorted.iter().rev() {
        if e.is_dir {
            continue;
        }
        let chunk_spike = if e.method == CompressionMethod::Stored
            && e.compressed_size >= punch_chunk_bytes
            && source_volume.supports_sparse
        {
            punch_chunk_bytes
        } else {
            e.uncompressed_size
        };
        let spike = remaining_archive
            .saturating_add(written_so_far)
            .saturating_add(chunk_spike)
            .saturating_add(tail_size);
        if spike > peak_total {
            peak_total = spike;
        }
        written_so_far = written_so_far.saturating_add(e.uncompressed_size);
        remaining_archive = remaining_archive.min(e.header_start);
    }

    let extra_needed = if on_same_vol {
        peak_total.saturating_sub(archive_size)
    } else {
        total_uncompressed.saturating_add(tail_size)
    };
    let fits = output_volume.available_bytes
        >= extra_needed.saturating_add(SAFETY_MARGIN_BYTES.min(archive_size));

    Ok(ArchiveReport {
        archive: primary.clone(),
        volumes: volumes.to_vec(),
        format: ArchiveFormat::Zip,
        archive_size,
        entry_count: entries.len(),
        file_count,
        dir_count,
        total_uncompressed_size: Some(total_uncompressed),
        is_solid: false,
        strategy,
        same_volume_as_output: on_same_vol,
        source_volume,
        output_volume,
        estimated_extra_bytes_needed: Some(extra_needed),
        estimated_peak_total_bytes: Some(if on_same_vol {
            peak_total
        } else {
            total_uncompressed
        }),
        fits: Some(fits),
        resumable: true,
        has_pending_journal: journal_path(primary).exists(),
        pending_resume: None,
        solid_blocks: Vec::new(),
        warnings,
    })
}

pub fn extract(
    volumes: Vec<PathBuf>,
    existing_journal: Option<Journal>,
    options: &ExtractOptions,
) -> Result<ExtractOutcome> {
    let primary = volumes[0].clone();
    let j_path = journal_path(&primary);
    let t_path = tail_path(&primary);

    let (mut journal, tail_bytes, resumed) = if let Some(j) = existing_journal {
        j.validate_output_dir(&options.output_dir)?;
        j.validate_prefix(&primary)?;
        let tb = std::fs::read(win_long_path(&t_path)).map_err(|e| {
            MeltzipError::ResumeMismatch(format!(
                "missing tail sidecar {} required for resume: {e}",
                t_path.display()
            ))
        })?;
        (j, tb, true)
    } else {
        let orig_sizes: Vec<u64> = volumes
            .iter()
            .map(|p| Ok(std::fs::metadata(win_long_path(p))?.len()))
            .collect::<Result<_>>()?;
        let total_size: u64 = orig_sizes.iter().sum();

        if !options.force {
            let report = check(&volumes, &options.output_dir, options.punch_chunk_bytes)?;
            if report.fits == Some(false) {
                return Err(MeltzipError::InsufficientSpace {
                    needed: report.estimated_extra_bytes_needed.unwrap_or(total_size),
                    available: report.output_volume.available_bytes,
                    filesystem: report.output_volume.filesystem,
                });
            }
        }

        // Pre-validate paths, protected-file collisions, and overwrite conflicts
        // BEFORE creating sidecars or truncating the tail!
        let protected = build_protected_keys(&volumes);
        let cd_start = {
            let ro = open_readonly_concat(&volumes)?;
            let z = ZipArchive::new(ro).map_err(|e| MeltzipError::InvalidArchive(e.to_string()))?;
            let entries = collect_entries(&z)?;
            for e in &entries {
                let dest = safe_join(&options.output_dir, &e.name)?;
                check_not_protected(&dest, &protected)?;
                if !e.is_dir
                    && options.overwrite == OverwritePolicy::Error
                    && win_long_path(&dest).exists()
                {
                    return Err(MeltzipError::AlreadyExists(dest));
                }
            }
            z.central_directory_start()
        };

        let mut storage_tmp =
            MultiVolumeStorage::open_rw(volumes.clone(), orig_sizes.clone(), total_size, false)?;
        let tb = storage_tmp.read_tail(cd_start)?;
        atomic_write(&t_path, &tb)?;

        let mut j = Journal::new(
            ArchiveFormat::Zip,
            volumes.clone(),
            orig_sizes,
            options.output_dir.clone(),
            Some(cd_start),
        )?;
        j.truncated_to = cd_start;
        j.save_opt(&j_path, options.fsync)?;

        // Immediately truncate off the tail (already safely stored in `.meltzip-tail`).
        // `MultiVolumeStorage` clamps to the actual on-disk length on resume, so one journal save suffices.
        storage_tmp.truncate(cd_start)?;
        drop(storage_tmp);

        (j, tb, false)
    };

    let tail_offset = journal
        .tail_offset
        .ok_or_else(|| MeltzipError::ResumeMismatch("ZIP journal missing tail_offset".to_string()))?;
    let protected = build_protected_keys(&journal.volumes);

    let source_vol = query_volume_info(&primary).ok();
    let want_sparse = source_vol.as_ref().is_some_and(|v| v.supports_sparse);

    let storage = Arc::new(Mutex::new(MultiVolumeStorage::open_rw(
        journal.volumes.clone(),
        journal.original_volume_sizes.clone(),
        journal.truncated_to,
        want_sparse,
    )?));
    journal.truncated_to = storage.lock().unwrap().logical_len();
    let sparse_active = storage.lock().unwrap().sparse_enabled();

    let tail_arc = Arc::new(tail_bytes);
    let overlay = OverlayReader::new(Arc::clone(&storage), tail_offset, (*tail_arc).clone());
    let gap_flag = overlay.gap_zeros_handle();
    gap_flag.store(true, Ordering::Release);
    let mut archive = ZipArchive::new(overlay)
        .map_err(|e| MeltzipError::InvalidArchive(format!("failed to open ZIP via overlay: {e}")))?;
    gap_flag.store(false, Ordering::Release);

    let mut entries = collect_entries(&archive)?;
    entries.sort_by_key(|e| (e.header_start, e.index));

    // Validate no obvious overlapping entry payloads.
    for pair in entries.windows(2) {
        let prev = &pair[0];
        let next = &pair[1];
        if prev.header_start == next.header_start && !prev.is_dir && prev.compressed_size > 0 {
            return Err(MeltzipError::OverlappingEntries);
        }
        let min_prev_end = prev
            .header_start
            .saturating_add(30)
            .saturating_add(prev.compressed_size);
        if !prev.is_dir && min_prev_end > next.header_start {
            return Err(MeltzipError::OverlappingEntries);
        }
    }

    // Re-validate paths (for resumed journals) & seed `seen_paths` with completed entries so
    // older duplicates in reverse order never overwrite newer versions.
    let mut seen_paths: HashSet<String> = HashSet::new();
    for e in &entries {
        let dest = safe_join(&options.output_dir, &e.name)?;
        check_not_protected(&dest, &protected)?;
        if !e.is_dir && journal.completed.contains(&e.index) {
            seen_paths.insert(normalize_for_compare(&dest));
        }
    }
    create_dir_all_long(&options.output_dir)?;

    let has_huge_stored = entries.iter().any(|e| {
        !e.is_dir
            && e.method == CompressionMethod::Stored
            && e.compressed_size >= options.punch_chunk_bytes
    });
    let strategy = if has_huge_stored && sparse_active {
        ExtractionStrategy::ReverseTruncateWithHolePunch
    } else {
        ExtractionStrategy::ReverseTruncate
    };

    let total_uncompressed: u64 = entries.iter().map(|e| e.uncompressed_size).sum();
    options.emit(ProgressEvent::Started {
        format: ArchiveFormat::Zip,
        strategy,
        total_entries: Some(entries.len()),
        total_bytes: Some(total_uncompressed),
        resumed,
    });

    let mut files_extracted = 0usize;
    let mut files_skipped = 0usize;
    let mut dirs_created = 0usize;
    let mut total_bytes_written = 0u64;
    let mut entries_done = journal.completed.len();
    let mut pending_files = 0usize;
    let mut pending_bytes = 0u64;
    let mut pending_truncate: Option<u64> = None;

    let flush_batch = |storage: &Arc<Mutex<MultiVolumeStorage>>,
                       journal: &mut Journal,
                       pending_files: &mut usize,
                       pending_bytes: &mut u64,
                       pending_truncate: &mut Option<u64>,
                       run_checkpoint: bool|
     -> Result<()> {
        if *pending_files == 0 && pending_truncate.is_none() {
            return Ok(());
        }
        let target = pending_truncate.take();
        journal.save_opt(&j_path, options.fsync)?;
        if run_checkpoint {
            options.checkpoint("after_journal_before_truncate")?;
        }
        if let Some(t) = target {
            truncate_to_header(storage, journal, t, options)?;
        }
        *pending_files = 0;
        *pending_bytes = 0;
        Ok(())
    };

    // Determine whether we can use lock-free parallel reverse-batch extraction.
    // Disabled when `threads == 1`, when deterministic checkpoint hooks are attached (tests),
    // or when free disk space on the target volume is tight.
    let eff_threads = options.effective_threads();
    let max_entry_sz = entries
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.uncompressed_size)
        .max()
        .unwrap_or(0);
    let out_free = query_volume_info(&options.output_dir)
        .map(|v| v.available_bytes)
        .unwrap_or(0);
    let parallel_budget: u64 = if eff_threads > 1 && options.on_checkpoint.is_none() {
        if out_free >= max_entry_sz.saturating_mul(2).saturating_add(64 * 1024 * 1024) {
            (out_free / 4).min(256 * 1024 * 1024)
        } else {
            0
        }
    } else {
        0
    };

    let rev_entries: Vec<&ZipPlanEntry> = entries.iter().rev().collect();
    let mut cursor = 0usize;

    // Process strictly in REVERSE order of `header_start` so we can truncate from the tail.
    while cursor < rev_entries.len() {
        let entry = rev_entries[cursor];
        if options.is_cancelled() {
            flush_batch(
                &storage,
                &mut journal,
                &mut pending_files,
                &mut pending_bytes,
                &mut pending_truncate,
                false,
            )?;
        }
        options.checkpoint("before_entry")?;
        if journal.completed.contains(&entry.index) {
            cursor += 1;
            continue;
        }

        // Group up to `eff_threads` independent non-dir, non-chunked-stored entries within
        // `parallel_budget` for concurrent decode + flush + verify.
        if parallel_budget > 0 && eff_threads > 1 {
            let mut batch: Vec<(&ZipPlanEntry, PathBuf)> = Vec::new();
            let mut batch_bytes: u64 = 0;
            let mut scan = cursor;
            while scan < rev_entries.len() && batch.len() < eff_threads {
                let cand = rev_entries[scan];
                if journal.completed.contains(&cand.index) || cand.is_dir {
                    break;
                }
                let is_chunked_stored = cand.method == CompressionMethod::Stored
                    && !cand.encrypted
                    && sparse_active
                    && cand.compressed_size >= options.punch_chunk_bytes.max(SPARSE_ALIGN_BYTES);
                if is_chunked_stored || cand.uncompressed_size < IMMEDIATE_COMMIT_ENTRY_BYTES {
                    break;
                }
                let cand_dest = safe_join(&options.output_dir, &cand.name)?;
                let key = normalize_for_compare(&cand_dest);
                if seen_paths.contains(&key) {
                    break;
                }
                if !batch.is_empty()
                    && batch_bytes.saturating_add(cand.uncompressed_size) > parallel_budget
                {
                    break;
                }
                seen_paths.insert(key);
                batch_bytes = batch_bytes.saturating_add(cand.uncompressed_size);
                batch.push((cand, cand_dest));
                scan += 1;
            }

            if batch.len() >= 2 {
                flush_batch(
                    &storage,
                    &mut journal,
                    &mut pending_files,
                    &mut pending_bytes,
                    &mut pending_truncate,
                    false,
                )?;
                let orig_total = journal.original_total_size;
                let logical_now = storage.lock().unwrap().logical_len();
                let vols_ref = &journal.volumes;
                let orig_sizes_ref = &journal.original_volume_sizes;
                let tail_ref = &tail_arc;

                let outcomes: Vec<Result<StreamWriteResult>> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(batch.len());
                    for &(e_ref, ref dest_ref) in &batch {
                        handles.push(scope.spawn(move || {
                            extract_single_zip_entry_isolated(
                                vols_ref,
                                orig_sizes_ref,
                                orig_total,
                                logical_now,
                                tail_offset,
                                tail_ref,
                                e_ref,
                                dest_ref,
                                resumed,
                                options,
                            )
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| match h.join() {
                            Ok(r) => r,
                            Err(_) => Err(MeltzipError::Codec {
                                format: "ZIP",
                                message: "worker thread panicked".to_string(),
                            }),
                        })
                        .collect()
                });

                // Commit strictly the contiguous leading suffix (descending `header_start`) up to
                // the first hard error so we never truncate past an uncompleted entry.
                let mut first_err: Option<MeltzipError> = None;
                let mut batch_min_hdr: Option<u64> = None;
                for ((e_ref, _), res) in batch.iter().zip(outcomes) {
                    match res {
                        Ok(StreamWriteResult::Ok { bytes_written, .. }) => {
                            files_extracted += 1;
                            total_bytes_written += bytes_written;
                            journal.completed.insert(e_ref.index);
                            entries_done += 1;
                            if first_err.is_none() {
                                batch_min_hdr = Some(
                                    batch_min_hdr
                                        .map_or(e_ref.header_start, |m| m.min(e_ref.header_start)),
                                );
                            }
                            options.emit(ProgressEvent::EntryDone {
                                name: e_ref.name.clone(),
                                bytes_written,
                                entries_done,
                                total_freed: storage.lock().unwrap().total_bytes_freed(),
                            });
                        }
                        Ok(StreamWriteResult::Skipped) => {
                            files_skipped += 1;
                            journal.completed.insert(e_ref.index);
                            entries_done += 1;
                            if first_err.is_none() {
                                batch_min_hdr = Some(
                                    batch_min_hdr
                                        .map_or(e_ref.header_start, |m| m.min(e_ref.header_start)),
                                );
                            }
                            options.emit(ProgressEvent::EntrySkipped {
                                name: e_ref.name.clone(),
                                reason: "already exists",
                            });
                        }
                        Ok(StreamWriteResult::Damaged {
                            bytes_written,
                            saved_as,
                            reason,
                        }) => {
                            total_bytes_written += bytes_written;
                            journal.damaged.push(DamagedEntryRecord {
                                index: e_ref.index,
                                name: e_ref.name.clone(),
                                saved_as: saved_as.clone(),
                                reason: reason.clone(),
                            });
                            journal.completed.insert(e_ref.index);
                            entries_done += 1;
                            if first_err.is_none() {
                                batch_min_hdr = Some(
                                    batch_min_hdr
                                        .map_or(e_ref.header_start, |m| m.min(e_ref.header_start)),
                                );
                            }
                            options.emit(ProgressEvent::EntryDamaged {
                                name: e_ref.name.clone(),
                                saved_as,
                                reason,
                            });
                        }
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                }
                journal.save_opt(&j_path, options.fsync)?;
                if let Some(t) = batch_min_hdr {
                    truncate_to_header(&storage, &mut journal, t, options)?;
                }
                if let Some(e) = first_err {
                    return Err(e);
                }
                cursor = scan;
                continue;
            } else if let Some((_, dest0)) = batch.first() {
                seen_paths.remove(&normalize_for_compare(dest0));
            }
        }

        cursor += 1;
        let dest = safe_join(&options.output_dir, &entry.name)?;

        if entry.is_dir {
            create_dir_all_long(&dest)?;
            dirs_created += 1;
            journal.completed.insert(entry.index);
            entries_done += 1;
            pending_files += 1;
            pending_truncate = Some(
                pending_truncate
                    .map_or(entry.header_start, |p| p.min(entry.header_start)),
            );
            if pending_files >= JOURNAL_BATCH_FILES {
                flush_batch(
                    &storage,
                    &mut journal,
                    &mut pending_files,
                    &mut pending_bytes,
                    &mut pending_truncate,
                    true,
                )?;
            }
            options.emit(ProgressEvent::EntryDone {
                name: entry.name.clone(),
                bytes_written: 0,
                entries_done,
                total_freed: storage.lock().unwrap().total_bytes_freed(),
            });
            continue;
        }

        // Duplicate entry handling: in reverse order, the newer (later-offset) entry was already
        // processed first, so skip older duplicates to match standard ZIP extractor semantics.
        let dest_key = normalize_for_compare(&dest);
        if !seen_paths.insert(dest_key) {
            files_skipped += 1;
            journal.completed.insert(entry.index);
            entries_done += 1;
            pending_files += 1;
            pending_bytes += entry.compressed_size;
            pending_truncate = Some(
                pending_truncate
                    .map_or(entry.header_start, |p| p.min(entry.header_start)),
            );
            if entry.compressed_size >= IMMEDIATE_COMMIT_ENTRY_BYTES
                || pending_files >= JOURNAL_BATCH_FILES
                || pending_bytes >= JOURNAL_BATCH_BYTES
            {
                flush_batch(
                    &storage,
                    &mut journal,
                    &mut pending_files,
                    &mut pending_bytes,
                    &mut pending_truncate,
                    true,
                )?;
            }
            options.emit(ProgressEvent::EntrySkipped {
                name: entry.name.clone(),
                reason: "older duplicate entry",
            });
            continue;
        }

        let use_chunked_stored = entry.method == CompressionMethod::Stored
            && !entry.encrypted
            && sparse_active
            && entry.compressed_size >= options.punch_chunk_bytes.max(SPARSE_ALIGN_BYTES);

        let write_outcome = if use_chunked_stored {
            extract_stored_chunked(&storage, entry, &dest, &mut journal, &j_path, resumed, options)?
        } else {
            let open_res = if let Some(pw) = &options.password {
                if entry.encrypted {
                    archive.by_index_decrypt(entry.index, pw.as_bytes())
                } else {
                    archive.by_index(entry.index)
                }
            } else {
                if entry.encrypted {
                    return Err(MeltzipError::PasswordRequired(entry.name.clone()));
                }
                archive.by_index(entry.index)
            };

            match open_res {
                Ok(mut zf) => extract_reader_to_file_sized(
                    &mut zf,
                    &dest,
                    entry.uncompressed_size,
                    options,
                    "ZIP",
                    entry.mtime,
                    resumed,
                )?,
                Err(e) if is_zip_password_err(&e) => {
                    return Err(MeltzipError::PasswordRequired(format!("{}: {e}", entry.name)));
                }
                Err(e) if options.skip_damaged => StreamWriteResult::Damaged {
                    bytes_written: 0,
                    saved_as: None,
                    reason: format!("failed to open ZIP entry header/codec: {e}"),
                },
                Err(e) => {
                    return Err(MeltzipError::Codec {
                        format: "ZIP",
                        message: format!("{}: {e}", entry.name),
                    });
                }
            }
        };

        let is_large_entry = entry.compressed_size >= IMMEDIATE_COMMIT_ENTRY_BYTES
            || entry.uncompressed_size >= IMMEDIATE_COMMIT_ENTRY_BYTES;

        match write_outcome {
            StreamWriteResult::Ok { bytes_written, .. } => {
                files_extracted += 1;
                total_bytes_written += bytes_written;
                journal.completed.insert(entry.index);
                journal.in_progress_stored = None;
                entries_done += 1;
                pending_files += 1;
                pending_bytes += entry.compressed_size.max(bytes_written);
                pending_truncate = Some(
                    pending_truncate
                        .map_or(entry.header_start, |p| p.min(entry.header_start)),
                );

                if is_large_entry
                    || use_chunked_stored
                    || pending_files >= JOURNAL_BATCH_FILES
                    || pending_bytes >= JOURNAL_BATCH_BYTES
                {
                    flush_batch(
                        &storage,
                        &mut journal,
                        &mut pending_files,
                        &mut pending_bytes,
                        &mut pending_truncate,
                        true,
                    )?;
                }

                options.emit(ProgressEvent::EntryDone {
                    name: entry.name.clone(),
                    bytes_written,
                    entries_done,
                    total_freed: storage.lock().unwrap().total_bytes_freed(),
                });
                options.checkpoint("after_entry_complete")?;
            }
            StreamWriteResult::Skipped => {
                files_skipped += 1;
                journal.completed.insert(entry.index);
                journal.in_progress_stored = None;
                entries_done += 1;
                pending_files += 1;
                pending_bytes += entry.compressed_size;
                pending_truncate = Some(
                    pending_truncate
                        .map_or(entry.header_start, |p| p.min(entry.header_start)),
                );
                if is_large_entry
                    || pending_files >= JOURNAL_BATCH_FILES
                    || pending_bytes >= JOURNAL_BATCH_BYTES
                {
                    flush_batch(
                        &storage,
                        &mut journal,
                        &mut pending_files,
                        &mut pending_bytes,
                        &mut pending_truncate,
                        true,
                    )?;
                }
                options.emit(ProgressEvent::EntrySkipped {
                    name: entry.name.clone(),
                    reason: "already exists",
                });
                options.checkpoint("after_entry_complete")?;
            }
            StreamWriteResult::Damaged {
                bytes_written,
                saved_as,
                reason,
            } => {
                total_bytes_written += bytes_written;
                journal.damaged.push(DamagedEntryRecord {
                    index: entry.index,
                    name: entry.name.clone(),
                    saved_as: saved_as.clone(),
                    reason: reason.clone(),
                });
                journal.completed.insert(entry.index);
                journal.in_progress_stored = None;
                entries_done += 1;
                pending_files += 1;
                pending_truncate = Some(
                    pending_truncate
                        .map_or(entry.header_start, |p| p.min(entry.header_start)),
                );
                flush_batch(
                    &storage,
                    &mut journal,
                    &mut pending_files,
                    &mut pending_bytes,
                    &mut pending_truncate,
                    false,
                )?;
                options.emit(ProgressEvent::EntryDamaged {
                    name: entry.name.clone(),
                    saved_as,
                    reason,
                });
            }
        }
    }

    // Flush any remaining batched tiny entries before finalizing.
    flush_batch(
        &storage,
        &mut journal,
        &mut pending_files,
        &mut pending_bytes,
        &mut pending_truncate,
        false,
    )?;

    drop(archive);

    let (freed_trunc, freed_punch) = {
        let mut st = storage.lock().unwrap();
        let remaining = st.logical_len();
        if options.remove_archive_on_finish {
            st.remove_all_volumes();
        }
        (
            st.bytes_freed_truncate()
                + if options.remove_archive_on_finish {
                    remaining
                } else {
                    0
                }
                + journal.original_total_size.saturating_sub(tail_offset) * u64::from(!resumed),
            st.bytes_freed_punch(),
        )
    };

    let damaged = journal.damaged.clone();
    let damaged_log_path = write_damaged_log(&options.output_dir, &damaged)?;

    if options.remove_archive_on_finish {
        cleanup_sidecars(&primary);
    }

    Ok(ExtractOutcome {
        format: ArchiveFormat::Zip,
        strategy,
        files_extracted,
        files_skipped,
        dirs_created,
        bytes_written: total_bytes_written,
        bytes_freed_truncate: freed_trunc,
        bytes_freed_punch: freed_punch,
        original_archive_size: journal.original_total_size,
        resumed,
        damaged,
        damaged_log_path,
    })
}

fn truncate_to_header(
    storage: &Arc<Mutex<MultiVolumeStorage>>,
    journal: &mut Journal,
    header_start: u64,
    options: &ExtractOptions,
) -> Result<()> {
    let new_len = header_start.min(journal.truncated_to);
    let (prev_len, total_freed) = {
        let mut st = storage.lock().unwrap();
        let prev = st.logical_len();
        if new_len < prev {
            st.truncate(new_len)?;
        }
        (prev, st.total_bytes_freed())
    };
    if new_len < prev_len {
        journal.truncated_to = new_len;
        options.emit(ProgressEvent::SpaceFreed {
            freed_delta: prev_len - new_len,
            total_freed,
            via: "truncate",
        });
    }
    Ok(())
}

fn is_zip_password_err(e: &zip::result::ZipError) -> bool {
    let s = e.to_string().to_ascii_lowercase();
    s.contains("password") || s.contains("invalid password")
}

/// Stream a large uncompressed (Stored) ZIP entry with mid-entry NTFS hole-punching
/// and exact byte-offset resumability.
fn extract_stored_chunked(
    storage: &Arc<Mutex<MultiVolumeStorage>>,
    entry: &ZipPlanEntry,
    dest: &Path,
    journal: &mut Journal,
    j_path: &Path,
    resumed: bool,
    options: &ExtractOptions,
) -> Result<StreamWriteResult> {
    let part_path = append_suffix(dest, ".meltzip-part");
    let lp_part = win_long_path(&part_path);
    let lp_dest = win_long_path(dest);
    let total_len = entry.compressed_size;

    // If a previous crash occurred right AFTER renaming `.meltzip-part` -> `dest` (before marking
    // `completed`), verify `dest` directly instead of re-reading already-punched zeros from disk!
    if let Some(ip) = &journal.in_progress_stored
        && ip.entry_index == entry.index
        && !lp_part.exists()
    {
        if ip.bytes_written == total_len && lp_dest.exists() {
            let (actual_hash, actual_crc) = hash_and_crc_file(dest)?;
            let actual_len = std::fs::metadata(&lp_dest)?.len();
            let actual_hex = blake3::Hash::from(actual_hash).to_hex().to_string();
            let hash_ok = ip
                .expected_hash
                .as_deref()
                .is_none_or(|exp| exp == actual_hex);
            if actual_len == total_len && actual_crc == entry.crc32 && hash_ok {
                return Ok(StreamWriteResult::Ok {
                    bytes_written: total_len,
                    hash: actual_hash,
                });
            }
            return Err(MeltzipError::VerificationFailed {
                path: dest.to_path_buf(),
                reason: "file landed before crash but no longer matches saved BLAKE3/CRC32 hash"
                    .to_string(),
            });
        }
        if ip.punched_up_to > 0 {
            return Err(MeltzipError::ResumeMismatch(format!(
                "missing partial file {} after {} bytes of {} were already hole-punched",
                part_path.display(),
                ip.punched_up_to,
                entry.name
            )));
        }
    }

    if check_pre_overwrite(dest, options, resumed)? {
        return Ok(StreamWriteResult::Skipped);
    }

    let mut lfh = [0u8; 30];
    let n = storage.lock().unwrap().read_at(entry.header_start, &mut lfh)?;
    if n < 30 || lfh[..4] != [0x50, 0x4B, 0x03, 0x04] {
        if options.skip_damaged {
            return Ok(StreamWriteResult::Damaged {
                bytes_written: 0,
                saved_as: None,
                reason: "invalid ZIP local file header".to_string(),
            });
        }
        return Err(MeltzipError::InvalidArchive(format!(
            "invalid ZIP local header for {}",
            entry.name
        )));
    }
    let name_len = u16::from_le_bytes([lfh[26], lfh[27]]) as u64;
    let extra_len = u16::from_le_bytes([lfh[28], lfh[29]]) as u64;
    let data_start = entry.header_start + 30 + name_len + extra_len;

    if let Some(parent) = dest.parent() {
        create_dir_all_long(parent)?;
    }

    let (mut written, mut punched_up_to) = match &journal.in_progress_stored {
        Some(ip) if ip.entry_index == entry.index && lp_part.exists() => {
            (ip.bytes_written, ip.punched_up_to)
        }
        _ => (0u64, 0u64),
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
                    .read_at(data_start + written, &mut buf[..want])?;
                if got == 0 {
                    if options.skip_damaged {
                        if options.fsync {
                out.sync_all()?;
            }
                        drop(out);
                        let damaged_path = append_suffix(dest, ".damaged");
                        rename_retry(&part_path, &damaged_path)?;
                        return Ok(StreamWriteResult::Damaged {
                            bytes_written: written,
                            saved_as: Some(damaged_path.to_string_lossy().into_owned()),
                            reason: "unexpected EOF inside stored ZIP entry".to_string(),
                        });
                    }
                    return Err(MeltzipError::InvalidArchive(format!(
                        "unexpected EOF inside stored entry {}",
                        entry.name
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
                entry_index: entry.index,
                name: entry.name.clone(),
                bytes_written: written,
                punched_up_to,
                expected_hash: None,
            });
            journal.save_opt(j_path, options.fsync)?;

            // Punch `[data_start + punched_up_to .. data_start + written)` aligned up/down to 64 KiB.
            // Because `punch_hole_aligned` aligns `start` up, the local header before `data_start` stays intact.
            let punch_start = data_start + punched_up_to;
            let punch_end = align_down(data_start + written, SPARSE_ALIGN_BYTES);
            if punch_end > punch_start {
                let freed = storage.lock().unwrap().punch_hole(punch_start, punch_end)?;
                if freed > 0 {
                    punched_up_to = punch_end - data_start;
                    journal.punched_ranges.push(ByteRange {
                        start: punch_start,
                        end: punch_end,
                    });
                    if let Some(ip) = journal.in_progress_stored.as_mut() {
                        ip.punched_up_to = punched_up_to;
                    }
                    journal.save_opt(j_path, options.fsync)?;
                    options.emit(ProgressEvent::SpaceFreed {
                        freed_delta: freed,
                        total_freed: storage.lock().unwrap().total_bytes_freed(),
                        via: "hole_punch",
                    });
                }
            }
            options.checkpoint("after_stored_chunk")?;
        }
        if options.preserve_mtime
            && let Some(t) = entry.mtime
        {
            let _ = out.set_modified(t);
        }
        out.sync_all()?;
    }

    let (hash, crc) = hash_and_crc_file(&part_path)?;
    if crc != entry.crc32 {
        if options.skip_damaged {
            let damaged_path = append_suffix(dest, ".damaged");
            rename_retry(&part_path, &damaged_path)?;
            return Ok(StreamWriteResult::Damaged {
                bytes_written: written,
                saved_as: Some(damaged_path.to_string_lossy().into_owned()),
                reason: format!(
                    "CRC32 mismatch (expected {:08x}, got {:08x})",
                    entry.crc32, crc
                ),
            });
        }
        return Err(MeltzipError::VerificationFailed {
            path: part_path,
            reason: format!(
                "CRC32 mismatch (expected {:08x}, got {:08x})",
                entry.crc32, crc
            ),
        });
    }

    // Persist `expected_hash` BEFORE renaming `.meltzip-part` -> `dest` so a crash right after
    // rename can verify `dest` directly instead of re-reading already-punched archive bytes.
    journal.in_progress_stored = Some(InProgressStoredEntry {
        entry_index: entry.index,
        name: entry.name.clone(),
        bytes_written: written,
        punched_up_to,
        expected_hash: Some(blake3::Hash::from(hash).to_hex().to_string()),
    });
    journal.save_opt(j_path, options.fsync)?;

    finalize_part_file(&part_path, dest, written, &hash, entry.mtime, resumed, options)?;
    Ok(StreamWriteResult::Ok {
        bytes_written: written,
        hash,
    })
}

fn hash_and_crc_file(path: &Path) -> Result<([u8; 32], u32)> {
    let mut f = retry_transient_io(|| open_sequential_ro(path))?;
    let mut b3 = blake3::Hasher::new();
    let mut crc = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        b3.update(&buf[..n]);
        crc.update(&buf[..n]);
    }
    Ok((*b3.finalize().as_bytes(), crc.finalize()))
}

/// Lock-free read-only overlay combining per-worker `ReadOnlyConcat` handles with the shared
/// in-memory ZIP tail sidecar. Used strictly inside `std::thread::scope` and dropped before truncate.
struct ReadOnlyTailOverlay {
    concat: ReadOnlyConcat,
    original_total: u64,
    logical_len: u64,
    tail_offset: u64,
    tail_bytes: Arc<Vec<u8>>,
    pos: u64,
    allow_gap_zeros: Arc<AtomicBool>,
}

impl Read for ReadOnlyTailOverlay {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.pos >= self.original_total {
            return Ok(0);
        }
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
        if self.pos >= self.logical_len {
            if self.allow_gap_zeros.load(Ordering::Acquire) {
                let z = buf.len().min((self.tail_offset - self.pos) as usize);
                buf[..z].fill(0);
                self.pos += z as u64;
                return Ok(z);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "attempted to read truncated region",
            ));
        }
        let body_limit = (self.logical_len.min(self.tail_offset) - self.pos) as usize;
        let want = buf.len().min(body_limit);
        self.concat.seek(SeekFrom::Start(self.pos))?;
        let n = self.concat.read(&mut buf[..want])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ReadOnlyTailOverlay {
    fn seek(&mut self, style: SeekFrom) -> std::io::Result<u64> {
        let next: i128 = match style {
            SeekFrom::Start(o) => o as i128,
            SeekFrom::End(d) => self.original_total as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if next < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid seek to negative position",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_single_zip_entry_isolated(
    volumes: &[PathBuf],
    orig_sizes: &[u64],
    original_total: u64,
    logical_len: u64,
    tail_offset: u64,
    tail_bytes: &Arc<Vec<u8>>,
    entry: &ZipPlanEntry,
    dest: &Path,
    resumed: bool,
    options: &ExtractOptions,
) -> Result<StreamWriteResult> {
    let mut active_vols = Vec::new();
    let mut acc = 0u64;
    for (v, &sz) in volumes.iter().zip(orig_sizes) {
        if acc >= logical_len || !win_long_path(v).exists() {
            break;
        }
        active_vols.push(v.clone());
        acc += sz;
    }
    let concat = open_readonly_concat(&active_vols)?;
    let gap_flag = Arc::new(AtomicBool::new(true));
    let raw = ReadOnlyTailOverlay {
        concat,
        original_total,
        logical_len,
        tail_offset,
        tail_bytes: Arc::clone(tail_bytes),
        pos: 0,
        allow_gap_zeros: Arc::clone(&gap_flag),
    };
    let buffered = BufReader::with_capacity(1024 * 1024, raw);
    let mut archive = ZipArchive::new(buffered)
        .map_err(|e| MeltzipError::InvalidArchive(format!("worker failed to open ZIP: {e}")))?;
    gap_flag.store(false, Ordering::Release);

    let open_res = if let Some(pw) = &options.password {
        if entry.encrypted {
            archive.by_index_decrypt(entry.index, pw.as_bytes())
        } else {
            archive.by_index(entry.index)
        }
    } else {
        if entry.encrypted {
            return Err(MeltzipError::PasswordRequired(entry.name.clone()));
        }
        archive.by_index(entry.index)
    };

    match open_res {
        Ok(mut zf) => extract_reader_to_file_sized(
            &mut zf,
            dest,
            entry.uncompressed_size,
            options,
            "ZIP",
            entry.mtime,
            resumed,
        ),
        Err(e) if is_zip_password_err(&e) => {
            Err(MeltzipError::PasswordRequired(format!("{}: {e}", entry.name)))
        }
        Err(e) if options.skip_damaged => Ok(StreamWriteResult::Damaged {
            bytes_written: 0,
            saved_as: None,
            reason: format!("failed to open ZIP entry header/codec: {e}"),
        }),
        Err(e) => Err(MeltzipError::Codec {
            format: "ZIP",
            message: format!("{}: {e}", entry.name),
        }),
    }
}

/// Lightweight read-only concatenated reader for `check` and `list` (works on read-only archives).
pub(crate) struct ReadOnlyConcat {
    files: Vec<std::fs::File>,
    sizes: Vec<u64>,
    starts: Vec<u64>,
    total: u64,
    pos: u64,
}

pub(crate) fn open_readonly_concat(volumes: &[PathBuf]) -> Result<ReadOnlyConcat> {
    let mut files = Vec::with_capacity(volumes.len());
    let mut sizes = Vec::with_capacity(volumes.len());
    let mut starts = Vec::with_capacity(volumes.len());
    let mut acc = 0u64;
    for v in volumes {
        let f = open_sequential_ro(v)?;
        let sz = f.metadata()?.len();
        starts.push(acc);
        sizes.push(sz);
        files.push(f);
        acc += sz;
    }
    Ok(ReadOnlyConcat {
        files,
        sizes,
        starts,
        total: acc,
        pos: 0,
    })
}

impl Read for ReadOnlyConcat {
    fn read(&mut self, mut buf: &mut [u8]) -> std::io::Result<usize> {
        let mut total_read = 0usize;
        while !buf.is_empty() && self.pos < self.total {
            let idx = self.starts.partition_point(|&s| s <= self.pos);
            if idx == 0 {
                break;
            }
            let v = idx - 1;
            let local = self.pos - self.starts[v];
            let avail = self.sizes[v].saturating_sub(local);
            if avail == 0 {
                break;
            }
            self.files[v].seek(SeekFrom::Start(local))?;
            let want = buf.len().min(avail as usize);
            let n = self.files[v].read(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            self.pos += n as u64;
            total_read += n;
            buf = &mut buf[n..];
        }
        Ok(total_read)
    }
}

impl Seek for ReadOnlyConcat {
    fn seek(&mut self, style: SeekFrom) -> std::io::Result<u64> {
        let next: i128 = match style {
            SeekFrom::Start(o) => o as i128,
            SeekFrom::End(d) => self.total as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if next < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid seek to negative position",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}
