//! Automated real-world stress tests and benchmarks for `meltzip-core` and `meltzip.exe`.
//! Run in release mode:
//!   cargo test --offline --release --workspace --test stress -- --ignored --nocapture --test-threads=1

use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use zip::write::SimpleFileOptions;
use zip::{AesMode, CompressionMethod};

use meltzip_core::error::{MeltzipError, exit_code};
use meltzip_core::formats::{ExtractOptions, OverwritePolicy};
use meltzip_core::fs_ops::{allocated_size, open_sequential_ro, query_volume_info};
use meltzip_core::journal::{journal_path, tail_path};
use meltzip_core::{CheckOptions, check_archive, extract_archive, list_archive};

fn pseudo_random(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let v = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        out.push((v >> 56) as u8);
    }
    out
}

fn dir_allocated_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += dir_allocated_bytes(&p);
        } else if let Ok(f) = open_sequential_ro(&p) {
            total += allocated_size(&f)
                .unwrap_or_else(|_| f.metadata().map(|m| m.len()).unwrap_or(0));
        }
    }
    total
}

fn file_allocated_bytes(path: &Path) -> u64 {
    match open_sequential_ro(path) {
        Ok(f) => allocated_size(&f).unwrap_or_else(|_| f.metadata().map(|m| m.len()).unwrap_or(0)),
        Err(_) => 0,
    }
}

/// Spawn a background sampler polling every 15 ms for `archive_alloc + out_dir_alloc + sidecars`.
fn start_peak_sampler(archive: PathBuf, out_dir: PathBuf) -> (Arc<AtomicBool>, Arc<AtomicU64>, thread::JoinHandle<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU64::new(0));
    let stop_c = Arc::clone(&stop);
    let peak_c = Arc::clone(&peak);
    let handle = thread::spawn(move || {
        let j = journal_path(&archive);
        let t = tail_path(&archive);
        while !stop_c.load(Ordering::Acquire) {
            let cur = file_allocated_bytes(&archive)
                + file_allocated_bytes(&j)
                + file_allocated_bytes(&t)
                + dir_allocated_bytes(&out_dir);
            peak_c.fetch_max(cur, Ordering::AcqRel);
            thread::sleep(Duration::from_millis(15));
        }
    });
    (stop, peak, handle)
}

fn hash_file(path: &Path) -> [u8; 32] {
    let mut f = File::open(path).unwrap();
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 512 * 1024];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    *h.finalize().as_bytes()
}

