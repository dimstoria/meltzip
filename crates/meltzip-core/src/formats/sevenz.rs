use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use lzma_rust2::Lzma2Reader;
use sevenz_rust2::{
    Archive, ArchiveEntry, BlockDecoder, EncoderMethod, Password, SIGNATURE_HEADER_SIZE,
};

use crate::error::{Result, MeltzipError};
use crate::format::ArchiveFormat;
use crate::formats::zip::open_readonly_concat;
use crate::formats::{
    ExtractOptions, ExtractOutcome, OverwritePolicy, ProgressEvent, StreamWriteResult,
    build_protected_keys, check_pre_overwrite, create_dir_all_long, extract_reader_to_file,
    write_damaged_log,
};
use crate::fs_ops::{
    SPARSE_ALIGN_BYTES, align_down, atomic_write, query_volume_info, same_volume, win_long_path,
};
use crate::journal::{
    ByteRange, DamagedEntryRecord, Journal, SevenZRestartState, cleanup_sidecars, journal_path,
    tail_path,
};
use crate::path_safe::{check_not_protected, normalize_for_compare, safe_join};
use crate::plan::{ArchiveReport, EntrySummary, ExtractionStrategy, SolidBlockReport};
use crate::reader::{MultiVolumeStorage, OverlayReader};

const SAFETY_MARGIN_BYTES: u64 = 16 * 1024 * 1024;
const LZMA2_METHOD_ID: &[u8] = EncoderMethod::ID_LZMA2;

