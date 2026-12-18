use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

use meltzip_core::error::{MeltzipError, exit_code};
use meltzip_core::format::{ArchiveFormat, detect_format};
use meltzip_core::formats::{ExtractOptions, OverwritePolicy, ProgressEvent};
use meltzip_core::formats::sevenz::{lzma2_dict_size_from_props, scan_lzma2_restart_points};
use meltzip_core::fs_ops::{
    allocated_size, mark_sparse, open_archive_rw, punch_hole_aligned, query_volume_info,
    win_long_path,
};
use meltzip_core::journal::{Journal, journal_path, tail_path};
use meltzip_core::path_safe::safe_join;
use meltzip_core::{CheckOptions, check_archive, extract_archive, list_archive};

/// Deterministic pseudo-random (incompressible) bytes for realistic size/punch tests.
fn pseudo_random(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let v = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        out.push((v >> 56) as u8);
    }
    out
}

fn build_zip(path: &Path, entries: &[(&str, &[u8], CompressionMethod)]) {
    let f = File::create(path).unwrap();
    let mut zw = zip::ZipWriter::new(f);
    for &(name, data, method) in entries {
        let opts = SimpleFileOptions::default().compression_method(method);
        if name.ends_with('/') {
            zw.add_directory(name, opts).unwrap();
        } else {
            zw.start_file(name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
    }
    zw.finish().unwrap();
}

#[test]
fn test_invalid_empty_mismatch_and_unsafe_paths() {
    let tmp = TempDir::new().unwrap();

    // 0-byte archive must be rejected and NOT deleted.
    let empty = tmp.path().join("empty.zip");
    File::create(&empty).unwrap();
    let err = extract_archive(&empty, &ExtractOptions::new(tmp.path().join("out"))).unwrap_err();
    assert!(matches!(err, MeltzipError::EmptyArchive(_)));
    assert_eq!(err.exit_code(), exit_code::INVALID_ARCHIVE);
    assert!(empty.exists(), "0-byte file must not be deleted");

    // ZIP bytes renamed to .7z -> FormatMismatch (NOT generic ZIP error).
    let fake_7z = tmp.path().join("actually_zip.7z");
    build_zip(&fake_7z, &[("a.txt", b"hello", CompressionMethod::Stored)]);
    let err = detect_format(&fake_7z).unwrap_err();
    match &err {
        MeltzipError::FormatMismatch { expected, actual, .. } => {
            assert_eq!(expected, "7z");
            assert_eq!(actual, "ZIP");
        }
        other => panic!("expected FormatMismatch, got {other:?}"),
    }
    assert_eq!(err.exit_code(), exit_code::INVALID_ARCHIVE);

    // Garbage bytes with .rar extension -> FormatMismatch.
    let bad_rar = tmp.path().join("bad.rar");
    fs::write(&bad_rar, b"not a rar archive at all").unwrap();
    assert!(matches!(
        detect_format(&bad_rar),
        Err(MeltzipError::FormatMismatch { .. })
    ));

    // Path safety checks.
    let root = Path::new(r"C:\safe_root");
    assert!(safe_join(root, "../escape.txt").is_err());
    assert!(safe_join(root, "sub/../../escape.txt").is_err());
    assert!(safe_join(root, r"sub\..\escape.txt").is_err());
    assert!(safe_join(root, "/abs/path.txt").is_err());
    assert!(safe_join(root, r"C:\Windows\win.ini").is_err());
    assert!(safe_join(root, "file.txt:ads").is_err());
    assert!(safe_join(root, "CON").is_err());
    assert!(safe_join(root, "dir/con.txt").is_err());
    assert!(safe_join(root, "NUL.log").is_err());
    assert!(safe_join(root, "COM1").is_err());
    assert!(safe_join(root, "dir/trailing.").is_err());
    assert!(safe_join(root, "dir/trailing ").is_err());
    assert!(safe_join(root, "bad\0name").is_err());
    assert!(safe_join(root, "dir/ok_file.txt").is_ok());
}

#[test]
fn test_ntfs_sparse_allocated_size_drops() {
    let tmp = TempDir::new().unwrap();
    let vol = query_volume_info(tmp.path()).unwrap();
    if !vol.supports_sparse {
        eprintln!("skipping sparse test on non-sparse FS: {}", vol.filesystem);
        return;
    }

    let p = tmp.path().join("sparse_probe.bin");
    let data = pseudo_random(42, 1024 * 1024); // 1 MiB
    fs::write(&p, &data).unwrap();

    let f = open_archive_rw(&p).unwrap();
    f.sync_all().unwrap();
    let before = allocated_size(&f).unwrap();
    assert!(before >= 1024 * 1024, "expected >= 1 MiB allocated, got {before}");

    mark_sparse(&f).unwrap();
    let freed = punch_hole_aligned(&f, 64 * 1024, 960 * 1024).unwrap();
    assert_eq!(freed, 896 * 1024);
    f.sync_all().unwrap();

    let after = allocated_size(&f).unwrap();
    assert!(
        after <= 256 * 1024,
        "expected allocated size to drop dramatically after NTFS hole-punch (before={before}, after={after})"
    );
}

#[test]
fn test_zip_reverse_truncate_and_crash_resume() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("test.zip");
    let out_dir = tmp.path().join("out");

    let d1 = pseudo_random(1, 200_000);
    let d2 = pseudo_random(2, 200_000);
    let d3 = pseudo_random(3, 200_000);

    build_zip(
        &zip_path,
        &[
            ("dir/", b"", CompressionMethod::Stored),
            ("dir/first.bin", &d1, CompressionMethod::Stored),
            ("second.bin", &d2, CompressionMethod::Deflated),
            ("third.bin", &d3, CompressionMethod::Stored),
        ],
    );
    let orig_len = fs::metadata(&zip_path).unwrap().len();

    let report = check_archive(&zip_path, &out_dir, &CheckOptions::default()).unwrap();
    assert_eq!(report.format, ArchiveFormat::Zip);
    assert_eq!(report.file_count, 3);
    assert_eq!(report.dir_count, 1);
    assert_eq!(report.fits, Some(true));
    assert_eq!(list_archive(&zip_path, &None).unwrap().len(), 4);

    // Run 1: inject crash right after 1st entry (which is `third.bin` in reverse order!).
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_clone = Arc::clone(&seen);
    let mut opts = ExtractOptions::new(&out_dir);
    opts.on_checkpoint = Some(Arc::new(move |label| {
        if label == "after_entry_complete" && seen_clone.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(MeltzipError::Interrupted("simulated power loss".into()));
        }
        Ok(())
    }));

    let err = extract_archive(&zip_path, &opts).unwrap_err();
    assert!(matches!(err, MeltzipError::Interrupted(_)));

    // Verify archive actually shrank and journal + tail sidecars exist!
    let mid_len = fs::metadata(&zip_path).unwrap().len();
    assert!(
        mid_len < orig_len - 150_000,
        "archive should have been truncated after extracting third.bin (orig={orig_len}, mid={mid_len})"
    );
    assert!(journal_path(&zip_path).exists());
    assert!(tail_path(&zip_path).exists());
    assert_eq!(fs::read(out_dir.join("third.bin")).unwrap(), d3);

    // Run 2: resume cleanly without needing any special flag.
    let outcome = extract_archive(&zip_path, &ExtractOptions::new(&out_dir)).unwrap();
    assert!(outcome.resumed);
    assert!(outcome.damaged.is_empty());
    assert_eq!(fs::read(out_dir.join("dir/first.bin")).unwrap(), d1);
    assert_eq!(fs::read(out_dir.join("second.bin")).unwrap(), d2);
    assert_eq!(fs::read(out_dir.join("third.bin")).unwrap(), d3);
    assert!(!zip_path.exists());
    assert!(!journal_path(&zip_path).exists());
    assert!(!tail_path(&zip_path).exists());
}