/// 1. Exhaustive crash-resume: abort at EVERY SINGLE checkpoint across ZIP, 7z, and plain TAR.
#[test]
#[ignore = "stress test"]
fn stress_exhaustive_crash_resume_all_checkpoints() {
    let d1 = pseudo_random(101, 40_000);
    let d2 = pseudo_random(102, 220_000); // > 3 * 64 KiB for mid-entry hole-punch
    let d3 = pseudo_random(103, 55_000);
    let empty: Vec<u8> = Vec::new();

    // --- ZIP ---
    let tmp = TempDir::new().unwrap();
    let master_zip = tmp.path().join("master.zip");
    {
        let mut zw = zip::ZipWriter::new(File::create(&master_zip).unwrap());
        zw.add_directory("nested/", SimpleFileOptions::default()).unwrap();
        zw.start_file("nested/a.bin", SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)).unwrap();
        zw.write_all(&d1).unwrap();
        zw.start_file("big_stored.bin", SimpleFileOptions::default().compression_method(CompressionMethod::Stored)).unwrap();
        zw.write_all(&d2).unwrap();
        zw.start_file("zero.bin", SimpleFileOptions::default().compression_method(CompressionMethod::Stored)).unwrap();
        zw.write_all(&empty).unwrap();
        zw.start_file("last.bin", SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)).unwrap();
        zw.write_all(&d3).unwrap();
        zw.finish().unwrap();
    }

    let labels: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let labels_c = Arc::clone(&labels);
    {
        let probe = tmp.path().join("probe.zip");
        fs::copy(&master_zip, &probe).unwrap();
        let mut opts = ExtractOptions::new(tmp.path().join("probe_out"));
        opts.punch_chunk_bytes = 64 * 1024;
        opts.on_checkpoint = Some(Arc::new(move |lbl| {
            labels_c.lock().unwrap().push(lbl.to_string());
            Ok(())
        }));
        extract_archive(&probe, &opts).unwrap();
    }
    let total_zip_cps = labels.lock().unwrap().len();
    let mut zip_failures = Vec::new();
    for k in 0..total_zip_cps {
        let lbl = labels.lock().unwrap()[k].clone();
        let run_dir = tmp.path().join(format!("zip_run_{k}"));
        let out_dir = run_dir.join("out");
        fs::create_dir_all(&run_dir).unwrap();
        let arch = run_dir.join("t.zip");
        fs::copy(&master_zip, &arch).unwrap();

        let count = Arc::new(AtomicUsize::new(0));
        let count_c = Arc::clone(&count);
        let mut opts = ExtractOptions::new(&out_dir);
        opts.punch_chunk_bytes = 64 * 1024;
        opts.on_checkpoint = Some(Arc::new(move |_| {
            if count_c.fetch_add(1, Ordering::SeqCst) == k {
                return Err(MeltzipError::Interrupted(format!("cp#{k}")));
            }
            Ok(())
        }));
        let err = extract_archive(&arch, &opts);
        if !matches!(err, Err(MeltzipError::Interrupted(_))) {
            zip_failures.push(format!("ZIP cp#{k} ({lbl}): expected Interrupted, got {err:?}"));
            continue;
        }
        let mut ropts = ExtractOptions::new(&out_dir);
        ropts.punch_chunk_bytes = 64 * 1024;
        match extract_archive(&arch, &ropts) {
            Ok(_) => {
                let ok = fs::read(out_dir.join("nested/a.bin")).ok().as_deref() == Some(d1.as_slice())
                    && fs::read(out_dir.join("big_stored.bin")).ok().as_deref() == Some(d2.as_slice())
                    && fs::read(out_dir.join("zero.bin")).ok().as_deref() == Some(empty.as_slice())
                    && fs::read(out_dir.join("last.bin")).ok().as_deref() == Some(d3.as_slice())
                    && !arch.exists()
                    && !journal_path(&arch).exists()
                    && !tail_path(&arch).exists();
                if !ok {
                    zip_failures.push(format!("ZIP cp#{k} ({lbl}): content/cleanup mismatch after resume"));
                }
            }
            Err(e) => {
                zip_failures.push(format!("ZIP cp#{k} ({lbl}): resume FAILED: {e}"));
            }
        }
        let _ = fs::remove_dir_all(&run_dir);
    }
    println!("[STRESS] ZIP exhaustive crash-resume: {}/{total_zip_cps} passed", total_zip_cps - zip_failures.len());
    for f in &zip_failures {
        println!("  FAIL: {f}");
    }

    // --- Plain TAR (with mid-entry hole punch) ---
    let master_tar = tmp.path().join("master.tar");
    {
        let mut tb = tar::Builder::new(File::create(&master_tar).unwrap());
        for (name, data) in [("a.bin", &d1), ("big.bin", &d2), ("c.bin", &d3)] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tb.append_data(&mut h, name, data.as_slice()).unwrap();
        }
        tb.finish().unwrap();
    }
    let tar_labels: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let tar_labels_c = Arc::clone(&tar_labels);
    {
        let probe = tmp.path().join("probe.tar");
        fs::copy(&master_tar, &probe).unwrap();
        let mut opts = ExtractOptions::new(tmp.path().join("probe_tar_out"));
        opts.punch_chunk_bytes = 64 * 1024;
        opts.on_checkpoint = Some(Arc::new(move |lbl| {
            tar_labels_c.lock().unwrap().push(lbl.to_string());
            Ok(())
        }));
        extract_archive(&probe, &opts).unwrap();
    }
    let total_tar_cps = tar_labels.lock().unwrap().len();
    let mut tar_failures = Vec::new();
    for k in 0..total_tar_cps {
        let lbl = tar_labels.lock().unwrap()[k].clone();
        let run_dir = tmp.path().join(format!("tar_run_{k}"));
        let out_dir = run_dir.join("out");
        fs::create_dir_all(&run_dir).unwrap();
        let arch = run_dir.join("t.tar");
        fs::copy(&master_tar, &arch).unwrap();

        let count = Arc::new(AtomicUsize::new(0));
        let count_c = Arc::clone(&count);
        let mut opts = ExtractOptions::new(&out_dir);
        opts.punch_chunk_bytes = 64 * 1024;
        opts.on_checkpoint = Some(Arc::new(move |_| {
            if count_c.fetch_add(1, Ordering::SeqCst) == k {
                return Err(MeltzipError::Interrupted(format!("cp#{k}")));
            }
            Ok(())
        }));
        let _ = extract_archive(&arch, &opts);

        let mut ropts = ExtractOptions::new(&out_dir);
        ropts.punch_chunk_bytes = 64 * 1024;
        match extract_archive(&arch, &ropts) {
            Ok(_) => {
                let ok = fs::read(out_dir.join("a.bin")).ok().as_deref() == Some(d1.as_slice())
                    && fs::read(out_dir.join("big.bin")).ok().as_deref() == Some(d2.as_slice())
                    && fs::read(out_dir.join("c.bin")).ok().as_deref() == Some(d3.as_slice())
                    && !arch.exists()
                    && !journal_path(&arch).exists();
                if !ok {
                    tar_failures.push(format!("TAR cp#{k} ({lbl}): content/cleanup mismatch"));
                }
            }
            Err(e) => tar_failures.push(format!("TAR cp#{k} ({lbl}): resume FAILED: {e}")),
        }
        let _ = fs::remove_dir_all(&run_dir);
    }
    println!("[STRESS] TAR exhaustive crash-resume: {}/{total_tar_cps} passed", total_tar_cps - tar_failures.len());
    for f in &tar_failures {
        println!("  FAIL: {f}");
    }

    // --- 7z (multi-block) ---
    let master_7z = tmp.path().join("master.7z");
    {
        let mut w = sevenz_rust2::ArchiveWriter::create(&master_7z).unwrap();
        w.push_archive_entry(sevenz_rust2::ArchiveEntry::new_file("a.bin"), Some(Cursor::new(&d1))).unwrap();
        w.push_archive_entry(sevenz_rust2::ArchiveEntry::new_file("b.bin"), Some(Cursor::new(&d3))).unwrap();
        w.finish().unwrap();
    }
    let sz_labels: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sz_labels_c = Arc::clone(&sz_labels);
    {
        let probe = tmp.path().join("probe.7z");
        fs::copy(&master_7z, &probe).unwrap();
        let mut opts = ExtractOptions::new(tmp.path().join("probe_7z_out"));
        opts.on_checkpoint = Some(Arc::new(move |lbl| {
            sz_labels_c.lock().unwrap().push(lbl.to_string());
            Ok(())
        }));
        extract_archive(&probe, &opts).unwrap();
    }
    let total_sz_cps = sz_labels.lock().unwrap().len();
    let mut sz_failures = Vec::new();
    for k in 0..total_sz_cps {
        let lbl = sz_labels.lock().unwrap()[k].clone();
        let run_dir = tmp.path().join(format!("sz_run_{k}"));
        let out_dir = run_dir.join("out");
        fs::create_dir_all(&run_dir).unwrap();
        let arch = run_dir.join("t.7z");
        fs::copy(&master_7z, &arch).unwrap();

        let count = Arc::new(AtomicUsize::new(0));
        let count_c = Arc::clone(&count);
        let mut opts = ExtractOptions::new(&out_dir);
        opts.on_checkpoint = Some(Arc::new(move |_| {
            if count_c.fetch_add(1, Ordering::SeqCst) == k {
                return Err(MeltzipError::Interrupted(format!("cp#{k}")));
            }
            Ok(())
        }));
        let _ = extract_archive(&arch, &opts);

        match extract_archive(&arch, &ExtractOptions::new(&out_dir)) {
            Ok(_) => {
                let ok = fs::read(out_dir.join("a.bin")).ok().as_deref() == Some(d1.as_slice())
                    && fs::read(out_dir.join("b.bin")).ok().as_deref() == Some(d3.as_slice())
                    && !arch.exists()
                    && !journal_path(&arch).exists()
                    && !tail_path(&arch).exists();
                if !ok {
                    sz_failures.push(format!("7z cp#{k} ({lbl}): content/cleanup mismatch"));
                }
            }
            Err(e) => sz_failures.push(format!("7z cp#{k} ({lbl}): resume FAILED: {e}")),
        }
        let _ = fs::remove_dir_all(&run_dir);
    }
    println!("[STRESS] 7z  exhaustive crash-resume: {}/{total_sz_cps} passed", total_sz_cps - sz_failures.len());
    for f in &sz_failures {
        println!("  FAIL: {f}");
    }

    assert!(zip_failures.is_empty(), "ZIP crash-resume failures: {zip_failures:#?}");
    assert!(tar_failures.is_empty(), "TAR crash-resume failures: {tar_failures:#?}");
    assert!(sz_failures.is_empty(), "7z crash-resume failures: {sz_failures:#?}");
}

