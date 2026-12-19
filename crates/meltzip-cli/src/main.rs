use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use clap::{Parser, Subcommand};
use indicatif::{ProgressBar, ProgressStyle};

use meltzip_core::error::exit_code;
use meltzip_core::formats::{ExtractOptions, OverwritePolicy, ProgressEvent};
use meltzip_core::plan::ExtractionStrategy;
use meltzip_core::{CheckOptions, check_archive, extract_archive, list_archive};

#[derive(Parser, Debug)]
#[command(
    name = "meltzip",
    version,
    about = "Crash-safe, in-place archive extractor for Windows (ZIP, 7z, TAR, RAR)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Inspect an archive (or pending resume journal) and estimate peak storage without modifying files
    Check {
        /// Path to the archive (or any volume of a split archive set)
        archive: PathBuf,
        /// Destination directory to check free space against (default: current directory)
        #[arg(short, long, default_value = ".")]
        output: PathBuf,
        /// Password for encrypted archives
        #[arg(short, long, conflicts_with_all = ["password_stdin", "ask_password"])]
        password: Option<String>,
        /// Read password from the first line of stdin (avoids shell history)
        #[arg(long, conflicts_with_all = ["password", "ask_password"])]
        password_stdin: bool,
        /// Prompt interactively for password with echo disabled
        #[arg(long, conflicts_with_all = ["password", "password_stdin"])]
        ask_password: bool,
        /// Minimum chunk size in MiB for NTFS sparse hole-punching
        #[arg(long, default_value_t = 16)]
        punch_chunk_mib: u64,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// List entries inside an archive without modifying any files
    List {
        /// Path to the archive (or any volume of a split archive set)
        archive: PathBuf,
        /// Password for encrypted archives
        #[arg(short, long, conflicts_with_all = ["password_stdin", "ask_password"])]
        password: Option<String>,
        /// Read password from the first line of stdin (avoids shell history)
        #[arg(long, conflicts_with_all = ["password", "ask_password"])]
        password_stdin: bool,
        /// Prompt interactively for password with echo disabled
        #[arg(long, conflicts_with_all = ["password", "password_stdin"])]
        ask_password: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Extract an archive IN PLACE (shrinks and deletes the source archive as it unpacks!)
    Extract {
        /// Path to the archive (or any volume of a split archive set)
        archive: PathBuf,
        /// Destination directory (default: current directory)
        #[arg(short, long, default_value = ".")]
        output: PathBuf,
        /// Password for encrypted archives (prefer --ask-password or --password-stdin)
        #[arg(short, long, conflicts_with_all = ["password_stdin", "ask_password"])]
        password: Option<String>,
        /// Read password from the first line of stdin (requires --yes)
        #[arg(long, conflicts_with_all = ["password", "ask_password"])]
        password_stdin: bool,
        /// Prompt interactively for password with echo disabled
        #[arg(long, conflicts_with_all = ["password", "password_stdin"])]
        ask_password: bool,
        /// Overwrite existing files in the destination directory
        #[arg(long, conflicts_with = "skip_existing")]
        overwrite: bool,
        /// Skip files that already exist in the destination directory
        #[arg(long, conflicts_with = "overwrite")]
        skip_existing: bool,
        /// Do not restore original file modification timestamps (mtime)
        #[arg(long)]
        no_mtime: bool,
        /// Skip damaged entries, save partial bytes as NAME.damaged, log them, and exit with code 6
        #[arg(long)]
        skip_damaged: bool,
        /// Disable post-extraction read-back BLAKE3 verification (NOT recommended)
        #[arg(long)]
        no_verify: bool,
        /// Skip per-file FlushFileBuffers (`sync_all`) to match WinRAR/tar cached-write speed.
        /// Still safe against Ctrl+C, app crash, and antivirus quarantine (via journal + BLAKE3),
        /// but sudden physical power loss may lose files not yet flushed by Windows.
        #[arg(long, alias = "no-fsync")]
        fast: bool,
        /// Proceed even if pre-flight check warns that free disk space may be insufficient
        #[arg(long)]
        force: bool,
        /// Skip the destructive in-place confirmation prompt
        #[arg(short, long)]
        yes: bool,
        /// Minimum chunk size in MiB for NTFS sparse hole-punching
        #[arg(long, default_value_t = 16)]
        punch_chunk_mib: u64,
        /// Worker threads (0 = auto, up to 4 threads when free disk space allows)
        #[arg(short, long, default_value_t = 0)]
        threads: u32,
        /// Output machine-readable JSON summary (disables progress bar)
        #[arg(long)]
        json: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = match cli.command {
        Commands::Check {
            archive,
            output,
            password,
            password_stdin,
            ask_password,
            punch_chunk_mib,
            json,
        } => match resolve_password(password, password_stdin, ask_password) {
            Ok(pw) => cmd_check(archive, output, pw, punch_chunk_mib, json),
            Err(e) => {
                eprintln!("error: {e}");
                exit_code::GENERAL_ERROR
            }
        },
        Commands::List {
            archive,
            password,
            password_stdin,
            ask_password,
            json,
        } => match resolve_password(password, password_stdin, ask_password) {
            Ok(pw) => cmd_list(archive, pw, json),
            Err(e) => {
                eprintln!("error: {e}");
                exit_code::GENERAL_ERROR
            }
        },
        Commands::Extract {
            archive,
            output,
            password,
            password_stdin,
            ask_password,
            overwrite,
            skip_existing,
            no_mtime,
            skip_damaged,
            no_verify,
            fast,
            force,
            yes,
            punch_chunk_mib,
            threads,
            json,
        } => {
            if password_stdin && !yes {
                eprintln!(
                    "error: --password-stdin consumes stdin, so --yes (-y) is also required."
                );
                return ExitCode::from(exit_code::GENERAL_ERROR as u8);
            }
            let pw = match resolve_password(password, password_stdin, ask_password) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(exit_code::GENERAL_ERROR as u8);
                }
            };
            let policy = if overwrite {
                OverwritePolicy::Overwrite
            } else if skip_existing {
                OverwritePolicy::Skip
            } else {
                OverwritePolicy::Error
            };
            cmd_extract(
                archive,
                output,
                pw,
                policy,
                !no_mtime,
                skip_damaged,
                no_verify,
                !fast,
                force,
                yes,
                punch_chunk_mib,
                threads,
                json,
            )
        }
    };
    ExitCode::from(code.clamp(0, 255) as u8)
}