#[test]
fn test_zip_huge_stored_hole_punch_and_mid_entry_resume() {
    let tmp = TempDir::new().unwrap();
    let vol = query_volume_info(tmp.path()).unwrap();
    if !vol.supports_sparse {
        return;
    }

    let zip_path = tmp.path().join("big_stored.zip");
    let out_dir = tmp.path().join("out");
    let big = pseudo_random(99, 512 * 1024); // 512 KiB
    build_zip(&zip_path, &[("big.bin", &big, CompressionMethod::Stored)]);

    // Crash after 2nd 64 KiB chunk inside the stored entry.
    let chunks = Arc::new(AtomicUsize::new(0));
    let chunks_c = Arc::clone(&chunks);
    let mut opts = ExtractOptions::new(&out_dir);
    opts.punch_chunk_bytes = 64 * 1024;
    opts.on_checkpoint = Some(Arc::new(move |label| {
        if label == "after_stored_chunk" && chunks_c.fetch_add(1, Ordering::SeqCst) == 2 {
            return Err(MeltzipError::Interrupted("crash mid-stored-entry".into()));
        }
        Ok(())
    }));

    assert!(matches!(
        extract_archive(&zip_path, &opts),
        Err(MeltzipError::Interrupted(_))
    ));

    // Resume and confirm exact byte-for-byte recovery!
    let mut resume_opts = ExtractOptions::new(&out_dir);
    resume_opts.punch_chunk_bytes = 64 * 1024;
    let outcome = extract_archive(&zip_path, &resume_opts).unwrap();
    assert!(outcome.resumed);
    assert_eq!(fs::read(out_dir.join("big.bin")).unwrap(), big);
    assert!(!zip_path.exists());
}

#[test]
fn test_zip_antivirus_tamper_halts_before_truncate() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("av_test.zip");
    let out_dir = tmp.path().join("out");

    let payload = pseudo_random(7, 100_000);
    build_zip(&zip_path, &[("app.bin", &payload, CompressionMethod::Stored)]);

    let target_file = out_dir.join("app.bin");
    let mut opts = ExtractOptions::new(&out_dir);
    opts.on_checkpoint = Some(Arc::new(move |label| {
        if label == "before_verify" && target_file.exists() {
            // Simulate Windows Defender quarantining the file right after rename!
            fs::remove_file(&target_file).unwrap();
        }
        Ok(())
    }));

    let err = extract_archive(&zip_path, &opts).unwrap_err();
    assert!(matches!(err, MeltzipError::VerificationFailed { .. }));
    assert_eq!(err.exit_code(), exit_code::VERIFICATION_FAILED);

    // Crucially, the archive still holds the full payload (not truncated!).
    let remaining = fs::metadata(&zip_path).unwrap().len();
    assert!(
        remaining >= 100_000,
        "archive must NOT be truncated when verification fails! remaining={remaining}"
    );
    assert!(journal_path(&zip_path).exists());
    assert!(tail_path(&zip_path).exists());

    // Now that AV stopped interfering, resuming recovers `app.bin` cleanly!
    let outcome = extract_archive(&zip_path, &ExtractOptions::new(&out_dir)).unwrap();
    assert!(outcome.resumed);
    assert_eq!(fs::read(out_dir.join("app.bin")).unwrap(), payload);
}