/// 2. Split archive crash & resume across deleted trailing volumes.
#[test]
#[ignore = "stress test"]
fn stress_split_archive_crash_across_volumes() {
    let tmp = TempDir::new().unwrap();
    let full = tmp.path().join("full.zip");
    let out_dir = tmp.path().join("out");
    let d1 = pseudo_random(201, 200_000);
    let d2 = pseudo_random(202, 200_000);
    let d3 = pseudo_random(203, 200_000);
    {
        let mut zw = zip::ZipWriter::new(File::create(&full).unwrap());
        for (n, d) in [("1.bin", &d1), ("2.bin", &d2), ("3.bin", &d3)] {
            zw.start_file(n, SimpleFileOptions::default().compression_method(CompressionMethod::Stored)).unwrap();
            zw.write_all(d).unwrap();
        }
        zw.finish().unwrap();
    }
    let raw = fs::read(&full).unwrap();
    fs::remove_file(&full).unwrap();
    let vol_count = raw.len().div_ceil(100_000);
    for (i, chunk) in raw.chunks(100_000).enumerate() {
        fs::write(tmp.path().join(format!("arc.zip.{:03}", i + 1)), chunk).unwrap();
    }

    let seen = Arc::new(AtomicUsize::new(0));
    let seen_c = Arc::clone(&seen);
    let mut opts = ExtractOptions::new(&out_dir);
    opts.on_checkpoint = Some(Arc::new(move |lbl| {
        if lbl == "after_entry_complete" && seen_c.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(MeltzipError::Interrupted("stop after vol delete".into()));
        }
        Ok(())
    }));
    let vol3 = tmp.path().join("arc.zip.003");
    assert!(matches!(extract_archive(&vol3, &opts), Err(MeltzipError::Interrupted(_))));

    let last_vol = tmp.path().join(format!("arc.zip.{vol_count:03}"));
    assert!(!last_vol.exists(), "trailing volume should already be deleted");

    let vol1 = tmp.path().join("arc.zip.001");
    let rep = check_archive(&vol1, &out_dir, &CheckOptions::default()).unwrap();
    assert!(rep.has_pending_journal);
    assert!(rep.pending_resume.as_ref().unwrap().can_resume);

    let ok = extract_archive(&vol1, &ExtractOptions::new(&out_dir)).unwrap();
    assert!(ok.resumed);
    assert_eq!(fs::read(out_dir.join("1.bin")).unwrap(), d1);
    assert_eq!(fs::read(out_dir.join("2.bin")).unwrap(), d2);
    assert_eq!(fs::read(out_dir.join("3.bin")).unwrap(), d3);
    for i in 1..=vol_count {
        assert!(!tmp.path().join(format!("arc.zip.{i:03}")).exists());
    }
    println!("[STRESS] Split ZIP ({vol_count} vols) crash-resume across deleted volumes: PASS");
}