#[derive(Debug, Clone)]
struct BlockLayout {
    block_index: usize,
    packed_start: u64,
    packed_size: u64,
    unpacked_size: u64,
    file_count: usize,
    codec: String,
    is_pure_lzma2: bool,
    lzma2_dict_size: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
pub struct Lzma2RestartPoint {
    pub packed_offset: u64,
    pub unpacked_offset: u64,
}

/// Decode the 1-byte LZMA2 dictionary-size property byte (7z/XZ standard).
pub fn lzma2_dict_size_from_props(props: &[u8]) -> Option<u32> {
    let p = *props.first()?;
    if p > 40 {
        None
    } else if p == 40 {
        Some(u32::MAX)
    } else {
        Some((2u32 | u32::from(p & 1)) << (u32::from(p / 2) + 11))
    }
}

fn entry_mtime(entry: &ArchiveEntry) -> Option<SystemTime> {
    if entry.has_last_modified_date {
        Some(SystemTime::from(entry.last_modified_date()))
    } else {
        None
    }
}

/// Scan the 32-byte 7z signature header to find `next_header_offset` (relative to byte 32).
fn read_next_header_abs_offset<R: Read + Seek>(r: &mut R) -> Result<u64> {
    r.seek(SeekFrom::Start(0))?;
    let mut hdr = [0u8; 32];
    r.read_exact(&mut hdr)?;
    if hdr[..6] != [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C] {
        return Err(MeltzipError::InvalidArchive("invalid 7z signature".to_string()));
    }
    let next_off = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
    Ok(SIGNATURE_HEADER_SIZE.saturating_add(next_off))
}

fn compute_block_layouts(archive: &Archive) -> Vec<BlockLayout> {
    let num_blocks = archive.blocks.len();
    let first_ps_slice = archive.stream_map.block_first_pack_stream_index();
    let ps_offsets = archive.stream_map.pack_stream_offsets();
    let pack_sizes = archive.pack_sizes();
    let base = SIGNATURE_HEADER_SIZE.saturating_add(archive.pack_pos());

    let mut layouts = Vec::with_capacity(num_blocks);
    for (b, block) in archive.blocks.iter().enumerate() {
        let first_ps = first_ps_slice.get(b).copied().unwrap_or(0);
        let next_ps = first_ps_slice
            .get(b + 1)
            .copied()
            .unwrap_or(pack_sizes.len());
        let rel_start = ps_offsets.get(first_ps).copied().unwrap_or(0);
        let packed_size: u64 = pack_sizes[first_ps..next_ps].iter().sum();

        let file_count = archive
            .stream_map
            .file_block_index
            .iter()
            .filter(|&&fb| fb == Some(b))
            .count();

        let codec_names: Vec<String> = block
            .coders
            .iter()
            .map(|c| {
                EncoderMethod::by_id(c.encoder_method_id())
                    .map(|m| m.name().to_string())
                    .unwrap_or_else(|| format!("{:02X?}", c.encoder_method_id()))
            })
            .collect();
        let is_pure_lzma2 =
            block.coders.len() == 1 && block.coders[0].encoder_method_id() == LZMA2_METHOD_ID;
        let lzma2_dict_size = if is_pure_lzma2 {
            lzma2_dict_size_from_props(block.coders[0].properties())
        } else {
            None
        };

        layouts.push(BlockLayout {
            block_index: b,
            packed_start: base.saturating_add(rel_start),
            packed_size,
            unpacked_size: block.get_unpack_size(),
            file_count,
            codec: codec_names.join("+"),
            is_pure_lzma2,
            lzma2_dict_size,
        });
    }
    layouts
}

/// Scan an LZMA2 packed stream's 1-byte chunk headers (without decompressing) to locate
/// dictionary-reset restart points. Returns `None` if an invalid control byte is encountered.
pub fn scan_lzma2_restart_points<R: Read + Seek>(
    reader: &mut R,
    stream_start: u64,
    stream_len: u64,
) -> Option<Vec<Lzma2RestartPoint>> {
    scan_lzma2_restart_points_from(reader, stream_start, stream_len, 0, 0)
}

fn scan_lzma2_restart_points_from<R: Read + Seek>(
    reader: &mut R,
    stream_start: u64,
    stream_len: u64,
    start_packed: u64,
    start_unpacked: u64,
) -> Option<Vec<Lzma2RestartPoint>> {
    let mut points = Vec::new();
    let mut pos = start_packed;
    let mut unpacked = start_unpacked;
    let mut hdr = [0u8; 6];

    while pos < stream_len {
        reader.seek(SeekFrom::Start(stream_start + pos)).ok()?;
        let mut ctrl_buf = [0u8; 1];
        reader.read_exact(&mut ctrl_buf).ok()?;
        let ctrl = ctrl_buf[0];

        if ctrl == 0x00 {
            break;
        } else if ctrl == 0x01 || ctrl == 0x02 {
            if pos + 3 > stream_len {
                return None;
            }
            reader.read_exact(&mut hdr[..2]).ok()?;
            let size = u16::from_be_bytes([hdr[0], hdr[1]]) as u64 + 1;
            if ctrl == 0x01 {
                points.push(Lzma2RestartPoint {
                    packed_offset: pos,
                    unpacked_offset: unpacked,
                });
            }
            pos = pos.checked_add(3 + size)?;
            unpacked = unpacked.checked_add(size)?;
        } else if ctrl >= 0x80 {
            let reset_mode = (ctrl >> 5) & 0x03;
            let has_props = reset_mode >= 2;
            let resets_dict = reset_mode == 3;
            let extra = if has_props { 5u64 } else { 4u64 };
            if pos + 1 + extra > stream_len {
                return None;
            }
            reader.read_exact(&mut hdr[..extra as usize]).ok()?;
            let uncomp_hi = ((ctrl & 0x1F) as u64) << 16;
            let uncomp_lo = u16::from_be_bytes([hdr[0], hdr[1]]) as u64;
            let uncomp_sz = uncomp_hi + uncomp_lo + 1;
            let comp_sz = u16::from_be_bytes([hdr[2], hdr[3]]) as u64 + 1;

            if resets_dict {
                points.push(Lzma2RestartPoint {
                    packed_offset: pos,
                    unpacked_offset: unpacked,
                });
            }
            pos = pos.checked_add(1 + extra + comp_sz)?;
            unpacked = unpacked.checked_add(uncomp_sz)?;
        } else {
            return None;
        }
    }

    Some(points)
}

fn make_password(pw: &Option<String>) -> Password {
    match pw {
        Some(s) => Password::from(s.as_str()),
        None => Password::empty(),
    }
}

pub fn list(volumes: &[PathBuf], password: &Option<String>) -> Result<Vec<EntrySummary>> {
    let mut ro = open_readonly_concat(volumes)?;
    let pw = make_password(password);
    let archive = Archive::read(&mut ro, &pw).map_err(|e| map_7z_err(e, "list"))?;
    let mut out = Vec::with_capacity(archive.files.len());
    for (i, f) in archive.files.iter().enumerate() {
        let method = archive
            .stream_map
            .file_block_index
            .get(i)
            .and_then(|&b| b)
            .and_then(|b| archive.blocks.get(b))
            .map(|blk| {
                blk.coders
                    .iter()
                    .map(|c| {
                        EncoderMethod::by_id(c.encoder_method_id())
                            .map(|m| m.name().to_string())
                            .unwrap_or_else(|| format!("{:02X?}", c.encoder_method_id()))
                    })
                    .collect::<Vec<_>>()
                    .join("+")
            })
            .unwrap_or_else(|| "none".to_string());
        out.push(EntrySummary {
            index: i,
            name: f.name().to_string(),
            is_dir: f.is_directory(),
            uncompressed_size: Some(f.size()),
            compressed_size: if f.compressed_size > 0 {
                Some(f.compressed_size)
            } else {
                None
            },
            encrypted: archive.is_file_encrypted(i),
            method,
        });
    }
    Ok(out)
}

pub fn check(
    volumes: &[PathBuf],
    output_dir: &Path,
    password: &Option<String>,
    solid_block_scan_threshold: u64,
) -> Result<ArchiveReport> {
    let primary = &volumes[0];
    let archive_size: u64 = volumes
        .iter()
        .map(|p| Ok(std::fs::metadata(win_long_path(p))?.len()))
        .collect::<Result<Vec<u64>>>()?
        .into_iter()
        .sum();

    let mut ro = open_readonly_concat(volumes)?;
    let next_hdr_abs = read_next_header_abs_offset(&mut ro)?;
    let pw = make_password(password);
    let archive = Archive::read(&mut ro, &pw).map_err(|e| map_7z_err(e, "check"))?;
    let layouts = compute_block_layouts(&archive);

    let data_end = SIGNATURE_HEADER_SIZE
        .saturating_add(archive.pack_pos())
        .saturating_add(archive.pack_sizes().iter().sum::<u64>());
    let tail_offset = data_end.min(next_hdr_abs).min(archive_size);
    let tail_size = archive_size.saturating_sub(tail_offset);

    let source_volume = query_volume_info(primary)?;
    let output_volume = query_volume_info(output_dir)?;
    let on_same_vol = same_volume(primary, output_dir);

    let mut solid_blocks = Vec::new();
    let mut warnings = Vec::new();
    let mut any_progressive_solid = false;

    for blk in &layouts {
        let is_large = blk.unpacked_size >= solid_block_scan_threshold
            || blk.packed_size >= solid_block_scan_threshold;
        if blk.file_count > 1 || is_large {
            let restart_points = if is_large && blk.is_pure_lzma2 {
                scan_lzma2_restart_points(&mut ro, blk.packed_start, blk.packed_size)
                    .map(|pts| pts.len())
            } else {
                None
            };
            let supports_progressive = is_large
                && blk.is_pure_lzma2
                && blk.lzma2_dict_size.is_some()
                && source_volume.supports_sparse
                && restart_points.unwrap_or(0) > 1;
            if supports_progressive {
                any_progressive_solid = true;
            }
            if is_large && !supports_progressive {
                warnings.push(format!(
                    "Large 7z block #{} ({} bytes unpacked, codec {}) cannot free space \
                     progressively during extraction.",
                    blk.block_index, blk.unpacked_size, blk.codec
                ));
            }
            if is_large {
                solid_blocks.push(SolidBlockReport {
                    block_index: blk.block_index,
                    file_count: blk.file_count,
                    packed_offset: blk.packed_start,
                    packed_size: blk.packed_size,
                    unpacked_size: blk.unpacked_size,
                    codec: blk.codec.clone(),
                    restart_points,
                    supports_progressive_free: supports_progressive,
                });
            }
        }
    }

    let file_count = archive.files.iter().filter(|f| !f.is_directory()).count();
    let dir_count = archive.files.len() - file_count;
    let total_uncompressed: u64 = archive.files.iter().map(|f| f.size()).sum();

    let strategy = if any_progressive_solid {
        ExtractionStrategy::ReverseTruncateWithHolePunch
    } else {
        ExtractionStrategy::ReverseTruncate
    };

    let mut sorted = layouts.clone();
    sorted.sort_by_key(|b| b.packed_start);
    let mut remaining_archive = tail_offset;
    let mut written_so_far = 0u64;
    let mut peak_total = archive_size + tail_size;
    for blk in sorted.iter().rev() {
        let spike = remaining_archive
            .saturating_add(written_so_far)
            .saturating_add(blk.unpacked_size)
            .saturating_add(tail_size);
        if spike > peak_total {
            peak_total = spike;
        }
        written_so_far = written_so_far.saturating_add(blk.unpacked_size);
        remaining_archive = remaining_archive.min(blk.packed_start);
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
        format: ArchiveFormat::SevenZ,
        archive_size,
        entry_count: archive.files.len(),
        file_count,
        dir_count,
        total_uncompressed_size: Some(total_uncompressed),
        is_solid: archive.is_solid,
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
        solid_blocks,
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
    let pw = make_password(&options.password);

    let (mut journal, tail_bytes, resumed) = if let Some(j) = existing_journal {
        j.validate_output_dir(&options.output_dir)?;
        j.validate_prefix(&primary)?;
        let tb = std::fs::read(win_long_path(&t_path)).map_err(|e| {
            MeltzipError::ResumeMismatch(format!(
                "missing 7z tail sidecar {} required for resume: {e}",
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
            let report = check(
                &volumes,
                &options.output_dir,
                &options.password,
                options.solid_block_scan_threshold,
            )?;
            if report.fits == Some(false) {
                return Err(MeltzipError::InsufficientSpace {
                    needed: report.estimated_extra_bytes_needed.unwrap_or(total_size),
                    available: report.output_volume.available_bytes,
                    filesystem: report.output_volume.filesystem,
                });
            }
        }

        let protected = build_protected_keys(&volumes);
        let tail_offset = {
            let mut ro = open_readonly_concat(&volumes)?;
            let next_hdr = read_next_header_abs_offset(&mut ro)?;
            let arch = Archive::read(&mut ro, &pw).map_err(|e| map_7z_err(e, "open"))?;
            for f in &arch.files {
                if !f.is_anti_item() {
                    let dest = safe_join(&options.output_dir, f.name())?;
                    check_not_protected(&dest, &protected)?;
                    if !f.is_directory()
                        && options.overwrite == OverwritePolicy::Error
                        && win_long_path(&dest).exists()
                    {
                        return Err(MeltzipError::AlreadyExists(dest));
                    }
                }
            }
            let data_end = SIGNATURE_HEADER_SIZE
                .saturating_add(arch.pack_pos())
                .saturating_add(arch.pack_sizes().iter().sum::<u64>());
            data_end.min(next_hdr).min(total_size)
        };

        let mut storage_tmp =
            MultiVolumeStorage::open_rw(volumes.clone(), orig_sizes.clone(), total_size, false)?;
        let tb = storage_tmp.read_tail(tail_offset)?;
        atomic_write(&t_path, &tb)?;

        let mut j = Journal::new(
            ArchiveFormat::SevenZ,
            volumes.clone(),
            orig_sizes,
            options.output_dir.clone(),
            Some(tail_offset),
        )?;
        j.save(&j_path)?;

        let cut = tail_offset.max(SIGNATURE_HEADER_SIZE).min(total_size);
        j.truncated_to = cut;
        j.save(&j_path)?;
        storage_tmp.truncate(cut)?;
        drop(storage_tmp);

        (j, tb, false)
    };

    let tail_offset = journal
        .tail_offset
        .ok_or_else(|| MeltzipError::ResumeMismatch("7z journal missing tail_offset".to_string()))?;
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

    let mut overlay = OverlayReader::new(Arc::clone(&storage), tail_offset, tail_bytes);
    let gap_flag = overlay.gap_zeros_handle();
    gap_flag.store(true, Ordering::Release);
    let archive = Archive::read(&mut overlay, &pw).map_err(|e| map_7z_err(e, "read overlay"))?;
    gap_flag.store(false, Ordering::Release);

    let mut seen_paths: HashSet<String> = HashSet::new();
    for (idx, f) in archive.files.iter().enumerate() {
        if !f.is_anti_item() {
            let dest = safe_join(&options.output_dir, f.name())?;
            check_not_protected(&dest, &protected)?;
            if !f.is_directory() && journal.completed_files.contains(&idx) {
                seen_paths.insert(normalize_for_compare(&dest));
            }
        }
    }
    create_dir_all_long(&options.output_dir)?;

    let mut layouts = compute_block_layouts(&archive);
    layouts.sort_by_key(|b| (b.packed_start, b.block_index));

    let total_uncompressed: u64 = archive.files.iter().map(|f| f.size()).sum();
    let strategy = if sparse_active
        && layouts
            .iter()
            .any(|b| b.is_pure_lzma2 && b.unpacked_size >= options.solid_block_scan_threshold)
    {
        ExtractionStrategy::ReverseTruncateWithHolePunch
    } else {
        ExtractionStrategy::ReverseTruncate
    };

    options.emit(ProgressEvent::Started {
        format: ArchiveFormat::SevenZ,
        strategy,
        total_entries: Some(archive.files.len()),
        total_bytes: Some(total_uncompressed),
        resumed,
    });

    let mut counters = BlockCounters {
        files_extracted: 0,
        files_skipped: 0,
        dirs_created: 0,
        bytes_written_total: 0,
        entries_done: journal.completed_files.len(),
    };

    // First handle streamless entries (directories and empty 0-byte files not owned by a block).
    for (file_idx, entry) in archive.files.iter().enumerate() {
        options.checkpoint("before_entry")?;
        if entry.is_anti_item()
            || archive
                .stream_map
                .file_block_index
                .get(file_idx)
                .copied()
                .flatten()
                .is_some()
        {
            continue;
        }
        if journal.completed_files.contains(&file_idx) {
            continue;
        }
        let dest = safe_join(&options.output_dir, entry.name())?;
        if entry.is_directory() {
            create_dir_all_long(&dest)?;
            counters.dirs_created += 1;
        } else {
            let key = normalize_for_compare(&dest);
            if !seen_paths.insert(key) || check_pre_overwrite(&dest, options, resumed)? {
                counters.files_skipped += 1;
            } else {
                if let Some(p) = dest.parent() {
                    create_dir_all_long(p)?;
                }
                let f = std::fs::File::create(win_long_path(&dest))?;
                if options.preserve_mtime
                    && let Some(t) = entry_mtime(entry)
                {
                    let _ = f.set_modified(t);
                }
                f.sync_all()?;
                counters.files_extracted += 1;
            }
        }
        journal.completed_files.insert(file_idx);
        counters.entries_done += 1;
    }
    journal.save(&j_path)?;

    // Decode independent blocks strictly in REVERSE order of `packed_start`.
    for blk in layouts.iter().rev() {
        options.checkpoint("before_block")?;
        if journal.completed.contains(&blk.block_index) {
            continue;
        }

        let active_restart = journal
            .active_7z_restart
            .filter(|r| r.block_index == blk.block_index);

        if let Some(rp) = active_restart {
            let dict_size = blk.lzma2_dict_size.ok_or_else(|| {
                MeltzipError::ResumeMismatch(format!(
                    "7z block #{} cannot resume from LZMA2 restart point (missing dict size)",
                    blk.block_index
                ))
            })?;
            let remaining_pts = scan_lzma2_restart_points_from(
                &mut overlay,
                blk.packed_start,
                blk.packed_size,
                rp.packed_offset,
                rp.unpacked_offset,
            )
            .unwrap_or_default();
            let block_entries: Vec<ArchiveEntry> = {
                let dec = BlockDecoder::new(1, blk.block_index, &archive, &pw, &mut overlay);
                dec.entries().to_vec()
            };
            decode_7z_block_from_lzma2_restart(
                &storage,
                &archive,
                blk,
                &block_entries,
                rp,
                dict_size,
                &remaining_pts,
                sparse_active,
                &mut journal,
                &j_path,
                &mut seen_paths,
                &mut counters,
                resumed,
                options,
            )?;
        } else {
            let restart_points = if sparse_active
                && blk.is_pure_lzma2
                && blk.lzma2_dict_size.is_some()
                && (blk.unpacked_size >= options.solid_block_scan_threshold
                    || blk.packed_size >= options.solid_block_scan_threshold)
            {
                scan_lzma2_restart_points(&mut overlay, blk.packed_start, blk.packed_size)
                    .filter(|pts| pts.len() > 1)
            } else {
                None
            };

            decode_7z_block_normal(
                &storage,
                &mut overlay,
                &archive,
                &pw,
                blk,
                restart_points.as_deref(),
                &mut journal,
                &j_path,
                &mut seen_paths,
                &mut counters,
                resumed,
                options,
            )?;
        }

        journal.active_7z_restart = None;
        journal.completed.insert(blk.block_index);
        journal.save_opt(&j_path, options.fsync)?;

        options.checkpoint("after_journal_before_truncate")?;

        let new_len = blk
            .packed_start
            .max(SIGNATURE_HEADER_SIZE)
            .min(journal.truncated_to);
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
        options.checkpoint("after_block_complete")?;
    }

    drop(overlay);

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
        format: ArchiveFormat::SevenZ,
        strategy,
        files_extracted: counters.files_extracted,
        files_skipped: counters.files_skipped,
        dirs_created: counters.dirs_created,
        bytes_written: counters.bytes_written_total,
        bytes_freed_truncate: freed_trunc,
        bytes_freed_punch: freed_punch,
        original_archive_size: journal.original_total_size,
        resumed,
        damaged,
        damaged_log_path,
    })
}

struct BlockCounters {
    files_extracted: usize,
    files_skipped: usize,
    dirs_created: usize,
    bytes_written_total: u64,
    entries_done: usize,
}

/// Record a lossless LZMA2 restart point and punch only the bytes strictly before it
/// (aligned down to 64 KiB) so the restart point header itself is never erased.
#[allow(clippy::too_many_arguments)]
fn maybe_punch_lzma2_restart(
    storage: &Arc<Mutex<MultiVolumeStorage>>,
    blk: &BlockLayout,
    restart_points: &[Lzma2RestartPoint],
    consumed_abs: u64,
    completed_unpacked_cursor: u64,
    last_punched: &mut u64,
    journal: &mut Journal,
    j_path: &Path,
    options: &ExtractOptions,
) -> Result<()> {
    let threshold = options.punch_chunk_bytes.max(SPARSE_ALIGN_BYTES);
    let Some(rp) = restart_points.iter().rev().find(|p| {
        blk.packed_start + p.packed_offset <= consumed_abs
            && p.unpacked_offset <= completed_unpacked_cursor
    }) else {
        return Ok(());
    };
    let target = align_down(blk.packed_start + rp.packed_offset, SPARSE_ALIGN_BYTES);
    if target <= *last_punched || target - *last_punched < threshold {
        return Ok(());
    }

    // Persist the restart point BEFORE punching any bytes so a crash right after punch can resume!
    journal.active_7z_restart = Some(SevenZRestartState {
        block_index: blk.block_index,
        packed_offset: rp.packed_offset,
        unpacked_offset: rp.unpacked_offset,
    });
    journal.save(j_path)?;

    let punch_result = {
        let mut st = storage.lock().unwrap();
        let res = st.punch_hole(*last_punched, target);
        res.map(|freed| (freed, st.total_bytes_freed()))
    };
    if let Ok((freed, total_freed)) = punch_result
        && freed > 0
    {
        journal.punched_ranges.push(ByteRange {
            start: *last_punched,
            end: target,
        });
        *last_punched = target;
        journal.save(j_path)?;
        options.emit(ProgressEvent::SpaceFreed {
            freed_delta: freed,
            total_freed,
            via: "hole_punch",
        });
        options.checkpoint("after_7z_solid_punch")?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_7z_block_normal(
    storage: &Arc<Mutex<MultiVolumeStorage>>,
    overlay: &mut OverlayReader,
    archive: &Archive,
    pw: &Password,
    blk: &BlockLayout,
    restart_points: Option<&[Lzma2RestartPoint]>,
    journal: &mut Journal,
    j_path: &Path,
    seen_paths: &mut HashSet<String>,
    counters: &mut BlockCounters,
    resumed: bool,
    options: &ExtractOptions,
) -> Result<()> {
    overlay.reset_max_read_pos(blk.packed_start);
    let max_read_handle = overlay.clone();
    let mut last_punched = blk.packed_start;
    let first_file_idx = archive.stream_map.block_first_file_index[blk.block_index];
    let mut local_offset = 0usize;
    let mut unpacked_cursor = 0u64;
    let mut block_err: Option<MeltzipError> = None;

    // Collect normalized keys of already-completed blocks so cross-block duplicates skip older blocks.
    let prior_block_keys = seen_paths.clone();

    let decoder = BlockDecoder::new(
        options.effective_threads() as u32,
        blk.block_index,
        archive,
        pw,
        overlay,
    );
    let res = decoder.for_each_entries(&mut |entry, reader| {
        if let Err(e) = options.checkpoint("before_entry") {
            block_err = Some(e);
            return Ok(false);
        }
        let file_idx = first_file_idx + local_offset;
        local_offset += 1;
        let has_data = entry.has_stream() && !entry.is_directory() && !entry.is_anti_item();
        let entry_sz = if has_data { entry.size() } else { 0 };

        if entry.is_anti_item() || journal.completed_files.contains(&file_idx) {
            unpacked_cursor += entry_sz;
            return Ok(true);
        }
        let dest = match safe_join(&options.output_dir, entry.name()) {
            Ok(d) => d,
            Err(e) => {
                block_err = Some(e);
                return Ok(false);
            }
        };
        if entry.is_directory() {
            if let Err(e) = create_dir_all_long(&dest) {
                block_err = Some(e.into());
                return Ok(false);
            }
            counters.dirs_created += 1;
            journal.completed_files.insert(file_idx);
            counters.entries_done += 1;
            return Ok(true);
        }

        let key = normalize_for_compare(&dest);
        if prior_block_keys.contains(&key) {
            counters.files_skipped += 1;
            journal.completed_files.insert(file_idx);
            counters.entries_done += 1;
            unpacked_cursor += entry_sz;
            options.emit(ProgressEvent::EntrySkipped {
                name: entry.name().to_string(),
                reason: "older duplicate entry",
            });
            return Ok(true);
        }
        seen_paths.insert(key);

        match extract_reader_to_file(reader, &dest, options, "7z", entry_mtime(entry), resumed) {
            Ok(StreamWriteResult::Ok { bytes_written, .. }) => {
                counters.files_extracted += 1;
                counters.bytes_written_total += bytes_written;
                journal.completed_files.insert(file_idx);
                counters.entries_done += 1;
                unpacked_cursor += entry_sz;
                if let Err(e) = journal.save(j_path) {
                    block_err = Some(e);
                    return Ok(false);
                }
                if let Some(pts) = restart_points
                    && let Err(e) = maybe_punch_lzma2_restart(
                        storage,
                        blk,
                        pts,
                        max_read_handle.max_read_pos(),
                        unpacked_cursor,
                        &mut last_punched,
                        journal,
                        j_path,
                        options,
                    )
                {
                    block_err = Some(e);
                    return Ok(false);
                }
                options.emit(ProgressEvent::EntryDone {
                    name: entry.name().to_string(),
                    bytes_written,
                    entries_done: counters.entries_done,
                    total_freed: storage.lock().unwrap().total_bytes_freed(),
                });
                Ok(true)
            }
            Ok(StreamWriteResult::Skipped) => {
                counters.files_skipped += 1;
                journal.completed_files.insert(file_idx);
                counters.entries_done += 1;
                unpacked_cursor += entry_sz;
                let _ = journal.save(j_path);
                options.emit(ProgressEvent::EntrySkipped {
                    name: entry.name().to_string(),
                    reason: "already exists",
                });
                Ok(true)
            }
            Ok(StreamWriteResult::Damaged {
                bytes_written,
                saved_as,
                reason,
            }) => {
                counters.bytes_written_total += bytes_written;
                journal.damaged.push(DamagedEntryRecord {
                    index: file_idx,
                    name: entry.name().to_string(),
                    saved_as: saved_as.clone(),
                    reason: reason.clone(),
                });
                journal.completed_files.insert(file_idx);
                counters.entries_done += 1;
                unpacked_cursor += entry_sz;
                let _ = journal.save(j_path);
                options.emit(ProgressEvent::EntryDamaged {
                    name: entry.name().to_string(),
                    saved_as,
                    reason,
                });
                Ok(true)
            }
            Err(e) => {
                block_err = Some(e);
                Ok(false)
            }
        }
    });

    if let Some(e) = block_err {
        return Err(e);
    }
    if let Err(e) = res {
        if options.skip_damaged {
            let msg = e.to_string();
            journal.damaged.push(DamagedEntryRecord {
                index: first_file_idx,
                name: format!("<7z block #{}>", blk.block_index),
                saved_as: None,
                reason: msg.clone(),
            });
            options.emit(ProgressEvent::EntryDamaged {
                name: format!("<7z block #{}>", blk.block_index),
                saved_as: None,
                reason: msg,
            });
        } else {
            return Err(map_7z_err(e, "decode block"));
        }
    }
    Ok(())
}

struct BoundedStorageReader {
    storage: Arc<Mutex<MultiVolumeStorage>>,
    pos: u64,
    end: u64,
    consumed: Arc<Mutex<u64>>,
}

impl Read for BoundedStorageReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.end || buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min((self.end - self.pos) as usize);
        let n = self.storage.lock().unwrap().read_at(self.pos, &mut buf[..want])?;
        self.pos += n as u64;
        *self.consumed.lock().unwrap() = self.pos;
        Ok(n)
    }
}

struct Crc32Reader<R: Read> {
    inner: R,
    remaining: u64,
    hasher: crc32fast::Hasher,
    expected_crc: Option<u32>,
    verified: bool,
}

impl<R: Read> Read for Crc32Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            if !self.verified {
                self.verified = true;
                if let Some(exp) = self.expected_crc {
                    let got = std::mem::take(&mut self.hasher).finalize();
                    if got != exp {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("CRC32 mismatch (expected {exp:08x}, got {got:08x})"),
                        ));
                    }
                }
            }
            return Ok(0);
        }
        let want = buf.len().min(self.remaining as usize);
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF inside 7z LZMA2 restart stream",
            ));
        }
        self.remaining -= n as u64;
        self.hasher.update(&buf[..n]);
        if self.remaining == 0 {
            self.verified = true;
            if let Some(exp) = self.expected_crc {
                let got = std::mem::take(&mut self.hasher).finalize();
                if got != exp {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("CRC32 mismatch (expected {exp:08x}, got {got:08x})"),
                    ));
                }
            }
        }
        Ok(n)
    }
}