#[test]
fn test_zip_skip_damaged() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("damaged.zip");
    let out_dir = tmp.path().join("out");

    let good1 = b"healthy file number one - completely intact!".to_vec();
    let bad = vec![b'A'; 4096];
    let good2 = b"healthy file number two - also intact!".to_vec();

    build_zip(
        &zip_path,
        &[
            ("good1.txt", &good1, CompressionMethod::Stored),
            ("bad.txt", &bad, CompressionMethod::Deflated),
            ("good2.txt", &good2, CompressionMethod::Stored),
        ],
    );

    // Corrupt a byte inside `bad.txt`'s compressed payload using ZipArchive header offset.
    {
        let mut raw = fs::read(&zip_path).unwrap();
        let za = zip::ZipArchive::new(Cursor::new(&raw)).unwrap();
        let e = za.by_index_data(1).unwrap();
        let lfh = e.header_start() as usize;
        let name_len = u16::from_le_bytes([raw[lfh + 26], raw[lfh + 27]]) as usize;
        let extra_len = u16::from_le_bytes([raw[lfh + 28], raw[lfh + 29]]) as usize;
        let data_off = lfh + 30 + name_len + extra_len;
        raw[data_off] ^= 0xFF;
        fs::write(&zip_path, &raw).unwrap();
    }

    let mut opts = ExtractOptions::new(&out_dir);
    opts.skip_damaged = true;
    let outcome = extract_archive(&zip_path, &opts).unwrap();
    assert_eq!(outcome.damaged.len(), 1);
    assert_eq!(outcome.damaged[0].name, "bad.txt");
    assert!(out_dir.join("bad.txt.damaged").exists());
    assert!(out_dir.join("meltzip-damaged-entries.txt").exists());
    assert_eq!(fs::read(out_dir.join("good1.txt")).unwrap(), good1);
    assert_eq!(fs::read(out_dir.join("good2.txt")).unwrap(), good2);
    assert!(!zip_path.exists());
}

#[test]
fn test_zip_split_archive_001() {
    let tmp = TempDir::new().unwrap();
    let full_zip = tmp.path().join("full.zip");
    let out_dir = tmp.path().join("out");

    let d1 = pseudo_random(11, 120_000);
    let d2 = pseudo_random(12, 120_000);
    build_zip(
        &full_zip,
        &[
            ("a.bin", &d1, CompressionMethod::Stored),
            ("b.bin", &d2, CompressionMethod::Stored),
        ],
    );
    let bytes = fs::read(&full_zip).unwrap();
    fs::remove_file(&full_zip).unwrap();

    // Split into 3 parts of 100 KB each.
    for (i, chunk) in bytes.chunks(100_000).enumerate() {
        let p = tmp.path().join(format!("split.zip.{:03}", i + 1));
        fs::write(p, chunk).unwrap();
    }

    // Pass volume `.002` — discover_volumes should find `.001`, `.002`, `.003`.
    let vol2 = tmp.path().join("split.zip.002");
    let outcome = extract_archive(&vol2, &ExtractOptions::new(&out_dir)).unwrap();
    assert_eq!(outcome.files_extracted, 2);
    assert_eq!(fs::read(out_dir.join("a.bin")).unwrap(), d1);
    assert_eq!(fs::read(out_dir.join("b.bin")).unwrap(), d2);
    assert!(!tmp.path().join("split.zip.001").exists());
    assert!(!tmp.path().join("split.zip.002").exists());
    assert!(!tmp.path().join("split.zip.003").exists());
}

#[test]
fn test_sevenz_non_solid_and_crash_resume() {
    let tmp = TempDir::new().unwrap();
    let sz_path = tmp.path().join("test.7z");
    let out_dir = tmp.path().join("out");

    let d1 = pseudo_random(21, 150_000);
    let d2 = pseudo_random(22, 150_000);

    {
        let mut writer = sevenz_rust2::ArchiveWriter::create(&sz_path).unwrap();
        writer
            .push_archive_entry(
                sevenz_rust2::ArchiveEntry::new_file("one.bin"),
                Some(Cursor::new(&d1)),
            )
            .unwrap();
        writer
            .push_archive_entry(
                sevenz_rust2::ArchiveEntry::new_file("sub/two.bin"),
                Some(Cursor::new(&d2)),
            )
            .unwrap();
        writer
            .push_archive_entry::<Cursor<&[u8]>>(
                sevenz_rust2::ArchiveEntry::new_directory("emptydir"),
                None,
            )
            .unwrap();
        writer.finish().unwrap();
    }
    let orig_len = fs::metadata(&sz_path).unwrap().len();

    let report = check_archive(&sz_path, &out_dir, &CheckOptions::default()).unwrap();
    assert_eq!(report.format, ArchiveFormat::SevenZ);
    assert_eq!(report.file_count, 2);
    assert_eq!(report.dir_count, 1);

    // Crash after first block.
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_c = Arc::clone(&seen);
    let mut opts = ExtractOptions::new(&out_dir);
    opts.on_checkpoint = Some(Arc::new(move |label| {
        if label == "after_block_complete" && seen_c.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(MeltzipError::Interrupted("crash after 7z block 1".into()));
        }
        Ok(())
    }));
    assert!(matches!(
        extract_archive(&sz_path, &opts),
        Err(MeltzipError::Interrupted(_))
    ));

    let mid_len = fs::metadata(&sz_path).unwrap().len();
    assert!(
        mid_len < orig_len - 100_000,
        "7z should shrink after reverse block truncation (orig={orig_len}, mid={mid_len})"
    );

    // Resume and verify.
    let outcome = extract_archive(&sz_path, &ExtractOptions::new(&out_dir)).unwrap();
    assert!(outcome.resumed);
    assert_eq!(fs::read(out_dir.join("one.bin")).unwrap(), d1);
    assert_eq!(fs::read(out_dir.join("sub/two.bin")).unwrap(), d2);
    assert!(out_dir.join("emptydir").is_dir());
    assert!(!sz_path.exists());
    assert!(!journal_path(&sz_path).exists());
    assert!(!tail_path(&sz_path).exists());
}