/// 3. Encrypted ZIP (AES-256) and 7z (AES-256) — none / wrong / right password.
#[test]
#[ignore = "stress test"]
fn stress_encrypted_zip_and_7z() {
    let tmp = TempDir::new().unwrap();
    let secret = b"top secret payload 2026!".repeat(500);
    let pw = "Rahasia!123";

    // ZIP AES-256
    let z = tmp.path().join("enc.zip");
    {
        let mut zw = zip::ZipWriter::new(File::create(&z).unwrap());
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .with_aes_encryption(AesMode::Aes256, pw);
        zw.start_file("secret.txt", opts).unwrap();
        zw.write_all(&secret).unwrap();
        zw.finish().unwrap();
    }
    let out_z = tmp.path().join("out_z");
    let e_none = extract_archive(&z, &ExtractOptions::new(&out_z)).unwrap_err();
    println!("[STRESS] ZIP AES no-password -> {e_none} (exit {})", e_none.exit_code());
    assert_eq!(e_none.exit_code(), exit_code::PASSWORD_REQUIRED);
    assert!(z.exists());

    let mut wrong_opts = ExtractOptions::new(&out_z);
    wrong_opts.password = Some("salah".into());
    let e_wrong = extract_archive(&z, &wrong_opts).unwrap_err();
    println!("[STRESS] ZIP AES wrong-password -> {e_wrong} (exit {})", e_wrong.exit_code());
    assert!(z.exists());

    let mut ok_opts = ExtractOptions::new(&out_z);
    ok_opts.password = Some(pw.into());
    extract_archive(&z, &ok_opts).unwrap();
    assert_eq!(fs::read(out_z.join("secret.txt")).unwrap(), secret);
    println!("[STRESS] ZIP AES right-password -> PASS (exit 0)");

    // 7z AES-256
    let sz = tmp.path().join("enc.7z");
    {
        let mut w = sevenz_rust2::ArchiveWriter::create(&sz).unwrap();
        w.set_content_methods(vec![
            sevenz_rust2::encoder_options::AesEncoderOptions::new(pw.into()).into(),
            sevenz_rust2::EncoderMethod::LZMA2.into(),
        ]);
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("secret.txt"),
            Some(Cursor::new(&secret)),
        )
        .unwrap();
        w.finish().unwrap();
    }
    let out_sz = tmp.path().join("out_sz");
    let e_none = extract_archive(&sz, &ExtractOptions::new(&out_sz)).unwrap_err();
    println!("[STRESS] 7z AES no-password -> {e_none} (exit {})", e_none.exit_code());
    assert_eq!(e_none.exit_code(), exit_code::PASSWORD_REQUIRED);
    assert!(sz.exists());

    let mut wrong_opts = ExtractOptions::new(&out_sz);
    wrong_opts.password = Some("salah".into());
    let e_wrong = extract_archive(&sz, &wrong_opts).unwrap_err();
    println!("[STRESS] 7z AES wrong-password -> {e_wrong} (exit {})", e_wrong.exit_code());
    assert!(sz.exists());

    let mut ok_opts = ExtractOptions::new(&out_sz);
    ok_opts.password = Some(pw.into());
    extract_archive(&sz, &ok_opts).unwrap();
    assert_eq!(fs::read(out_sz.join("secret.txt")).unwrap(), secret);
    println!("[STRESS] 7z AES right-password -> PASS (exit 0)");
}