fn resolve_password(
    direct: Option<String>,
    from_stdin: bool,
    ask: bool,
) -> io::Result<Option<String>> {
    if direct.is_some() {
        return Ok(direct);
    }
    if from_stdin {
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        while line.ends_with(['\n', '\r']) {
            line.pop();
        }
        return Ok(Some(line));
    }
    if ask {
        if !io::stdin().is_terminal() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--ask-password requires an interactive terminal (use --password-stdin instead)",
            ));
        }
        let pw = read_password_hidden("Password: ")?;
        return Ok(Some(pw));
    }
    Ok(None)
}

#[cfg(windows)]
fn read_password_hidden(prompt: &str) -> io::Result<String> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };

    struct EchoGuard {
        handle: windows_sys::Win32::Foundation::HANDLE,
        prev_mode: u32,
    }
    impl Drop for EchoGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = SetConsoleMode(self.handle, self.prev_mode);
            }
        }
    }

    eprint!("{prompt}");
    io::stderr().flush()?;

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut prev_mode: u32 = 0;
    if unsafe { GetConsoleMode(handle, &mut prev_mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _guard = EchoGuard { handle, prev_mode };
    if unsafe { SetConsoleMode(handle, prev_mode & !ENABLE_ECHO_INPUT) } == 0 {
        return Err(io::Error::last_os_error());
    }

    let mut line = String::new();
    let res = io::stdin().read_line(&mut line);
    drop(_guard);
    eprintln!();
    res?;
    while line.ends_with(['\n', '\r']) {
        line.pop();
    }
    Ok(line)
}

#[cfg(not(windows))]
fn read_password_hidden(prompt: &str) -> io::Result<String> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    while line.ends_with(['\n', '\r']) {
        line.pop();
    }
    Ok(line)
}

static CANCEL_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

fn install_ctrlc_handler() -> Arc<AtomicBool> {
    let flag = Arc::clone(CANCEL_FLAG.get_or_init(|| Arc::new(AtomicBool::new(false))));
    flag.store(false, Ordering::Release);
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        static INSTALLED: OnceLock<()> = OnceLock::new();
        INSTALLED.get_or_init(|| {
            unsafe extern "system" fn handler(_ctrl_type: u32) -> i32 {
                if let Some(f) = CANCEL_FLAG.get() {
                    let already = f.swap(true, Ordering::AcqRel);
                    if !already {
                        eprintln!(
                            "\nCtrl+C received — finishing current file/chunk safely so you can resume... \
                             (press Ctrl+C again to force terminate)"
                        );
                        return 1; // handled
                    }
                }
                0 // let OS terminate on second Ctrl+C
            }
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(handler), 1);
            }
        });
    }
    flag
}