#[test]
fn test_lzma2_restart_point_scanner() {
    // Build a synthetic valid LZMA2 stream with 3 chunks:
    //   1) 0x01 (uncompressed + dict reset), len=4
    //   2) 0x02 (uncompressed, NO reset), len=2
    //   3) 0x01 (uncompressed + dict reset), len=3
    //   4) 0x00 (end marker)
    let mut stream = Vec::new();
    stream.extend_from_slice(&[0x01, 0x00, 0x03, b'a', b'b', b'c', b'd']);
    stream.extend_from_slice(&[0x02, 0x00, 0x01, b'e', b'f']);
    stream.extend_from_slice(&[0x01, 0x00, 0x02, b'g', b'h', b'i']);
    stream.push(0x00);

    let len = stream.len() as u64;
    let mut cur = Cursor::new(stream);
    let pts = scan_lzma2_restart_points(&mut cur, 0, len).unwrap();
    assert_eq!(pts.len(), 2);
    assert_eq!((pts[0].packed_offset, pts[0].unpacked_offset), (0, 0));
    assert_eq!((pts[1].packed_offset, pts[1].unpacked_offset), (12, 6));
}

#[test]
fn test_tar_hole_punch_and_resume_plus_compressed_tar() {
    let tmp = TempDir::new().unwrap();
    let d1 = pseudo_random(31, 131_072); // 128 KiB
    let d2 = pseudo_random(32, 131_072);
    let d3 = pseudo_random(33, 65_536);

    // 1. Plain TAR with crash & resume + hole-punching
    let tar_path = tmp.path().join("bundle.tar");
    {
        let mut tb = tar::Builder::new(File::create(&tar_path).unwrap());
        for (name, data) in [("f1.bin", &d1), ("f2.bin", &d2), ("f3.bin", &d3)] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tb.append_data(&mut h, name, data.as_slice()).unwrap();
        }
        tb.finish().unwrap();
    }

    let out_tar = tmp.path().join("out_tar");
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_c = Arc::clone(&seen);
    let mut opts = ExtractOptions::new(&out_tar);
    opts.punch_chunk_bytes = 64 * 1024;
    opts.on_checkpoint = Some(Arc::new(move |label| {
        if label == "after_entry_complete" && seen_c.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(MeltzipError::Interrupted("crash after tar f1".into()));
        }
        Ok(())
    }));
    assert!(matches!(
        extract_archive(&tar_path, &opts),
        Err(MeltzipError::Interrupted(_))
    ));

    let mut resume_opts = ExtractOptions::new(&out_tar);
    resume_opts.punch_chunk_bytes = 64 * 1024;
    let outcome = extract_archive(&tar_path, &resume_opts).unwrap();
    assert!(outcome.resumed);
    assert_eq!(fs::read(out_tar.join("f1.bin")).unwrap(), d1);
    assert_eq!(fs::read(out_tar.join("f2.bin")).unwrap(), d2);
    assert_eq!(fs::read(out_tar.join("f3.bin")).unwrap(), d3);
    assert!(!tar_path.exists());

    // Build raw tar bytes for compressed variants.
    let mut raw_tar = Vec::new();
    {
        let mut tb = tar::Builder::new(&mut raw_tar);
        let mut h = tar::Header::new_gnu();
        h.set_size(d1.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tb.append_data(&mut h, "hello.bin", d1.as_slice()).unwrap();
        tb.finish().unwrap();
    }

    // 2. .tar.gz
    let tgz = tmp.path().join("a.tar.gz");
    {
        let mut enc = flate2::write::GzEncoder::new(File::create(&tgz).unwrap(), flate2::Compression::fast());
        enc.write_all(&raw_tar).unwrap();
        enc.finish().unwrap();
    }
    let out_tgz = tmp.path().join("out_tgz");
    let mut o = ExtractOptions::new(&out_tgz);
    o.punch_chunk_bytes = 64 * 1024;
    extract_archive(&tgz, &o).unwrap();
    assert_eq!(fs::read(out_tgz.join("hello.bin")).unwrap(), d1);
    assert!(!tgz.exists());

    // 3. .tar.bz2
    let tbz = tmp.path().join("a.tar.bz2");
    {
        let mut enc = bzip2::write::BzEncoder::new(File::create(&tbz).unwrap(), bzip2::Compression::fast());
        enc.write_all(&raw_tar).unwrap();
        enc.finish().unwrap();
    }
    let out_tbz = tmp.path().join("out_tbz");
    extract_archive(&tbz, &ExtractOptions::new(&out_tbz)).unwrap();
    assert_eq!(fs::read(out_tbz.join("hello.bin")).unwrap(), d1);
    assert!(!tbz.exists());

    // 4. .tar.xz
    let txz = tmp.path().join("a.tar.xz");
    {
        let mut enc = lzma_rust2::XzWriter::new(
            File::create(&txz).unwrap(),
            lzma_rust2::XzOptions::with_preset(1),
        )
        .unwrap();
        enc.write_all(&raw_tar).unwrap();
        enc.finish().unwrap();
    }
    let out_txz = tmp.path().join("out_txz");
    let rep = check_archive(&txz, &out_txz, &CheckOptions::default()).unwrap();
    assert_eq!(rep.format, ArchiveFormat::TarXz);
    assert_eq!(rep.total_uncompressed_size, Some(raw_tar.len() as u64));
    extract_archive(&txz, &ExtractOptions::new(&out_txz)).unwrap();
    assert_eq!(fs::read(out_txz.join("hello.bin")).unwrap(), d1);
    assert!(!txz.exists());
}