/// 4. 7z multi-codec test (COPY, LZMA, LZMA2, BZIP2, DEFLATE, PPMD, BCJ_X86+LZMA2).
#[test]
#[ignore = "stress test"]
fn stress_sevenz_multi_codec() {
    let tmp = TempDir::new().unwrap();
    let data = b"Hello multi-codec 7z test payload! ".repeat(2000);
    let codecs: &[(&str, Vec<sevenz_rust2::EncoderConfiguration>)] = &[
        ("COPY", vec![sevenz_rust2::EncoderMethod::COPY.into()]),
        ("LZMA", vec![sevenz_rust2::EncoderMethod::LZMA.into()]),
        ("LZMA2", vec![sevenz_rust2::EncoderMethod::LZMA2.into()]),
        ("BZIP2", vec![sevenz_rust2::EncoderMethod::BZIP2.into()]),
        ("DEFLATE", vec![sevenz_rust2::EncoderMethod::DEFLATE.into()]),
        ("PPMD", vec![sevenz_rust2::EncoderMethod::PPMD.into()]),
        (
            "BCJ_X86+LZMA2",
            vec![
                sevenz_rust2::EncoderMethod::LZMA2.into(),
                sevenz_rust2::EncoderMethod::BCJ_X86_FILTER.into(),
            ],
        ),
    ];
    let mut failures = Vec::new();
    for (label, methods) in codecs {
        let p = tmp.path().join(format!("{label}.7z"));
        let out = tmp.path().join(format!("out_{label}"));
        let mut w = sevenz_rust2::ArchiveWriter::create(&p).unwrap();
        w.set_content_methods(methods.clone());
        match w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("payload.txt"),
            Some(Cursor::new(&data)),
        ) {
            Ok(_) => {
                w.finish().unwrap();
                match extract_archive(&p, &ExtractOptions::new(&out)) {
                    Ok(_) if fs::read(out.join("payload.txt")).ok().as_deref() == Some(data.as_slice()) => {
                        println!("[STRESS] 7z codec {label}: PASS");
                    }
                    Ok(_) => failures.push(format!("{label}: content mismatch")),
                    Err(e) => failures.push(format!("{label}: extract error: {e}")),
                }
            }
            Err(e) => println!("[STRESS] 7z codec {label}: writer skipped ({e})"),
        }
    }
    assert!(failures.is_empty(), "7z codec failures: {failures:#?}");
}

/// 5. Unicode filenames, 0-byte files, corrupt ZIP local header `--skip-damaged`, and `tar.exe` interop.
#[test]
#[ignore = "stress test"]
fn stress_unicode_corrupt_header_and_tar_exe_interop() {
    let tmp = TempDir::new().unwrap();
    let names = [
        "日本語/テスト.txt",
        "مرحبا.txt",
        "catatan café (final) [2026].txt",
        "🚀/data.bin",
        "empty.txt",
    ];
    let payloads: Vec<Vec<u8>> = names
        .iter()
        .enumerate()
        .map(|(i, n)| if *n == "empty.txt" { vec![] } else { format!("isi-{i}-{n}").into_bytes() })
        .collect();

    // ZIP
    let z = tmp.path().join("uni.zip");
    {
        let mut zw = zip::ZipWriter::new(File::create(&z).unwrap());
        for (n, p) in names.iter().zip(&payloads) {
            zw.start_file(*n, SimpleFileOptions::default()).unwrap();
            zw.write_all(p).unwrap();
        }
        zw.finish().unwrap();
    }
    let oz = tmp.path().join("oz");
    extract_archive(&z, &ExtractOptions::new(&oz)).unwrap();
    for (n, p) in names.iter().zip(&payloads) {
        assert_eq!(&fs::read(oz.join(n)).unwrap(), p, "ZIP Unicode mismatch for {n}");
    }
    println!("[STRESS] ZIP Unicode + 0-byte: PASS");

    // 7z
    let sz = tmp.path().join("uni.7z");
    {
        let mut w = sevenz_rust2::ArchiveWriter::create(&sz).unwrap();
        for (n, p) in names.iter().zip(&payloads) {
            w.push_archive_entry(
                sevenz_rust2::ArchiveEntry::new_file(n),
                Some(Cursor::new(p)),
            )
            .unwrap();
        }
        w.finish().unwrap();
    }
    let osz = tmp.path().join("osz");
    extract_archive(&sz, &ExtractOptions::new(&osz)).unwrap();
    for (n, p) in names.iter().zip(&payloads) {
        assert_eq!(&fs::read(osz.join(n)).unwrap(), p, "7z Unicode mismatch for {n}");
    }
    println!("[STRESS] 7z  Unicode + 0-byte: PASS");

    // TAR
    let tr = tmp.path().join("uni.tar");
    {
        let mut tb = tar::Builder::new(File::create(&tr).unwrap());
        for (n, p) in names.iter().zip(&payloads) {
            let mut h = tar::Header::new_gnu();
            h.set_size(p.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tb.append_data(&mut h, n, p.as_slice()).unwrap();
        }
        tb.finish().unwrap();
    }
    let otr = tmp.path().join("otr");
    extract_archive(&tr, &ExtractOptions::new(&otr)).unwrap();
    for (n, p) in names.iter().zip(&payloads) {
        assert_eq!(&fs::read(otr.join(n)).unwrap(), p, "TAR Unicode mismatch for {n}");
    }
    println!("[STRESS] TAR Unicode + 0-byte: PASS");

    // Corrupt ZIP local file header signature (`PK\x03\x04` -> `XX\x03\x04`) with `--skip-damaged`
    let bad = tmp.path().join("bad_lfh.zip");
    {
        let mut zw = zip::ZipWriter::new(File::create(&bad).unwrap());
        zw.start_file("ok1.txt", SimpleFileOptions::default().compression_method(CompressionMethod::Stored)).unwrap();
        zw.write_all(b"good-1").unwrap();
        zw.start_file("broken.txt", SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)).unwrap();
        zw.write_all(b"broken-body").unwrap();
        zw.start_file("ok2.txt", SimpleFileOptions::default().compression_method(CompressionMethod::Stored)).unwrap();
        zw.write_all(b"good-2").unwrap();
        zw.finish().unwrap();
    }
    {
        let mut raw = fs::read(&bad).unwrap();
        let za = zip::ZipArchive::new(Cursor::new(&raw)).unwrap();
        let off = za.by_index_data(1).unwrap().header_start() as usize;
        raw[off] = b'X';
        fs::write(&bad, &raw).unwrap();
    }
    let obad = tmp.path().join("obad");
    let mut bopts = ExtractOptions::new(&obad);
    bopts.skip_damaged = true;
    let outcome = extract_archive(&bad, &bopts).unwrap();
    assert_eq!(outcome.damaged.len(), 1);
    assert_eq!(outcome.damaged[0].name, "broken.txt");
    assert_eq!(fs::read(obad.join("ok1.txt")).unwrap(), b"good-1");
    assert_eq!(fs::read(obad.join("ok2.txt")).unwrap(), b"good-2");
    println!("[STRESS] ZIP corrupt local header + --skip-damaged: PASS");

    // Windows `tar.exe` interop (`.zip`, `.tar.gz`, `.tar.zst`)
    let src = tmp.path().join("src_tar");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/hello world.txt"), b"from bsdtar!").unwrap();
    fs::write(src.join("empty.txt"), b"").unwrap();
    for (args, out_file, out_dir_name) in [
        (vec!["-a", "-cf"], "bsdtar.zip", "ob_zip"),
        (vec!["-czf"], "bsdtar.tar.gz", "ob_tgz"),
        (vec!["--zstd", "-cf"], "bsdtar.tar.zst", "ob_tzst"),
    ] {
        let arch = tmp.path().join(out_file);
        let status = std::process::Command::new("tar.exe")
            .args(&args)
            .arg(&arch)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success(), "tar.exe failed for {out_file}");
        let od = tmp.path().join(out_dir_name);
        extract_archive(&arch, &ExtractOptions::new(&od)).unwrap();
        assert_eq!(fs::read(od.join("sub/hello world.txt")).unwrap(), b"from bsdtar!");
        assert_eq!(fs::read(od.join("empty.txt")).unwrap(), b"");
        println!("[STRESS] tar.exe interop ({out_file}): PASS");
    }
}