fn cmd_check(
    archive: PathBuf,
    output: PathBuf,
    password: Option<String>,
    punch_chunk_mib: u64,
    json: bool,
) -> i32 {
    let opts = CheckOptions {
        password,
        punch_chunk_bytes: punch_chunk_mib.max(1) * 1024 * 1024,
        ..Default::default()
    };
    match check_archive(&archive, &output, &opts) {
        Ok(report) => {
            if json {
                match serde_json::to_string_pretty(&report) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("error: failed to serialize report: {e}");
                        return exit_code::GENERAL_ERROR;
                    }
                }
            } else {
                println!("Archive:      {}", report.archive.display());
                if report.volumes.len() > 1 {
                    println!("Volumes:      {} files", report.volumes.len());
                }
                println!(
                    "Format:       {}{}",
                    report.format,
                    if report.is_solid { " (solid)" } else { "" }
                );
                println!("Archive size: {}", format_bytes(report.archive_size));

                if let Some(pr) = &report.pending_resume {
                    println!("Status:       PENDING RESUME (.meltzip-journal found)");
                    println!(
                        "  Completed:  {} units ({} files)",
                        pr.completed_units, pr.completed_files
                    );
                    println!(
                        "  Remaining:  {} of {} ({} hole-punched)",
                        format_bytes(pr.remaining_bytes),
                        format_bytes(pr.original_total_bytes),
                        format_bytes(pr.punched_bytes)
                    );
                    println!("  Output dir: {}", pr.output_dir.display());
                    println!(
                        "  Resumable:  {}",
                        if pr.can_resume { "YES" } else { "NO (non-resumable stream punched)" }
                    );
                    if pr.damaged_so_far > 0 {
                        println!("  Damaged:    {} entries so far", pr.damaged_so_far);
                    }
                } else {
                    if let Some(u) = report.total_uncompressed_size {
                        println!("Uncompressed: {}", format_bytes(u));
                    } else {
                        println!("Uncompressed: unknown (compressed stream)");
                    }
                    if report.entry_count > 0 {
                        println!(
                            "Entries:      {} ({} files, {} dirs)",
                            report.entry_count, report.file_count, report.dir_count
                        );
                    }
                    println!("Strategy:     {}", strategy_label(report.strategy));
                    println!(
                        "Resumable:    {}",
                        if report.resumable {
                            "yes"
                        } else {
                            "no (after hole-punch starts)"
                        }
                    );
                    println!(
                        "Source FS:    {} ({}, sparse: {})",
                        report.source_volume.volume_root,
                        report.source_volume.filesystem,
                        if report.source_volume.supports_sparse {
                            "yes"
                        } else {
                            "no"
                        }
                    );
                    println!(
                        "Target free:  {} on {} ({})",
                        format_bytes(report.output_volume.available_bytes),
                        report.output_volume.volume_root,
                        report.output_volume.filesystem
                    );
                    if let Some(extra) = report.estimated_extra_bytes_needed {
                        println!("Extra needed: ~{}", format_bytes(extra));
                    }
                    if let Some(fits) = report.fits {
                        println!("Fits:         {}", if fits { "YES" } else { "NO" });
                    }
                }
                if !report.solid_blocks.is_empty() {
                    println!("\nLarge 7z solid blocks:");
                    for sb in &report.solid_blocks {
                        let rp = sb
                            .restart_points
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "n/a".to_string());
                        println!(
                            "  - block #{}: {} files, packed {}, unpacked {}, codec {}, restart points: {}, progressive free: {}",
                            sb.block_index,
                            sb.file_count,
                            format_bytes(sb.packed_size),
                            format_bytes(sb.unpacked_size),
                            sb.codec,
                            rp,
                            if sb.supports_progressive_free {
                                "yes"
                            } else {
                                "no"
                            }
                        );
                    }
                }
                for w in &report.warnings {
                    println!("Warning:      {w}");
                }
            }
            if report.fits == Some(false) {
                exit_code::INSUFFICIENT_SPACE
            } else {
                exit_code::OK
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            e.exit_code()
        }
    }
}