/// Encode an unsigned integer as a RAR5 vint (7 bits per byte, MSB continuation bit).
fn write_rar5_vint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

/// Wrap a RAR5 header body with `[CRC32][header_size vint][body]`.
fn push_rar5_block(out: &mut Vec<u8>, body: &[u8]) {
    let mut size_and_body = Vec::new();
    write_rar5_vint(&mut size_and_body, body.len() as u64);
    size_and_body.extend_from_slice(body);
    let crc = crc32fast::hash(&size_and_body);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&size_and_body);
}

/// Construct a minimal valid RAR5 archive containing uncompressed (stored) files.
fn build_rar5_stored(path: &Path, files: &[(&str, &[u8])]) {
    let mut out = Vec::new();
    // RAR5 signature
    out.extend_from_slice(&[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00]);

    // Main archive header: type=1, flags=0, archive_flags=0
    let mut main_body = Vec::new();
    write_rar5_vint(&mut main_body, 1); // HEAD_MAIN
    write_rar5_vint(&mut main_body, 0); // header flags
    write_rar5_vint(&mut main_body, 0); // archive flags (non-solid, single volume)
    push_rar5_block(&mut out, &main_body);

    for &(name, data) in files {
        let name_bytes = name.as_bytes();
        let data_crc = crc32fast::hash(data);

        let mut body = Vec::new();
        write_rar5_vint(&mut body, 2); // HEAD_FILE
        write_rar5_vint(&mut body, 0x0002); // HFL_DATA (has data area)
        write_rar5_vint(&mut body, data.len() as u64); // data size (packed)
        write_rar5_vint(&mut body, 0x0004); // FFL_CRC32 (CRC32 present)
        write_rar5_vint(&mut body, data.len() as u64); // unpacked size
        write_rar5_vint(&mut body, 0x20); // attributes (archive)
        body.extend_from_slice(&data_crc.to_le_bytes()); // data CRC32
        write_rar5_vint(&mut body, 0); // compression info: version 0, non-solid, method 0 (store)
        write_rar5_vint(&mut body, 0); // host OS: Windows
        write_rar5_vint(&mut body, name_bytes.len() as u64);
        body.extend_from_slice(name_bytes);

        push_rar5_block(&mut out, &body);
        out.extend_from_slice(data);
    }

    // End of archive header: type=5, flags=0, end_flags=0
    let mut end_body = Vec::new();
    write_rar5_vint(&mut end_body, 5); // HEAD_ENDARC
    write_rar5_vint(&mut end_body, 0); // header flags
    write_rar5_vint(&mut end_body, 0); // end flags
    push_rar5_block(&mut out, &end_body);

    fs::write(path, &out).unwrap();
}

#[test]
fn test_rar5_stored_reverse_truncate_and_resume() {
    let tmp = TempDir::new().unwrap();
    let rar_path = tmp.path().join("sample.rar");
    let out_dir = tmp.path().join("out");

    let alpha = pseudo_random(51, 80_000);
    let beta = pseudo_random(52, 80_000);
    build_rar5_stored(&rar_path, &[("alpha.bin", &alpha), ("beta.bin", &beta)]);
    let orig_len = fs::metadata(&rar_path).unwrap().len();

    assert_eq!(detect_format(&rar_path).unwrap(), ArchiveFormat::Rar5);
    let report = check_archive(&rar_path, &out_dir, &CheckOptions::default()).unwrap();
    assert_eq!(report.format, ArchiveFormat::Rar5);
    assert_eq!(report.file_count, 2);
    assert!(!report.is_solid);
    assert_eq!(list_archive(&rar_path, &None).unwrap().len(), 2);

    // Crash after first extracted member (`beta.bin` in reverse order).
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_c = Arc::clone(&seen);
    let mut opts = ExtractOptions::new(&out_dir);
    opts.on_checkpoint = Some(Arc::new(move |label| {
        if label == "after_entry_complete" && seen_c.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(MeltzipError::Interrupted("crash after rar beta".into()));
        }
        Ok(())
    }));
    assert!(matches!(
        extract_archive(&rar_path, &opts),
        Err(MeltzipError::Interrupted(_))
    ));

    let mid_len = fs::metadata(&rar_path).unwrap().len();
    assert!(
        mid_len < orig_len - 70_000,
        "non-solid RAR should shrink via reverse truncation (orig={orig_len}, mid={mid_len})"
    );
    assert_eq!(fs::read(out_dir.join("beta.bin")).unwrap(), beta);

    // Resume using cached headers in `.meltzip-tail`!
    let outcome = extract_archive(&rar_path, &ExtractOptions::new(&out_dir)).unwrap();
    assert!(outcome.resumed);
    assert_eq!(fs::read(out_dir.join("alpha.bin")).unwrap(), alpha);
    assert_eq!(fs::read(out_dir.join("beta.bin")).unwrap(), beta);
    assert!(!rar_path.exists());
    assert!(!journal_path(&rar_path).exists());
    assert!(!tail_path(&rar_path).exists());
}