/// 6. Simulate Windows Defender brief exclusive lock (`ERROR_SHARING_VIOLATION` / os error 32).
#[test]
#[ignore = "stress test"]
fn stress_windows_sharing_violation_probe() {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = TempDir::new().unwrap();
        let z = tmp.path().join("lock.zip");
        let out_dir = tmp.path().join("out");
        let payload = pseudo_random(301, 50_000);
        {
            let mut zw = zip::ZipWriter::new(File::create(&z).unwrap());
            zw.start_file("app.bin", SimpleFileOptions::default().compression_method(CompressionMethod::Stored)).unwrap();
            zw.write_all(&payload).unwrap();
            zw.finish().unwrap();
        }
        let target = out_dir.join("app.bin");
        let mut opts = ExtractOptions::new(&out_dir);
        opts.on_checkpoint = Some(Arc::new(move |lbl| {
            if lbl == "before_verify" && target.exists() {
                let locked = fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0) // exclusive lock like AV scanner
                    .open(&target)
                    .unwrap();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(120));
                    drop(locked);
                });
            }
            Ok(())
        }));
        let res = extract_archive(&z, &opts);
        assert!(
            res.is_ok(),
            "expected retry backoff to survive 120ms exclusive lock, got {res:?}"
        );
        assert_eq!(fs::read(out_dir.join("app.bin")).unwrap(), payload);
        println!("[STRESS] Sharing violation (120ms exclusive lock): AUTO-RECOVERED via retry backoff (PASS)");
    }
}