fn cmd_list(archive: PathBuf, password: Option<String>, json: bool) -> i32 {
    match list_archive(&archive, &password) {
        Ok(entries) => {
            if json {
                match serde_json::to_string_pretty(&entries) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("error: failed to serialize entries: {e}");
                        return exit_code::GENERAL_ERROR;
                    }
                }
            } else {
                for e in &entries {
                    let kind = if e.is_dir { "DIR " } else { "FILE" };
                    let sz = e
                        .uncompressed_size
                        .map(format_bytes)
                        .unwrap_or_else(|| "?".to_string());
                    let enc = if e.encrypted { " [ENC]" } else { "" };
                    println!("{kind} {:>10}  {:8}  {}{enc}", sz, e.method, e.name);
                }
                println!("Total: {} entries", entries.len());
            }
            exit_code::OK
        }
        Err(e) => {
            eprintln!("error: {e}");
            e.exit_code()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_extract(
    archive: PathBuf,
    output: PathBuf,
    password: Option<String>,
    overwrite: OverwritePolicy,
    preserve_mtime: bool,
    skip_damaged: bool,
    no_verify: bool,
    fsync: bool,
    force: bool,
    yes: bool,
    punch_chunk_mib: u64,
    threads: u32,
    json: bool,
) -> i32 {
    if !yes {
        if !io::stdin().is_terminal() {
            eprintln!(
                "error: in-place extraction shrinks and deletes the source archive. \
                 Pass --yes (-y) to confirm in non-interactive mode."
            );
            return exit_code::GENERAL_ERROR;
        }
        // Probe first to surface non-resumable stream, cross-volume, or pending-resume warnings.
        let check_opts = CheckOptions {
            password: password.clone(),
            punch_chunk_bytes: punch_chunk_mib.max(1) * 1024 * 1024,
            ..Default::default()
        };
        if let Ok(rep) = check_archive(&archive, &output, &check_opts) {
            if rep.has_pending_journal {
                eprintln!(
                    "INFO: Found pending journal — resuming extraction of {} into {}.",
                    rep.archive.display(),
                    output.display()
                );
            } else {
                eprintln!(
                    "WARNING: This will extract {} ({}, {}) into {} IN PLACE and progressively \
                     delete the source archive.",
                    archive.display(),
                    rep.format,
                    format_bytes(rep.archive_size),
                    output.display()
                );
                if !rep.resumable {
                    eprintln!(
                        "WARNING: This format is a non-resumable forward stream — if power is lost \
                         after hole-punching starts, the archive CANNOT be resumed!"
                    );
                }
                if !rep.same_volume_as_output {
                    eprintln!(
                        "NOTE: Archive ({}) and output ({}) are on different volumes; \
                         the source archive will still be deleted.",
                        rep.source_volume.volume_root, rep.output_volume.volume_root
                    );
                }
            }
        } else {
            eprintln!(
                "WARNING: This will extract {} into {} IN PLACE and progressively delete the archive.",
                archive.display(),
                output.display()
            );
        }
        eprint!("Continue? [y/N]: ");
        let _ = io::stderr().flush();
        let mut line = String::new();
        if io::stdin().read_line(&mut line).is_err() {
            return exit_code::GENERAL_ERROR;
        }
        let ans = line.trim().to_ascii_lowercase();
        if ans != "y" && ans != "yes" {
            eprintln!("Aborted.");
            return exit_code::GENERAL_ERROR;
        }
    }

    let cancel_flag = install_ctrlc_handler();

    let mut opts = ExtractOptions::new(output);
    opts.password = password;
    opts.overwrite = overwrite;
    opts.preserve_mtime = preserve_mtime;
    opts.skip_damaged = skip_damaged;
    opts.verify = !no_verify;
    opts.fsync = fsync;
    opts.force = force;
    opts.punch_chunk_bytes = punch_chunk_mib.max(1) * 1024 * 1024;
    opts.threads = threads;
    opts.cancel_flag = Some(cancel_flag);

    let pb_holder: Arc<Mutex<Option<(ProgressBar, bool)>>> = Arc::new(Mutex::new(None));
    if !json {
        let pb_ref = Arc::clone(&pb_holder);
        opts.on_progress = Some(Arc::new(move |ev| match ev {
            ProgressEvent::Started {
                format,
                strategy,
                total_entries,
                total_bytes,
                resumed,
            } => {
                let (pb, byte_mode) = match total_bytes {
                    Some(tb) if *tb > 0 => {
                        let pb = ProgressBar::new(*tb);
                        pb.set_style(
                            ProgressStyle::with_template(
                                "{spinner:.green} [{elapsed_precise}] [{bar:28.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}) {msg}",
                            )
                            .unwrap_or_else(|_| ProgressStyle::default_bar())
                            .progress_chars("=> "),
                        );
                        (pb, true)
                    }
                    _ => {
                        let pb = match total_entries {
                            Some(n) if *n > 0 => ProgressBar::new(*n as u64),
                            _ => ProgressBar::new_spinner(),
                        };
                        pb.set_style(
                            ProgressStyle::with_template(
                                "{spinner:.green} [{elapsed_precise}] [{bar:28.cyan/blue}] {pos}/{len} {msg}",
                            )
                            .unwrap_or_else(|_| ProgressStyle::default_bar())
                            .progress_chars("=> "),
                        );
                        (pb, false)
                    }
                };
                let tag = if *resumed { "Resuming" } else { "Extracting" };
                pb.set_message(format!("{tag} {format} ({})", strategy_label(*strategy)));
                *pb_ref.lock().unwrap() = Some((pb, byte_mode));
            }
            ProgressEvent::BytesProgress { delta } => {
                if let Some((pb, true)) = pb_ref.lock().unwrap().as_ref() {
                    pb.inc(*delta);
                }
            }
            ProgressEvent::EntryDone {
                name,
                entries_done,
                total_freed,
                ..
            } => {
                if let Some((pb, byte_mode)) = pb_ref.lock().unwrap().as_ref() {
                    if !*byte_mode {
                        pb.set_position(*entries_done as u64);
                    }
                    pb.set_message(format!(
                        "{entries_done} files | freed {} | {name}",
                        format_bytes(*total_freed)
                    ));
                }
            }
            ProgressEvent::EntrySkipped { name, reason } => {
                if let Some((pb, _)) = pb_ref.lock().unwrap().as_ref() {
                    pb.println(format!("SKIPPED: {name} ({reason})"));
                }
            }
            ProgressEvent::EntryDamaged { name, reason, .. } => {
                if let Some((pb, _)) = pb_ref.lock().unwrap().as_ref() {
                    pb.println(format!("DAMAGED (skipped): {name} — {reason}"));
                }
            }
            ProgressEvent::SpaceFreed { .. } => {}
        }));
    }

    let res = extract_archive(&archive, &opts);
    if let Some((pb, _)) = pb_holder.lock().unwrap().take() {
        pb.finish_and_clear();
    }

    match res {
        Ok(outcome) => {
            if json {
                match serde_json::to_string_pretty(&outcome) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("error: failed to serialize outcome: {e}");
                        return exit_code::GENERAL_ERROR;
                    }
                }
            } else {
                let status = if outcome.damaged.is_empty() {
                    "Done!"
                } else {
                    "Done with damaged entries!"
                };
                println!(
                    "{status} ({}, {}{})",
                    outcome.format,
                    strategy_label(outcome.strategy),
                    if outcome.resumed { ", resumed" } else { "" }
                );
                println!(
                    "  Extracted: {} files, {} dirs, {} skipped ({} written)",
                    outcome.files_extracted,
                    outcome.dirs_created,
                    outcome.files_skipped,
                    format_bytes(outcome.bytes_written)
                );
                println!(
                    "  Freed:     {} via truncate, {} via hole-punch (archive was {})",
                    format_bytes(outcome.bytes_freed_truncate),
                    format_bytes(outcome.bytes_freed_punch),
                    format_bytes(outcome.original_archive_size)
                );
                if let Some(log) = &outcome.damaged_log_path {
                    println!(
                        "  Damaged:   {} entries (see {})",
                        outcome.damaged.len(),
                        log.display()
                    );
                }
            }
            if !outcome.damaged.is_empty() {
                exit_code::COMPLETED_WITH_DAMAGED
            } else {
                exit_code::OK
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            e.exit_code()
        }
    }
}

fn strategy_label(s: ExtractionStrategy) -> &'static str {
    match s {
        ExtractionStrategy::ReverseTruncate => "reverse truncate",
        ExtractionStrategy::ReverseTruncateWithHolePunch => "reverse truncate + hole-punch",
        ExtractionStrategy::ForwardHolePunch => "forward + hole-punch",
        ExtractionStrategy::ForwardStandard => "forward (no sparse support)",
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}