#[test]
fn test_resume_output_dir_mismatch_and_check_pending_journal() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("res.zip");
    let out1 = tmp.path().join("out1");
    let out2 = tmp.path().join("out2");

    let d1 = pseudo_random(61, 100_000);
    let d2 = pseudo_random(62, 100_000);
    build_zip(
        &zip_path,
        &[
            ("a.bin", &d1, CompressionMethod::Stored),
            ("b.bin", &d2, CompressionMethod::Stored),
        ],
    );

    let seen = Arc::new(AtomicUsize::new(0));
    let seen_c = Arc::clone(&seen);
    let mut opts = ExtractOptions::new(&out1);
    opts.on_checkpoint = Some(Arc::new(move |label| {
        if label == "after_entry_complete" && seen_c.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(MeltzipError::Interrupted("stop".into()));
        }
        Ok(())
    }));
    assert!(matches!(
        extract_archive(&zip_path, &opts),
        Err(MeltzipError::Interrupted(_))
    ));

    // `check_archive` on half-truncated archive must report pending journal instead of failing.
    let rep = check_archive(&zip_path, &out1, &CheckOptions::default()).unwrap();
    assert!(rep.has_pending_journal);
    let pr = rep.pending_resume.expect("expected pending_resume info");
    assert_eq!(pr.completed_units, 1);
    assert!(pr.can_resume);

    // Resuming into a DIFFERENT output directory must fail with ResumeMismatch.
    let err = extract_archive(&zip_path, &ExtractOptions::new(&out2)).unwrap_err();
    assert!(matches!(err, MeltzipError::ResumeMismatch(_)));
    assert_eq!(err.exit_code(), exit_code::RESUME_MISMATCH);

    // Resuming into the original output directory succeeds.
    let ok = extract_archive(&zip_path, &ExtractOptions::new(&out1)).unwrap();
    assert!(ok.resumed);
    assert_eq!(fs::read(out1.join("a.bin")).unwrap(), d1);
    assert_eq!(fs::read(out1.join("b.bin")).unwrap(), d2);
}

#[test]
fn test_self_overwrite_rejected_before_touching_archive() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("trap.zip");
    build_zip(&zip_path, &[("TRAP.ZIP", b"evil", CompressionMethod::Stored)]);
    let orig_len = fs::metadata(&zip_path).unwrap().len();

    let err = extract_archive(&zip_path, &ExtractOptions::new(tmp.path())).unwrap_err();
    assert!(matches!(err, MeltzipError::SelfOverwrite(_)));
    assert_eq!(err.exit_code(), exit_code::UNSAFE_PATH);
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), orig_len);
    assert!(!journal_path(&zip_path).exists());
}

#[test]
fn test_duplicate_entries_newest_wins_in_reverse() {
    let tmp = TempDir::new().unwrap();
    let rar_path = tmp.path().join("dups.rar");
    let out_dir = tmp.path().join("out");
    build_rar5_stored(&rar_path, &[("dup.txt", b"older"), ("dup.txt", b"newer!")]);

    let outcome = extract_archive(&rar_path, &ExtractOptions::new(&out_dir)).unwrap();
    assert_eq!(outcome.files_extracted, 1);
    assert_eq!(outcome.files_skipped, 1);
    assert_eq!(fs::read(out_dir.join("dup.txt")).unwrap(), b"newer!");
}