/// 7. ZIP64 (`large_file(true)`), 65,540-entry ZIP64 `check`/`list`, and 1,000-tiny-file extract benchmark.
#[test]
#[ignore = "stress test"]
fn stress_zip64_and_many_small_files() {
    let tmp = TempDir::new().unwrap();

    // 7a. ZIP64 forced via `large_file(true)` — full extract + resume
    let z64 = tmp.path().join("z64.zip");
    let out64 = tmp.path().join("out64");
    let d1 = pseudo_random(401, 100_000);
    let d2 = pseudo_random(402, 100_000);
    {
        let mut zw = zip::ZipWriter::new(File::create(&z64).unwrap());
        let opts = SimpleFileOptions::default()
            .large_file(true)
            .compression_method(CompressionMethod::Deflated);
        zw.start_file("a.bin", opts).unwrap();
        zw.write_all(&d1).unwrap();
        zw.start_file("b.bin", opts).unwrap();
        zw.write_all(&d2).unwrap();
        zw.finish().unwrap();
    }
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_c = Arc::clone(&seen);
    let mut eopts = ExtractOptions::new(&out64);
    eopts.on_checkpoint = Some(Arc::new(move |lbl| {
        if lbl == "after_entry_complete" && seen_c.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(MeltzipError::Interrupted("z64 crash".into()));
        }
        Ok(())
    }));
    assert!(matches!(extract_archive(&z64, &eopts), Err(MeltzipError::Interrupted(_))));
    let ok = extract_archive(&z64, &ExtractOptions::new(&out64)).unwrap();
    assert!(ok.resumed);
    assert_eq!(fs::read(out64.join("a.bin")).unwrap(), d1);
    assert_eq!(fs::read(out64.join("b.bin")).unwrap(), d2);
    println!("[STRESS] ZIP64 (large_file=true) extract + crash-resume: PASS");

    // 7b. 65,540-entry ZIP64 `check` & `list`
    let many_z64 = tmp.path().join("many65540.zip");
    let t0 = Instant::now();
    {
        let f = File::create(&many_z64).unwrap();
        let mut zw = zip::ZipWriter::new(std::io::BufWriter::with_capacity(1024 * 1024, f));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..65_540usize {
            zw.start_file(format!("d{}/f{i}.txt", i / 1000), opts).unwrap();
        }
        zw.finish().unwrap();
    }
    let t_build = t0.elapsed();
    let t1 = Instant::now();
    let rep = check_archive(&many_z64, &tmp.path().join("o"), &CheckOptions::default()).unwrap();
    let t_check = t1.elapsed();
    let t2 = Instant::now();
    let entries = list_archive(&many_z64, &None).unwrap();
    let t_list = t2.elapsed();
    assert_eq!(rep.file_count, 65_540);
    assert_eq!(entries.len(), 65_540);
    println!(
        "[STRESS] ZIP64 65,540 entries: build={t_build:.2?}, check={t_check:.2?}, list={t_list:.2?} (archive={:.2} MiB)",
        fs::metadata(&many_z64).unwrap().len() as f64 / (1024.0 * 1024.0)
    );
    fs::remove_file(&many_z64).unwrap();

    // 7c. 1,000 tiny files extraction speed (measures journal.save + sync_all overhead)
    let k1 = tmp.path().join("1k.zip");
    {
        let f = File::create(&k1).unwrap();
        let mut zw = zip::ZipWriter::new(std::io::BufWriter::new(f));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..1_000usize {
            zw.start_file(format!("f{i}.txt"), opts).unwrap();
            zw.write_all(b"hi").unwrap();
        }
        zw.finish().unwrap();
    }
    let out1k = tmp.path().join("out1k");
    let t3 = Instant::now();
    let mut o = ExtractOptions::new(&out1k);
    o.overwrite = OverwritePolicy::Overwrite;
    extract_archive(&k1, &o).unwrap();
    let dt = t3.elapsed();
    println!(
        "[BENCH] 1,000 tiny files extract (verify=on): {:.2?} ({:.0} files/sec)",
        dt,
        1000.0 / dt.as_secs_f64()
    );
}