/// Resume decoding a pure-LZMA2 7z solid block directly from a saved dictionary-reset point.
#[allow(clippy::too_many_arguments)]
fn decode_7z_block_from_lzma2_restart(
    storage: &Arc<Mutex<MultiVolumeStorage>>,
    archive: &Archive,
    blk: &BlockLayout,
    entries: &[ArchiveEntry],
    restart: SevenZRestartState,
    dict_size: u32,
    restart_points: &[Lzma2RestartPoint],
    sparse_active: bool,
    journal: &mut Journal,
    j_path: &Path,
    seen_paths: &mut HashSet<String>,
    counters: &mut BlockCounters,
    resumed: bool,
    options: &ExtractOptions,
) -> Result<()> {
    let start_abs = blk.packed_start + restart.packed_offset;
    let end_abs = blk.packed_start + blk.packed_size;
    let consumed = Arc::new(Mutex::new(start_abs));
    let bounded = BoundedStorageReader {
        storage: Arc::clone(storage),
        pos: start_abs,
        end: end_abs,
        consumed: Arc::clone(&consumed),
    };
    let mut dec = Lzma2Reader::new(bounded, dict_size, None);

    let first_file_idx = archive.stream_map.block_first_file_index[blk.block_index];
    let mut entry_unpacked_pos = 0u64;
    let mut stream_unpacked = restart.unpacked_offset;
    let mut last_punched = align_down(start_abs, SPARSE_ALIGN_BYTES).max(blk.packed_start);

    for (local_i, entry) in entries.iter().enumerate() {
        options.checkpoint("before_entry")?;
        let file_idx = first_file_idx + local_i;
        let has_data = entry.has_stream() && !entry.is_directory() && !entry.is_anti_item();
        let sz = if has_data { entry.size() } else { 0 };
        let file_end = entry_unpacked_pos + sz;

        if entry.is_anti_item() || journal.completed_files.contains(&file_idx) {
            if file_end > stream_unpacked {
                let skip = file_end - stream_unpacked;
                io::copy(&mut (&mut dec).take(skip), &mut io::sink())?;
                stream_unpacked = file_end;
            }
            entry_unpacked_pos = file_end;
            continue;
        }

        let dest = safe_join(&options.output_dir, entry.name())?;
        if entry.is_directory() {
            create_dir_all_long(&dest)?;
            counters.dirs_created += 1;
            journal.completed_files.insert(file_idx);
            counters.entries_done += 1;
            continue;
        }

        if entry_unpacked_pos < stream_unpacked {
            return Err(MeltzipError::ResumeMismatch(format!(
                "7z restart point ({stream_unpacked}) is past start of uncompleted file {} ({entry_unpacked_pos})",
                entry.name()
            )));
        }
        if entry_unpacked_pos > stream_unpacked {
            let skip = entry_unpacked_pos - stream_unpacked;
            io::copy(&mut (&mut dec).take(skip), &mut io::sink())?;
        }

        let mut crc_reader = Crc32Reader {
            inner: &mut dec,
            remaining: sz,
            hasher: crc32fast::Hasher::new(),
            expected_crc: entry.has_crc.then_some(entry.crc as u32),
            verified: false,
        };
        let key = normalize_for_compare(&dest);
        seen_paths.insert(key);

        let res = extract_reader_to_file(
            &mut crc_reader,
            &dest,
            options,
            "7z",
            entry_mtime(entry),
            resumed,
        )?;
        // Drain any unread bytes of this entry (e.g. when `Skipped`) so the LZMA2 stream stays aligned.
        if crc_reader.remaining > 0 {
            let rem = crc_reader.remaining;
            let _ = io::copy(&mut (&mut crc_reader).take(rem), &mut io::sink());
        }
        stream_unpacked = file_end;
        entry_unpacked_pos = file_end;

        match res {
            StreamWriteResult::Ok { bytes_written, .. } => {
                counters.files_extracted += 1;
                counters.bytes_written_total += bytes_written;
                journal.completed_files.insert(file_idx);
                counters.entries_done += 1;
                journal.save(j_path)?;
                if sparse_active && !restart_points.is_empty() {
                    let now_consumed = *consumed.lock().unwrap();
                    maybe_punch_lzma2_restart(
                        storage,
                        blk,
                        restart_points,
                        now_consumed,
                        stream_unpacked,
                        &mut last_punched,
                        journal,
                        j_path,
                        options,
                    )?;
                }
                options.emit(ProgressEvent::EntryDone {
                    name: entry.name().to_string(),
                    bytes_written,
                    entries_done: counters.entries_done,
                    total_freed: storage.lock().unwrap().total_bytes_freed(),
                });
            }
            StreamWriteResult::Skipped => {
                counters.files_skipped += 1;
                journal.completed_files.insert(file_idx);
                counters.entries_done += 1;
                journal.save(j_path)?;
                options.emit(ProgressEvent::EntrySkipped {
                    name: entry.name().to_string(),
                    reason: "already exists",
                });
            }
            StreamWriteResult::Damaged {
                bytes_written,
                saved_as,
                reason,
            } => {
                counters.bytes_written_total += bytes_written;
                journal.damaged.push(DamagedEntryRecord {
                    index: file_idx,
                    name: entry.name().to_string(),
                    saved_as: saved_as.clone(),
                    reason: reason.clone(),
                });
                journal.completed_files.insert(file_idx);
                counters.entries_done += 1;
                journal.save(j_path)?;
                options.emit(ProgressEvent::EntryDamaged {
                    name: entry.name().to_string(),
                    saved_as,
                    reason,
                });
            }
        }
    }

    Ok(())
}

fn map_7z_err(err: sevenz_rust2::Error, ctx: &str) -> MeltzipError {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("password") || lower.contains("encrypted") || lower.contains("decrypt") {
        MeltzipError::PasswordRequired(format!("{ctx}: {msg}"))
    } else {
        MeltzipError::Codec {
            format: "7z",
            message: format!("{ctx}: {msg}"),
        }
    }
}