#[test]
fn test_overwrite_policy_error_skip_overwrite() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();
    fs::write(out_dir.join("note.txt"), b"existing").unwrap();

    // 1. Default Error policy rejects BEFORE cutting tail and leaves archive & file untouched.
    let z1 = tmp.path().join("z1.zip");
    build_zip(&z1, &[("note.txt", b"new", CompressionMethod::Stored)]);
    let z1_orig_len = fs::metadata(&z1).unwrap().len();
    let err = extract_archive(&z1, &ExtractOptions::new(&out_dir)).unwrap_err();
    assert!(matches!(err, MeltzipError::AlreadyExists(_)));
    assert_eq!(err.exit_code(), exit_code::ALREADY_EXISTS);
    assert_eq!(fs::read(out_dir.join("note.txt")).unwrap(), b"existing");
    assert_eq!(fs::metadata(&z1).unwrap().len(), z1_orig_len);
    assert!(!journal_path(&z1).exists(), "journal must not be created on pre-check failure");
    assert!(!tail_path(&z1).exists(), "tail sidecar must not be created on pre-check failure");

    // 2. Skip policy preserves existing file and increments `files_skipped`.
    let mut skip_opts = ExtractOptions::new(&out_dir);
    skip_opts.overwrite = OverwritePolicy::Skip;
    let res = extract_archive(&z1, &skip_opts).unwrap();
    assert_eq!(res.files_skipped, 1);
    assert_eq!(res.files_extracted, 0);
    assert_eq!(fs::read(out_dir.join("note.txt")).unwrap(), b"existing");

    // 3. Overwrite policy replaces existing file.
    let z2 = tmp.path().join("z2.zip");
    build_zip(&z2, &[("note.txt", b"replaced", CompressionMethod::Stored)]);
    let mut ov_opts = ExtractOptions::new(&out_dir);
    ov_opts.overwrite = OverwritePolicy::Overwrite;
    let res = extract_archive(&z2, &ov_opts).unwrap();
    assert_eq!(res.files_extracted, 1);
    assert_eq!(fs::read(out_dir.join("note.txt")).unwrap(), b"replaced");
}

#[test]
fn test_preserve_mtime_and_long_path_tar() {
    let tmp = TempDir::new().unwrap();
    let tar_path = tmp.path().join("meta.tar");
    let out_dir = tmp.path().join("out");
    let target_secs: u64 = 1_700_000_000;
    let deep_rel = format!(
        "{}/{}/{}/deep.txt",
        "d".repeat(80),
        "e".repeat(80),
        "f".repeat(80)
    );

    {
        let mut tb = tar::Builder::new(File::create(&tar_path).unwrap());
        let mut h = tar::Header::new_gnu();
        let data = b"hello deep world";
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(target_secs);
        h.set_cksum();
        tb.append_data(&mut h, &deep_rel, data.as_slice()).unwrap();
        tb.finish().unwrap();
    }

    extract_archive(&tar_path, &ExtractOptions::new(&out_dir)).unwrap();
    let deep_full = out_dir.join(&deep_rel);
    assert!(deep_full.to_string_lossy().len() > 260);
    let lp = win_long_path(&deep_full);
    assert_eq!(fs::read(&lp).unwrap(), b"hello deep world");
    let mtime = fs::metadata(&lp).unwrap().modified().unwrap();
    assert_eq!(mtime, UNIX_EPOCH + Duration::from_secs(target_secs));
}

#[test]
fn test_tar_mid_entry_hole_punch_and_resume() {
    let tmp = TempDir::new().unwrap();
    if !query_volume_info(tmp.path()).unwrap().supports_sparse {
        return;
    }

    let tar_path = tmp.path().join("huge.tar");
    let out_dir = tmp.path().join("out");
    let big = pseudo_random(77, 512 * 1024);
    {
        let mut tb = tar::Builder::new(File::create(&tar_path).unwrap());
        let mut h = tar::Header::new_gnu();
        h.set_size(big.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tb.append_data(&mut h, "huge.bin", big.as_slice()).unwrap();
        tb.finish().unwrap();
    }

    let chunks = Arc::new(AtomicUsize::new(0));
    let chunks_c = Arc::clone(&chunks);
    let mut opts = ExtractOptions::new(&out_dir);
    opts.punch_chunk_bytes = 64 * 1024;
    opts.on_checkpoint = Some(Arc::new(move |label| {
        if label == "after_tar_chunk" && chunks_c.fetch_add(1, Ordering::SeqCst) == 3 {
            return Err(MeltzipError::Interrupted("crash mid-tar".into()));
        }
        Ok(())
    }));
    assert!(matches!(
        extract_archive(&tar_path, &opts),
        Err(MeltzipError::Interrupted(_))
    ));

    let j = Journal::load(&journal_path(&tar_path)).unwrap();
    assert!(
        !j.punched_ranges.is_empty(),
        "expected mid-entry TAR hole-punch ranges to be recorded"
    );
    assert!(j.in_progress_stored.is_some());

    let mut resume_opts = ExtractOptions::new(&out_dir);
    resume_opts.punch_chunk_bytes = 64 * 1024;
    let outcome = extract_archive(&tar_path, &resume_opts).unwrap();
    assert!(outcome.resumed);
    assert_eq!(fs::read(out_dir.join("huge.bin")).unwrap(), big);
    assert!(!tar_path.exists());
}

#[test]
fn test_cancel_flag_graceful_stop_and_resume() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("cancel.zip");
    let out_dir = tmp.path().join("out");

    let d1 = b"one".to_vec();
    let d2 = b"two".to_vec();
    let d3 = b"three".to_vec();
    build_zip(
        &zip_path,
        &[
            ("1.txt", &d1, CompressionMethod::Stored),
            ("2.txt", &d2, CompressionMethod::Stored),
            ("3.txt", &d3, CompressionMethod::Stored),
        ],
    );

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_c = Arc::clone(&cancel);
    let mut opts = ExtractOptions::new(&out_dir);
    opts.cancel_flag = Some(cancel);
    opts.on_progress = Some(Arc::new(move |ev| {
        if matches!(ev, ProgressEvent::EntryDone { .. }) {
            cancel_c.store(true, Ordering::Release);
        }
    }));

    let err = extract_archive(&zip_path, &opts).unwrap_err();
    assert!(matches!(err, MeltzipError::Interrupted(_)));
    assert_eq!(err.exit_code(), exit_code::INTERRUPTED);
    assert!(journal_path(&zip_path).exists());

    let ok = extract_archive(&zip_path, &ExtractOptions::new(&out_dir)).unwrap();
    assert!(ok.resumed);
    assert_eq!(fs::read(out_dir.join("1.txt")).unwrap(), d1);
    assert_eq!(fs::read(out_dir.join("2.txt")).unwrap(), d2);
    assert_eq!(fs::read(out_dir.join("3.txt")).unwrap(), d3);
}