/// 8. 512 MiB large-archive benchmarks measuring actual peak NTFS disk usage & throughput.
#[test]
#[ignore = "stress test"]
fn stress_large_512mb_peak_disk_and_throughput() {
    let tmp = TempDir::new().unwrap();
    let vol = query_volume_info(tmp.path()).unwrap();
    println!("[BENCH] Volume: {} ({}, sparse={})", vol.volume_root, vol.filesystem, vol.supports_sparse);

    let seed_1m = pseudo_random(999, 1024 * 1024);
    let mib = |b: u64| b as f64 / (1024.0 * 1024.0);

    // Helper: build 16 x 32 MiB Stored ZIP (512 MiB)
    let build_multi_zip = |path: &Path| {
        let f = File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(std::io::BufWriter::with_capacity(4 * 1024 * 1024, f));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..16u8 {
            zw.start_file(format!("part_{i:02}.bin"), opts).unwrap();
            let mut block = seed_1m.clone();
            block[0] = i;
            for _ in 0..32 {
                zw.write_all(&block).unwrap();
            }
        }
        zw.finish().unwrap();
    };

    // 8a. 512 MiB multi-file ZIP (verify=true)
    for verify in [true, false] {
        let z = tmp.path().join(format!("multi512_v{verify}.zip"));
        let out = tmp.path().join(format!("out_multi_v{verify}"));
        build_multi_zip(&z);
        let arch_sz = fs::metadata(&z).unwrap().len();
        let (stop, peak, handle) = start_peak_sampler(z.clone(), out.clone());
        let mut opts = ExtractOptions::new(&out);
        opts.verify = verify;
        let t0 = Instant::now();
        extract_archive(&z, &opts).unwrap();
        let dt = t0.elapsed();
        stop.store(true, Ordering::Release);
        handle.join().unwrap();
        let pk = peak.load(Ordering::Acquire);
        println!(
            "[BENCH] 512 MiB ZIP (16x32 MiB, verify={verify}): time={dt:.2?} ({:.1} MiB/s) | archive={:.1} MiB | normal_peak={:.1} MiB | meltzip_peak={:.1} MiB | saved={:.1} MiB",
            mib(arch_sz) / dt.as_secs_f64(),
            mib(arch_sz),
            mib(arch_sz * 2),
            mib(pk),
            mib((arch_sz * 2).saturating_sub(pk)),
        );
        // Spot-check first & last file hash
        let mut expected_h = blake3::Hasher::new();
        let mut b0 = seed_1m.clone();
        b0[0] = 0;
        for _ in 0..32 {
            expected_h.update(&b0);
        }
        assert_eq!(hash_file(&out.join("part_00.bin")), *expected_h.finalize().as_bytes());
        fs::remove_dir_all(&out).unwrap();
    }

    // 8b. 512 MiB SINGLE-FILE Stored ZIP (mid-entry NTFS hole-punch, chunk=32 MiB)
    {
        let z = tmp.path().join("single512.zip");
        let out = tmp.path().join("out_single");
        let f = File::create(&z).unwrap();
        let mut zw = zip::ZipWriter::new(std::io::BufWriter::with_capacity(4 * 1024 * 1024, f));
        zw.start_file("giant.iso", SimpleFileOptions::default().compression_method(CompressionMethod::Stored)).unwrap();
        for _ in 0..512 {
            zw.write_all(&seed_1m).unwrap();
        }
        zw.finish().unwrap();
        let arch_sz = fs::metadata(&z).unwrap().len();
        let (stop, peak, handle) = start_peak_sampler(z.clone(), out.clone());
        let mut opts = ExtractOptions::new(&out);
        opts.punch_chunk_bytes = 32 * 1024 * 1024;
        let t0 = Instant::now();
        let res = extract_archive(&z, &opts).unwrap();
        let dt = t0.elapsed();
        stop.store(true, Ordering::Release);
        handle.join().unwrap();
        let pk = peak.load(Ordering::Acquire);
        println!(
            "[BENCH] 512 MiB SINGLE-FILE ZIP (punch=32 MiB, verify=true): time={dt:.2?} ({:.1} MiB/s) | archive={:.1} MiB | normal_peak={:.1} MiB | meltzip_peak={:.1} MiB | punched={:.1} MiB | saved={:.1} MiB",
            mib(arch_sz) / dt.as_secs_f64(),
            mib(arch_sz),
            mib(arch_sz * 2),
            mib(pk),
            mib(res.bytes_freed_punch),
            mib((arch_sz * 2).saturating_sub(pk)),
        );
        fs::remove_dir_all(&out).unwrap();
    }

    // 8c. 512 MiB SINGLE-FILE plain TAR (mid-entry NTFS hole-punch, chunk=32 MiB)
    {
        let tr = tmp.path().join("single512.tar");
        let out = tmp.path().join("out_tar512");
        {
            let f = File::create(&tr).unwrap();
            let mut bw = std::io::BufWriter::with_capacity(4 * 1024 * 1024, f);
            let mut h = tar::Header::new_gnu();
            h.set_path("giant.bin").unwrap();
            h.set_size(512 * 1024 * 1024);
            h.set_mode(0o644);
            h.set_cksum();
            bw.write_all(h.as_bytes()).unwrap();
            for _ in 0..512 {
                bw.write_all(&seed_1m).unwrap();
            }
            bw.write_all(&[0u8; 1024]).unwrap(); // tar EOF blocks
            bw.flush().unwrap();
        }
        let arch_sz = fs::metadata(&tr).unwrap().len();
        let (stop, peak, handle) = start_peak_sampler(tr.clone(), out.clone());
        let mut opts = ExtractOptions::new(&out);
        opts.punch_chunk_bytes = 32 * 1024 * 1024;
        let t0 = Instant::now();
        let res = extract_archive(&tr, &opts).unwrap();
        let dt = t0.elapsed();
        stop.store(true, Ordering::Release);
        handle.join().unwrap();
        let pk = peak.load(Ordering::Acquire);
        println!(
            "[BENCH] 512 MiB SINGLE-FILE TAR (punch=32 MiB, verify=true): time={dt:.2?} ({:.1} MiB/s) | archive={:.1} MiB | normal_peak={:.1} MiB | meltzip_peak={:.1} MiB | punched={:.1} MiB | saved={:.1} MiB",
            mib(arch_sz) / dt.as_secs_f64(),
            mib(arch_sz),
            mib(arch_sz * 2),
            mib(pk),
            mib(res.bytes_freed_punch),
            mib((arch_sz * 2).saturating_sub(pk)),
        );
        assert!(
            res.bytes_freed_punch <= arch_sz,
            "bytes_freed_punch ({}) must not exceed archive size ({arch_sz})",
            res.bytes_freed_punch
        );
        fs::remove_dir_all(&out).unwrap();
    }
}