#[test]
fn test_sevenz_solid_lzma2_restart_resume_and_dict_props() {
    assert_eq!(lzma2_dict_size_from_props(&[0]), Some(4096));
    assert_eq!(lzma2_dict_size_from_props(&[1]), Some(6144));
    assert_eq!(lzma2_dict_size_from_props(&[40]), Some(u32::MAX));
    assert_eq!(lzma2_dict_size_from_props(&[41]), None);

    let tmp = TempDir::new().unwrap();
    if !query_volume_info(tmp.path()).unwrap().supports_sparse {
        return;
    }

    // Build a solid 7z archive with multi-threaded LZMA2 using small 64 KiB block chunks so
    // `Lzma2WriterMt` emits independent dictionary-reset chunks (`0xE0..` / `0x01`).
    let sz_path = tmp.path().join("solid.7z");
    let out_dir = tmp.path().join("out");
    // Preset 0 uses a 256 KiB dictionary; 3 x 300 KiB incompressible files guarantee >= 3
    // independent LZMA2 MT chunks with dictionary-reset points.
    let f1 = pseudo_random(81, 300 * 1024);
    let f2 = pseudo_random(82, 300 * 1024);
    let f3 = pseudo_random(83, 300 * 1024);

    {
        let mut writer = sevenz_rust2::ArchiveWriter::create(&sz_path).unwrap();
        let lzma2_opts = sevenz_rust2::encoder_options::Lzma2Options::from_level_mt(0, 2, 256 * 1024);
        writer.set_content_methods(vec![
            sevenz_rust2::EncoderConfiguration::new(sevenz_rust2::EncoderMethod::LZMA2)
                .with_options(sevenz_rust2::encoder_options::EncoderOptions::Lzma2(lzma2_opts)),
        ]);
        writer
            .push_archive_entries(
                vec![
                    sevenz_rust2::ArchiveEntry::new_file("f1.bin"),
                    sevenz_rust2::ArchiveEntry::new_file("f2.bin"),
                    sevenz_rust2::ArchiveEntry::new_file("f3.bin"),
                ],
                vec![
                    sevenz_rust2::SourceReader::new(Cursor::new(f1.as_slice())),
                    sevenz_rust2::SourceReader::new(Cursor::new(f2.as_slice())),
                    sevenz_rust2::SourceReader::new(Cursor::new(f3.as_slice())),
                ],
            )
            .unwrap();
        writer.finish().unwrap();
    }

    // Inspect with threshold = 0 so `check` reports the solid block's restart points.
    let copts = CheckOptions {
        solid_block_scan_threshold: 0,
        ..Default::default()
    };
    let rep = check_archive(&sz_path, &out_dir, &copts).unwrap();
    assert!(rep.is_solid, "expected a true single solid 7z block");
    assert_eq!(rep.solid_blocks.len(), 1);
    let rp_count = rep.solid_blocks[0].restart_points.unwrap_or(0);
    assert!(rp_count > 1, "expected multiple LZMA2 restart points, got {rp_count}");
    assert!(rep.solid_blocks[0].supports_progressive_free);

    let punched_hit = Arc::new(AtomicBool::new(false));
    let punched_hit_c = Arc::clone(&punched_hit);

    let mut opts = ExtractOptions::new(&out_dir);
    opts.solid_block_scan_threshold = 0;
    opts.punch_chunk_bytes = 64 * 1024;
    opts.on_checkpoint = Some(Arc::new(move |label| {
        if label == "after_7z_solid_punch" {
            punched_hit_c.store(true, Ordering::Release);
            return Err(MeltzipError::Interrupted("crash after 7z solid punch".into()));
        }
        Ok(())
    }));

    let first_res = extract_archive(&sz_path, &opts);
    assert!(
        punched_hit.load(Ordering::Acquire),
        "expected progressive hole-punch to fire inside solid 7z block"
    );
    assert!(matches!(first_res, Err(MeltzipError::Interrupted(_))));
    let j = Journal::load(&journal_path(&sz_path)).unwrap();
    assert!(j.active_7z_restart.is_some());
    assert!(!j.non_resumable_punched);

    let mut ropts = ExtractOptions::new(&out_dir);
    ropts.solid_block_scan_threshold = 0;
    ropts.punch_chunk_bytes = 64 * 1024;
    let ok = extract_archive(&sz_path, &ropts).unwrap();
    assert!(ok.resumed);

    assert_eq!(fs::read(out_dir.join("f1.bin")).unwrap(), f1);
    assert_eq!(fs::read(out_dir.join("f2.bin")).unwrap(), f2);
    assert_eq!(fs::read(out_dir.join("f3.bin")).unwrap(), f3);
    assert!(!sz_path.exists());
}
