#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod context_menu;
mod settings;

use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meltzip_core::error::MeltzipError;
use meltzip_core::formats::{ExtractOptions, ExtractOutcome, OverwritePolicy, ProgressEvent};
use meltzip_core::plan::{ArchiveReport, EntrySummary};
use meltzip_core::{CheckOptions, check_archive, extract_archive, list_archive};
use settings::UserSettings;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};

slint::include_modules!();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetMode {
    Auto,
    Here,
    ToFolder,
}

#[derive(Debug, PartialEq, Eq)]
enum LaunchAction {
    InstallMenu,
    UninstallMenu,
    Help,
    Open {
        archive: Option<PathBuf>,
        mode: TargetMode,
    },
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> LaunchAction {
    let mut archive: Option<PathBuf> = None;
    let mut mode = TargetMode::Auto;

    for arg in args.into_iter().skip(1) {
        match arg.as_str() {
            "--install-menu" => return LaunchAction::InstallMenu,
            "--uninstall-menu" => return LaunchAction::UninstallMenu,
            "--help" | "-h" => return LaunchAction::Help,
            "--here" => mode = TargetMode::Here,
            "--to-folder" => mode = TargetMode::ToFolder,
            _ if arg.starts_with('-') => {}
            _ => {
                if archive.is_none() {
                    archive = Some(PathBuf::from(arg));
                }
            }
        }
    }

    LaunchAction::Open { archive, mode }
}

#[cfg(windows)]
fn attach_parent_console_if_present() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // SAFETY: `ATTACH_PARENT_PROCESS` attaches stdout/stderr to the caller's console if one exists.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console_if_present() {}

/// Apply native Windows 11 rounded corners (`DWMWCP_ROUND`) and subtle dark rim border
/// to our frameless window (prevents black/square corners while keeping OS drop shadow).
#[cfg(windows)]
fn apply_win11_rounded_frame(window: &slint::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWCP_ROUND, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute,
    };

    window.with_winit_window(|winit_win| {
        if let Ok(handle) = winit_win.window_handle()
            && let RawWindowHandle::Win32(win32) = handle.as_raw()
        {
            let hwnd = win32.hwnd.get() as *mut core::ffi::c_void;
            let pref: i32 = DWMWCP_ROUND;
            // Subtle graphite rim (COLORREF = 0x00BBGGRR) matching matte charcoal card.
            let border_color: u32 = 0x0046_423E;
            // SAFETY: Valid Win32 `HWND` obtained from active winit window; attribute sizes match `u32`/`i32`.
            unsafe {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    (&pref as *const i32).cast(),
                    std::mem::size_of::<i32>() as u32,
                );
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_BORDER_COLOR as u32,
                    (&border_color as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
        }
    });
}

#[cfg(not(windows))]
fn apply_win11_rounded_frame(_window: &slint::Window) {}

fn run_cli_action(action: &LaunchAction) -> ExitCode {
    attach_parent_console_if_present();
    match action {
        LaunchAction::Help => {
            println!(
                "meltzip-gui — GUI desktop & menu klik kanan Windows untuk MeltZip\n\n\
                 Penggunaan:\n  \
                 meltzip-gui [ARSIP] [--here | --to-folder]\n  \
                 meltzip-gui --install-menu     Pasang menu klik kanan Windows Explorer (HKCU)\n  \
                 meltzip-gui --uninstall-menu   Hapus menu klik kanan Windows Explorer (HKCU)"
            );
            ExitCode::SUCCESS
        }
        LaunchAction::InstallMenu => match std::env::current_exe() {
            Ok(exe) => match context_menu::install(&exe) {
                Ok(count) => {
                    println!(
                        "Menu klik kanan MeltZip dipasang untuk {count} ekstensi (HKCU).\n\
                         Di Windows 11, pilih 'Show more options' (Shift + Klik Kanan)."
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("Gagal memasang menu klik kanan: {err}");
                    ExitCode::FAILURE
                }
            },
            Err(err) => {
                eprintln!("Gagal membaca path meltzip-gui.exe: {err}");
                ExitCode::FAILURE
            }
        },
        LaunchAction::UninstallMenu => match context_menu::uninstall() {
            Ok(count) => {
                println!("Menu klik kanan MeltZip dihapus ({count} ekstensi dibersihkan).");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Gagal menghapus menu klik kanan: {err}");
                ExitCode::FAILURE
            }
        },
        LaunchAction::Open { .. } => unreachable!(),
    }
}

fn main() -> ExitCode {
    let action = parse_args(std::env::args());
    let (initial_archive, initial_mode) = match action {
        LaunchAction::Open { archive, mode } => (archive, mode),
        other => return run_cli_action(&other),
    };

    if let Some(archive) = initial_archive.as_ref()
        && matches!(initial_mode, TargetMode::Here | TargetMode::ToFolder)
    {
        match run_popup_mode(archive.clone(), initial_mode) {
            PopupExit::Done => return ExitCode::SUCCESS,
            PopupExit::Failed => return ExitCode::FAILURE,
            PopupExit::OpenFull => {
                return run_full_window(Some(archive.clone()), initial_mode);
            }
        }
    }

    run_full_window(initial_archive, initial_mode)
}

enum PopupExit {
    Done,
    OpenFull,
    Failed,
}

// ============================================================================
// Shared state, progress snapshot & helpers
// ============================================================================

struct AppState {
    check_seq: AtomicU64,
    list_seq: AtomicU64,
    cancel_flag: Arc<AtomicBool>,
    started_at: Mutex<Option<Instant>>,
    original_archive_size: AtomicU64,
    last_extracted_dir: Mutex<Option<PathBuf>>,
    all_entries: Mutex<Vec<EntrySummary>>,
}

impl AppState {
    fn new() -> Self {
        Self {
            check_seq: AtomicU64::new(0),
            list_seq: AtomicU64::new(0),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            started_at: Mutex::new(None),
            original_archive_size: AtomicU64::new(0),
            last_extracted_dir: Mutex::new(None),
            all_entries: Mutex::new(Vec::new()),
        }
    }
}

struct ProgressTracker {
    started_at: Instant,
    last_emit: Instant,
    total_entries: Option<usize>,
    total_bytes: Option<u64>,
    entries_done: usize,
    total_freed: u64,
    bytes_written: u64,
    bytes_completed: u64,
    current_file: String,
    resumed: bool,
    original_size: u64,
}

struct ProgressSnapshot {
    title: &'static str,
    percent_num: String,
    fraction: f32,
    eta_label: String,
    current_file: String,
    speed_text: String,
    shrink_text: String,
}

impl ProgressTracker {
    fn new(started_at: Instant, resumed: bool, original_size: u64) -> Self {
        Self {
            started_at,
            last_emit: started_at - Duration::from_secs(1),
            total_entries: None,
            total_bytes: None,
            entries_done: 0,
            total_freed: 0,
            bytes_written: 0,
            bytes_completed: 0,
            current_file: String::new(),
            resumed,
            original_size,
        }
    }

    fn apply_event(&mut self, ev: &ProgressEvent) -> bool {
        let mut force_emit = false;
        match ev {
            ProgressEvent::Started {
                total_entries,
                total_bytes,
                resumed,
                ..
            } => {
                self.total_entries = *total_entries;
                self.total_bytes = *total_bytes;
                self.resumed = *resumed;
                force_emit = true;
            }
            ProgressEvent::BytesProgress { delta } => {
                self.bytes_written = self.bytes_written.saturating_add(*delta);
            }
            ProgressEvent::EntryDone {
                name,
                bytes_written,
                entries_done,
                total_freed,
            } => {
                self.current_file = name.clone();
                self.bytes_completed = self.bytes_completed.saturating_add(*bytes_written);
                self.bytes_written = self.bytes_written.max(self.bytes_completed);
                self.entries_done = (*entries_done).max(self.entries_done);
                self.total_freed = (*total_freed).max(self.total_freed);
            }
            ProgressEvent::EntrySkipped { name, .. } => {
                self.current_file = format!("(dilewati) {name}");
                self.entries_done = self.entries_done.saturating_add(1);
            }
            ProgressEvent::EntryDamaged { name, .. } => {
                self.current_file = format!("(rusak) {name}");
                self.entries_done = self.entries_done.saturating_add(1);
                force_emit = true;
            }
            ProgressEvent::SpaceFreed { total_freed, .. } => {
                self.total_freed = (*total_freed).max(self.total_freed);
            }
        }
        force_emit
    }

    fn snapshot(&self) -> ProgressSnapshot {
        let elapsed_secs = self.started_at.elapsed().as_secs_f64();
        let bytes_per_sec = if elapsed_secs >= 0.2 && self.bytes_written > 0 {
            self.bytes_written as f64 / elapsed_secs
        } else {
            0.0
        };

        let (fraction, eta_label) = match self.total_bytes {
            Some(tb) if tb > 0 && !self.resumed => {
                let f = (self.bytes_written as f64 / tb as f64).clamp(0.0, 1.0) as f32;
                let eta = if bytes_per_sec > 1.0 && tb > self.bytes_written {
                    let rem_secs = (tb - self.bytes_written) as f64 / bytes_per_sec;
                    format!("sisa ~{}", format_eta(rem_secs))
                } else if self.bytes_written >= tb {
                    "finishing…".to_string()
                } else {
                    "menghitung…".to_string()
                };
                (f, eta)
            }
            _ => match self.total_entries {
                Some(total) if total > 0 => {
                    let f = (self.entries_done as f32 / total as f32).clamp(0.0, 1.0);
                    (f, format!("{}/{total} file", self.entries_done))
                }
                _ => (0.25, format!("{} file", self.entries_done)),
            },
        };

        let pct = (fraction * 100.0).round() as u32;
        let speed_text = if bytes_per_sec > 0.0 {
            format!("{}/s", format_bytes(bytes_per_sec as u64))
        } else {
            format_bytes(self.bytes_written)
        };

        let shrink_text = if self.original_size > 0 {
            let remaining = self.original_size.saturating_sub(self.total_freed);
            format!("sisa arsip {}", format_bytes(remaining))
        } else {
            String::new()
        };

        ProgressSnapshot {
            title: if self.resumed {
                "Melanjutkan"
            } else {
                "Mengekstrak"
            },
            percent_num: pct.to_string(),
            fraction,
            eta_label,
            current_file: self.current_file.clone(),
            speed_text,
            shrink_text,
        }
    }
}

fn build_extract_options(
    output_dir: &Path,
    password: Option<String>,
    settings: &UserSettings,
    cancel_flag: Arc<AtomicBool>,
) -> ExtractOptions {
    let overwrite = match settings.overwrite_index {
        1 => OverwritePolicy::Overwrite,
        2 => OverwritePolicy::Skip,
        _ => OverwritePolicy::Error,
    };
    let threads = if settings.threads_index == 1 { 1 } else { 0 };
    let mut opts = ExtractOptions::new(output_dir);
    opts.password = password;
    opts.fsync = !settings.fast;
    opts.verify = settings.verify;
    opts.skip_damaged = settings.skip_damaged;
    opts.preserve_mtime = settings.preserve_mtime;
    opts.overwrite = overwrite;
    opts.threads = threads;
    opts.cancel_flag = Some(cancel_flag);
    opts
}

fn format_outcome_message(outcome: &ExtractOutcome, elapsed: Duration) -> (i32, String) {
    let skipped_part = if outcome.files_skipped > 0 {
        format!(", {} dilewati", outcome.files_skipped)
    } else {
        String::new()
    };
    let resumed_part = if outcome.resumed { " (resume)" } else { "" };

    if outcome.damaged.is_empty() {
        (
            1,
            format!(
                "{} file ({}){} selesai{resumed_part} dalam {} — arsip asli dihapus.",
                outcome.files_extracted,
                format_bytes(outcome.bytes_written),
                skipped_part,
                format_duration(elapsed),
            ),
        )
    } else {
        let log_hint = outcome
            .damaged_log_path
            .as_ref()
            .map(|p| format!(" Log: {}", p.display()))
            .unwrap_or_default();
        (
            2,
            format!(
                "{} rusak, {} file ({}){} diekstrak dalam {}.{log_hint}",
                outcome.damaged.len(),
                outcome.files_extracted,
                format_bytes(outcome.bytes_written),
                skipped_part,
                format_duration(elapsed),
            ),
        )
    }
}

fn open_folder_in_explorer(dir: &Path) {
    if dir.as_os_str().is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        let _ = Command::new("explorer.exe").arg(dir).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
    }
}

fn build_filtered_rows(entries: &[EntrySummary], filter: &str) -> (String, ModelRc<ArchiveEntryRow>) {
    let q = filter.trim().to_ascii_lowercase();
    let rows: Vec<ArchiveEntryRow> = entries
        .iter()
        .filter(|e| q.is_empty() || e.name.to_ascii_lowercase().contains(&q))
        .map(|e| ArchiveEntryRow {
            name: e.name.clone().into(),
            size: if e.is_dir {
                "—".into()
            } else {
                e.uncompressed_size
                    .map(format_bytes)
                    .unwrap_or_else(|| "?".into())
                    .into()
            },
            method: e.method.clone().into(),
            is_dir: e.is_dir,
            encrypted: e.encrypted,
        })
        .collect();
    let summary = if q.is_empty() {
        format!("{} item", rows.len())
    } else {
        format!("{} dari {} item", rows.len(), entries.len())
    };
    (summary, ModelRc::from(Rc::new(VecModel::from(rows))))
}

// ============================================================================
// Compact Frameless Popup Mode (--here / --to-folder)
// ============================================================================

fn run_popup_mode(archive: PathBuf, mode: TargetMode) -> PopupExit {
    let popup = match ExtractPopup::new() {
        Ok(w) => w,
        Err(err) => {
            attach_parent_console_if_present();
            eprintln!("Gagal membuat popup MeltZip: {err}");
            return PopupExit::Failed;
        }
    };

    let state = Arc::new(AppState::new());
    let output_dir = Arc::new(Mutex::new(default_output_dir(&archive, mode)));
    let switch_to_full = Arc::new(AtomicBool::new(false));
    let settings = Arc::new(Mutex::new(UserSettings::load()));

    let file_name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| archive.display().to_string());
    let mode_label = match mode {
        TargetMode::Here => "Ekstrak di sini",
        _ => "Ekstrak ke folder",
    };

    popup.set_archive_name(file_name.into());
    popup.set_mode_title(mode_label.into());
    popup.set_target_display(output_dir.lock().unwrap().to_string_lossy().as_ref().into());
    popup.set_auto_close(settings.lock().unwrap().auto_close_popup);
    popup.set_phase(0);

    // Apply native Windows 11 rounded corners + shadow once window handle exists.
    let frame_applied = Arc::new(AtomicBool::new(false));
    let spin_timer = Timer::default();
    {
        let weak = popup.as_weak();
        let st = Arc::clone(&state);
        let applied = Arc::clone(&frame_applied);
        let angle = Rc::new(std::cell::Cell::new(0.0f32));
        spin_timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            let Some(w) = weak.upgrade() else { return };
            if !applied.load(Ordering::Acquire) && w.window().has_winit_window() {
                applied.store(true, Ordering::Release);
                apply_win11_rounded_frame(w.window());
            }
            let phase = w.get_phase();
            if phase == 0 || phase == 2 {
                let next = (angle.get() + 9.0) % 360.0;
                angle.set(next);
                w.set_spin_angle(next);
            }
            if phase == 2
                && let Some(t0) = *st.started_at.lock().unwrap()
            {
                w.set_elapsed_text(format_duration(t0.elapsed()).into());
            }
        });
    }

    // Drag & minimize for frameless window
    {
        let weak = popup.as_weak();
        popup.on_drag_window(move || {
            if let Some(w) = weak.upgrade() {
                w.window().with_winit_window(|win| {
                    let _ = win.drag_window();
                });
            }
        });
    }
    {
        let weak = popup.as_weak();
        popup.on_minimize_window(move || {
            if let Some(w) = weak.upgrade() {
                w.window().with_winit_window(|win| {
                    win.set_minimized(true);
                });
            }
        });
    }

    // Toggle auto-close preference
    {
        let weak = popup.as_weak();
        let sref = Arc::clone(&settings);
        popup.on_toggle_auto_close(move || {
            if let Some(w) = weak.upgrade() {
                let mut s = sref.lock().unwrap();
                s.auto_close_popup = w.get_auto_close();
                s.save();
            }
        });
    }

    // Intercept window close while extracting
    {
        let weak = popup.as_weak();
        let st = Arc::clone(&state);
        popup.window().on_close_requested(move || {
            let Some(w) = weak.upgrade() else {
                return CloseRequestResponse::HideWindow;
            };
            if w.get_phase() == 2 && !w.get_is_cancelling() {
                st.cancel_flag.store(true, Ordering::Release);
                w.set_is_cancelling(true);
                w.set_progress_title("Membatalkan…".into());
                CloseRequestResponse::KeepWindowShown
            } else if w.get_phase() == 2 {
                CloseRequestResponse::KeepWindowShown
            } else {
                CloseRequestResponse::HideWindow
            }
        });
    }

    popup_trigger_check(&popup, &state, &archive, &output_dir);

    {
        let weak = popup.as_weak();
        let st = Arc::clone(&state);
        let arch = archive.clone();
        let out_ref = Arc::clone(&output_dir);
        popup.on_recheck_password(move || {
            if let Some(w) = weak.upgrade() {
                popup_trigger_check(&w, &st, &arch, &out_ref);
            }
        });
    }

    {
        let weak = popup.as_weak();
        let sw = Arc::clone(&switch_to_full);
        popup.on_open_full_ui(move || {
            sw.store(true, Ordering::Release);
            if let Some(w) = weak.upgrade() {
                let _ = w.hide();
            }
        });
    }

    {
        let st = Arc::clone(&state);
        let out_ref = Arc::clone(&output_dir);
        popup.on_open_output_folder(move || {
            let target = st
                .last_extracted_dir
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| out_ref.lock().unwrap().clone());
            open_folder_in_explorer(&target);
        });
    }

    {
        let weak = popup.as_weak();
        let st = Arc::clone(&state);
        popup.on_cancel_or_close(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_phase() == 2 {
                if !w.get_is_cancelling() {
                    st.cancel_flag.store(true, Ordering::Release);
                    w.set_is_cancelling(true);
                    w.set_progress_title("Membatalkan…".into());
                }
            } else {
                let _ = w.hide();
            }
        });
    }

    {
        let weak = popup.as_weak();
        let st = Arc::clone(&state);
        let arch = archive.clone();
        let out_ref = Arc::clone(&output_dir);
        let sref = Arc::clone(&settings);
        popup.on_start_extract(move || {
            let Some(w) = weak.upgrade() else { return };
            let target_dir = out_ref.lock().unwrap().clone();
            let password = {
                let pw = w.get_password().to_string();
                if pw.is_empty() { None } else { Some(pw) }
            };
            let cur_settings = sref.lock().unwrap().clone();
            let is_resume = w.get_has_pending_journal();
            let original_size = st.original_archive_size.load(Ordering::Acquire);

            st.cancel_flag.store(false, Ordering::Release);
            let started_at = Instant::now();
            *st.started_at.lock().unwrap() = Some(started_at);
            *st.last_extracted_dir.lock().unwrap() = Some(target_dir.clone());

            w.set_phase(2);
            w.set_is_cancelling(false);
            w.set_can_open_folder(false);
            w.set_progress_title(if is_resume { "Melanjutkan" } else { "Mengekstrak" }.into());
            w.set_percent_num("0".into());
            w.set_eta_label("menghitung…".into());
            w.set_elapsed_text("0.0s".into());
            w.set_progress_fraction(0.0);
            w.set_progress_current_file("".into());
            w.set_progress_speed_text("".into());
            w.set_archive_shrink_text(
                if original_size > 0 {
                    format!("sisa arsip {}", format_bytes(original_size))
                } else {
                    String::new()
                }
                .into(),
            );

            let tracker = Arc::new(Mutex::new(ProgressTracker::new(
                started_at,
                is_resume,
                original_size,
            )));
            let weak_prog = w.as_weak();
            let tracker_cb = Arc::clone(&tracker);
            let mut opts = build_extract_options(
                &target_dir,
                password,
                &cur_settings,
                Arc::clone(&st.cancel_flag),
            );
            opts.on_progress = Some(Arc::new(move |ev: &ProgressEvent| {
                let mut t = tracker_cb.lock().unwrap();
                let force = t.apply_event(ev);
                let now = Instant::now();
                if force || now.duration_since(t.last_emit) >= Duration::from_millis(50) {
                    t.last_emit = now;
                    let snap = t.snapshot();
                    let _ = weak_prog.upgrade_in_event_loop(move |w| {
                        if w.get_phase() != 2 {
                            return;
                        }
                        if !w.get_is_cancelling() {
                            w.set_progress_title(snap.title.into());
                        }
                        w.set_percent_num(snap.percent_num.into());
                        w.set_progress_fraction(snap.fraction);
                        w.set_eta_label(snap.eta_label.into());
                        w.set_progress_current_file(snap.current_file.into());
                        w.set_progress_speed_text(snap.speed_text.into());
                        w.set_archive_shrink_text(snap.shrink_text.into());
                    });
                }
            }));

            let weak_done = w.as_weak();
            let st_done = Arc::clone(&st);
            let arch_done = arch.clone();
            let close_on_ok = cur_settings.auto_close_popup;
            std::thread::spawn(move || {
                let res = extract_archive(&arch_done, &opts);
                let elapsed = started_at.elapsed();
                *st_done.started_at.lock().unwrap() = None;

                let _ = weak_done.upgrade_in_event_loop(move |w| {
                    w.set_is_cancelling(false);
                    w.set_elapsed_text(format_duration(elapsed).into());
                    match res {
                        Ok(outcome) => {
                            let (kind, msg) = format_outcome_message(&outcome, elapsed);
                            w.set_phase(3);
                            w.set_progress_fraction(1.0);
                            w.set_can_open_folder(true);
                            w.set_result_kind(kind);
                            w.set_result_message(msg.into());
                            if kind == 1 && close_on_ok {
                                let wc = w.as_weak();
                                Timer::single_shot(Duration::from_millis(900), move || {
                                    if let Some(win) = wc.upgrade() {
                                        let _ = win.hide();
                                    }
                                });
                            }
                        }
                        Err(MeltzipError::PasswordRequired(_)) => {
                            w.set_phase(1);
                            w.set_show_password(true);
                            w.set_has_pending_journal(false);
                            w.set_status_note("Password salah atau dibutuhkan.".into());
                            w.set_can_start(true);
                        }
                        Err(MeltzipError::Interrupted(_)) => {
                            w.set_phase(3);
                            w.set_can_open_folder(true);
                            w.set_result_kind(2);
                            w.set_result_message(
                                "Dibatalkan dengan aman. Klik kanan lagi untuk melanjutkan.".into(),
                            );
                        }
                        Err(err) => {
                            w.set_phase(3);
                            w.set_result_kind(3);
                            w.set_result_message(err.to_string().into());
                        }
                    }
                });
            });
        });
    }

    let run_res = popup.run();
    drop(spin_timer);
    if let Err(err) = run_res {
        attach_parent_console_if_present();
        eprintln!("Error event loop popup MeltZip: {err}");
        return PopupExit::Failed;
    }
    if switch_to_full.load(Ordering::Acquire) {
        PopupExit::OpenFull
    } else {
        PopupExit::Done
    }
}

fn popup_trigger_check(
    popup: &ExtractPopup,
    state: &Arc<AppState>,
    archive: &Path,
    output_dir: &Arc<Mutex<PathBuf>>,
) {
    let out = output_dir.lock().unwrap().clone();
    let password = {
        let pw = popup.get_password().to_string();
        if pw.is_empty() { None } else { Some(pw) }
    };
    let seq = state.check_seq.fetch_add(1, Ordering::AcqRel) + 1;
    popup.set_phase(0);
    popup.set_status_note("".into());
    popup.set_can_start(false);

    let weak = popup.as_weak();
    let st = Arc::clone(state);
    let arch = archive.to_path_buf();
    let out_ref = Arc::clone(output_dir);
    std::thread::spawn(move || {
        let opts = CheckOptions {
            password,
            ..CheckOptions::default()
        };
        let res = check_archive(&arch, &out, &opts);
        let _ = weak.upgrade_in_event_loop(move |w| {
            if st.check_seq.load(Ordering::Acquire) != seq || w.get_phase() == 2 {
                return;
            }
            w.set_phase(1);
            match res {
                Ok(report) => {
                    st.original_archive_size
                        .store(report.archive_size, Ordering::Release);
                    let mut meta = format!(
                        "{} • {}",
                        report.format.short_name(),
                        format_bytes(report.archive_size)
                    );
                    if report.file_count > 0 && !report.has_pending_journal {
                        meta.push_str(&format!(" • {} file", report.file_count));
                    }
                    if let Some(extra) = report.estimated_extra_bytes_needed {
                        meta.push_str(&format!(" • ekstra ~{}", format_bytes(extra)));
                    }
                    w.set_archive_meta(meta.into());

                    let mut can_resume = true;
                    if let Some(pending) = &report.pending_resume {
                        can_resume = pending.can_resume;
                        w.set_has_pending_journal(true);
                        *out_ref.lock().unwrap() = pending.output_dir.clone();
                        w.set_target_display(
                            pending.output_dir.to_string_lossy().as_ref().into(),
                        );
                        let msg = if pending.can_resume {
                            format!(
                                "Tertunda: {} file selesai, sisa {}.",
                                pending.completed_files,
                                format_bytes(pending.remaining_bytes)
                            )
                        } else {
                            "Ekstraksi tertunda ini tidak dapat dilanjutkan.".to_string()
                        };
                        w.set_status_note(msg.into());
                    } else {
                        w.set_has_pending_journal(false);
                        if report.fits == Some(false) {
                            w.set_status_note(
                                format!(
                                    "Ruang disk tidak cukup (butuh ~{}, tersedia {}).",
                                    report
                                        .estimated_extra_bytes_needed
                                        .map(format_bytes)
                                        .unwrap_or_else(|| "?".into()),
                                    format_bytes(report.output_volume.available_bytes),
                                )
                                .into(),
                            );
                        } else {
                            w.set_status_note("".into());
                        }
                    }

                    let enough = report.has_pending_journal || report.fits != Some(false);
                    w.set_can_start(can_resume && enough);
                }
                Err(MeltzipError::PasswordRequired(_)) => {
                    w.set_has_pending_journal(false);
                    w.set_show_password(true);
                    w.set_status_note("Arsip terkunci password.".into());
                    w.set_can_start(false);
                }
                Err(err) => {
                    w.set_has_pending_journal(false);
                    w.set_status_note(err.to_string().into());
                    w.set_can_start(false);
                }
            }
        });
    });
}

// ============================================================================
// Full Window Mode (Start Menu or "Opsi →")
// ============================================================================

fn run_full_window(initial_archive: Option<PathBuf>, initial_mode: TargetMode) -> ExitCode {
    let ui = match MainWindow::new() {
        Ok(w) => w,
        Err(err) => {
            attach_parent_console_if_present();
            eprintln!("Gagal membuat jendela meltzip-gui: {err}");
            return ExitCode::FAILURE;
        }
    };

    let state = Arc::new(AppState::new());
    ui.set_menu_installed(context_menu::is_installed());

    let saved = UserSettings::load();
    ui.set_opt_fast(saved.fast);
    ui.set_opt_verify(saved.verify);
    ui.set_opt_skip_damaged(saved.skip_damaged);
    ui.set_opt_preserve_mtime(saved.preserve_mtime);
    ui.set_opt_auto_close(saved.auto_close_popup);
    ui.set_opt_overwrite_index(saved.overwrite_index);
    ui.set_opt_threads_index(saved.threads_index);

    // Apply Windows 11 rounded corners + spin animation
    let frame_applied = Arc::new(AtomicBool::new(false));
    let spin_timer = Timer::default();
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        let applied = Arc::clone(&frame_applied);
        let angle = Rc::new(std::cell::Cell::new(0.0f32));
        spin_timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            let Some(w) = weak.upgrade() else { return };
            if !applied.load(Ordering::Acquire) && w.window().has_winit_window() {
                applied.store(true, Ordering::Release);
                apply_win11_rounded_frame(w.window());
            }
            if w.get_is_checking() || w.get_is_running() {
                let next = (angle.get() + 9.0) % 360.0;
                angle.set(next);
                w.set_spin_angle(next);
            }
            if w.get_is_running()
                && let Some(t0) = *st.started_at.lock().unwrap()
            {
                w.set_elapsed_text(format_duration(t0.elapsed()).into());
            }
        });
    }

    // Frameless drag / minimize / close
    {
        let weak = ui.as_weak();
        ui.on_drag_window(move || {
            if let Some(w) = weak.upgrade() {
                w.window().with_winit_window(|win| {
                    let _ = win.drag_window();
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_minimize_window(move || {
            if let Some(w) = weak.upgrade() {
                w.window().with_winit_window(|win| {
                    win.set_minimized(true);
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_close_window(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_is_running() {
                if !w.get_is_cancelling() {
                    st.cancel_flag.store(true, Ordering::Release);
                    w.set_is_cancelling(true);
                    w.set_progress_title("Membatalkan…".into());
                }
            } else {
                let _ = w.hide();
            }
        });
    }

    // Intercept OS close (Alt+F4) while extracting
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.window().on_close_requested(move || {
            let Some(w) = weak.upgrade() else {
                return CloseRequestResponse::HideWindow;
            };
            if w.get_is_running() && !w.get_is_cancelling() {
                st.cancel_flag.store(true, Ordering::Release);
                w.set_is_cancelling(true);
                w.set_progress_title("Membatalkan…".into());
                CloseRequestResponse::KeepWindowShown
            } else if w.get_is_running() {
                CloseRequestResponse::KeepWindowShown
            } else {
                CloseRequestResponse::HideWindow
            }
        });
    }

    // Save preferences on change
    {
        let weak = ui.as_weak();
        ui.on_options_changed(move || {
            let Some(w) = weak.upgrade() else { return };
            current_settings(&w).save();
        });
    }

    // Native drag-and-drop
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.window().on_winit_window_event(move |_win, event| match event {
            WindowEvent::HoveredFile(_) => {
                if let Some(w) = weak.upgrade()
                    && !w.get_is_running()
                {
                    w.set_is_drag_hover(true);
                }
                EventResult::Propagate
            }
            WindowEvent::HoveredFileCancelled => {
                if let Some(w) = weak.upgrade() {
                    w.set_is_drag_hover(false);
                }
                EventResult::Propagate
            }
            WindowEvent::DroppedFile(path) => {
                let dropped = path.clone();
                if let Some(w) = weak.upgrade() {
                    w.set_is_drag_hover(false);
                    if !w.get_is_running() && dropped.is_file() {
                        select_archive(&w, &st, &dropped, TargetMode::ToFolder);
                    }
                }
                EventResult::PreventDefault
            }
            _ => EventResult::Propagate,
        });
    }

    // Context menu toggle
    {
        let weak = ui.as_weak();
        ui.on_toggle_context_menu(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_menu_installed() {
                match context_menu::uninstall() {
                    Ok(count) => {
                        w.set_menu_installed(false);
                        w.set_menu_note_is_error(false);
                        w.set_menu_note(
                            format!("Menu klik kanan klasik dihapus ({count} ekstensi).").into(),
                        );
                    }
                    Err(err) => {
                        w.set_menu_note_is_error(true);
                        w.set_menu_note(err.into());
                    }
                }
            } else {
                match std::env::current_exe() {
                    Ok(exe) => match context_menu::install(&exe) {
                        Ok(count) => {
                            w.set_menu_installed(true);
                            w.set_menu_note_is_error(false);
                            w.set_menu_note(
                                format!(
                                    "Menu klik kanan klasik dipasang ({count} ekstensi, Show more options di Windows 11)."
                                )
                                .into(),
                            );
                        }
                        Err(err) => {
                            w.set_menu_note_is_error(true);
                            w.set_menu_note(err.into());
                        }
                    },
                    Err(err) => {
                        w.set_menu_note_is_error(true);
                        w.set_menu_note(format!("Gagal membaca path exe: {err}").into());
                    }
                }
            }
        });
    }

    // Pick archive / clear archive
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_pick_archive(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_is_running() || w.get_dialog_open() {
                return;
            }
            let start_dir = parent_dir_of(&w.get_archive_path());
            w.set_dialog_open(true);
            let weak_cb = w.as_weak();
            let st_cb = Arc::clone(&st);

            std::thread::spawn(move || {
                let mut dlg = rfd::FileDialog::new()
                    .set_title("Pilih file arsip")
                    .add_filter("Arsip yang didukung", context_menu::EXTENSIONS)
                    .add_filter("Semua file", &["*"]);
                if let Some(dir) = start_dir {
                    dlg = dlg.set_directory(dir);
                }
                let picked = dlg.pick_file();

                let _ = weak_cb.upgrade_in_event_loop(move |w| {
                    w.set_dialog_open(false);
                    if let Some(path) = picked {
                        select_archive(&w, &st_cb, &path, TargetMode::ToFolder);
                    }
                });
            });
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_clear_archive(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_is_running() {
                return;
            }
            st.check_seq.fetch_add(1, Ordering::AcqRel);
            w.set_archive_path("".into());
            w.set_archive_name("".into());
            w.set_output_dir("".into());
            w.set_is_checking(false);
            w.set_has_report(false);
            w.set_check_error("".into());
            w.set_has_pending_journal(false);
            w.set_show_password_row(false);
            w.set_password("".into());
            w.set_can_extract(false);
            clear_result(&w);
            clear_entries(&w, &st);
        });
    }

    // Pick output dir
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_pick_output_dir(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_is_running() || w.get_dialog_open() || w.get_has_pending_journal() {
                return;
            }
            let current = PathBuf::from(w.get_output_dir().as_str());
            let start_dir = if current.is_dir() {
                Some(current)
            } else {
                parent_dir_of(&w.get_archive_path())
            };
            w.set_dialog_open(true);
            let weak_cb = w.as_weak();
            let st_cb = Arc::clone(&st);

            std::thread::spawn(move || {
                let mut dlg = rfd::FileDialog::new().set_title("Pilih folder tujuan ekstraksi");
                if let Some(dir) = start_dir {
                    dlg = dlg.set_directory(dir);
                }
                let picked = dlg.pick_folder();

                let _ = weak_cb.upgrade_in_event_loop(move |w| {
                    w.set_dialog_open(false);
                    if let Some(dir) = picked {
                        w.set_output_dir(dir.to_string_lossy().as_ref().into());
                        if !w.get_archive_path().is_empty() {
                            trigger_check(&w, &st_cb, false);
                        }
                    }
                });
            });
        });
    }

    // Quick destination buttons
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_set_output_here(move || {
            let Some(w) = weak.upgrade() else { return };
            let archive = PathBuf::from(w.get_archive_path().as_str());
            if archive.as_os_str().is_empty() {
                return;
            }
            let out = default_output_dir(&archive, TargetMode::Here);
            w.set_output_dir(out.to_string_lossy().as_ref().into());
            trigger_check(&w, &st, false);
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_set_output_to_folder(move || {
            let Some(w) = weak.upgrade() else { return };
            let archive = PathBuf::from(w.get_archive_path().as_str());
            if archive.as_os_str().is_empty() {
                return;
            }
            let out = default_output_dir(&archive, TargetMode::ToFolder);
            w.set_output_dir(out.to_string_lossy().as_ref().into());
            trigger_check(&w, &st, false);
        });
    }

    // Password, entry preview & search filter
    {
        let weak = ui.as_weak();
        ui.on_toggle_password_row(move || {
            if let Some(w) = weak.upgrade() {
                let next = !w.get_show_password_row();
                w.set_show_password_row(next);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_toggle_entries(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_show_entries() {
                w.set_show_entries(false);
                return;
            }
            w.set_show_entries(true);
            if !st.all_entries.lock().unwrap().is_empty() && w.get_list_error().is_empty() {
                return;
            }
            trigger_list(&w, &st);
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_filter_entries(move || {
            let Some(w) = weak.upgrade() else { return };
            let filter = w.get_list_filter().to_string();
            let guard = st.all_entries.lock().unwrap();
            let (summary, model) = build_filtered_rows(&guard, &filter);
            w.set_list_summary(summary.into());
            w.set_entry_rows(model);
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_recheck(move || {
            if let Some(w) = weak.upgrade() {
                clear_result(&w);
                clear_entries(&w, &st);
                trigger_check(&w, &st, false);
            }
        });
    }

    // Open folder & extract/cancel
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_open_output_folder(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = st
                .last_extracted_dir
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| PathBuf::from(w.get_output_dir().as_str()));
            open_folder_in_explorer(&target);
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&state);
        ui.on_extract_or_cancel(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_is_running() {
                if !w.get_is_cancelling() {
                    st.cancel_flag.store(true, Ordering::Release);
                    w.set_is_cancelling(true);
                    w.set_progress_title("Membatalkan…".into());
                }
                return;
            }
            start_extraction(&w, &st);
        });
    }

    if let Some(archive) = initial_archive {
        select_archive(&ui, &state, &archive, initial_mode);
    }

    let run_res = ui.run();
    drop(spin_timer);
    if let Err(err) = run_res {
        attach_parent_console_if_present();
        eprintln!("Error event loop GUI: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn current_settings(w: &MainWindow) -> UserSettings {
    UserSettings {
        fast: w.get_opt_fast(),
        verify: w.get_opt_verify(),
        skip_damaged: w.get_opt_skip_damaged(),
        preserve_mtime: w.get_opt_preserve_mtime(),
        overwrite_index: w.get_opt_overwrite_index(),
        threads_index: w.get_opt_threads_index(),
        auto_close_popup: w.get_opt_auto_close(),
    }
}

fn parent_dir_of(path_str: &SharedString) -> Option<PathBuf> {
    if path_str.is_empty() {
        return None;
    }
    Path::new(path_str.as_str())
        .parent()
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf)
}

fn clear_result(w: &MainWindow) {
    w.set_show_progress(false);
    w.set_result_kind(0);
    w.set_result_message("".into());
    w.set_can_open_folder(false);
}

fn clear_entries(w: &MainWindow, state: &Arc<AppState>) {
    state.list_seq.fetch_add(1, Ordering::AcqRel);
    state.all_entries.lock().unwrap().clear();
    w.set_show_entries(false);
    w.set_is_listing(false);
    w.set_list_error("".into());
    w.set_list_summary("".into());
    w.set_list_filter("".into());
    w.set_entry_rows(ModelRc::new(VecModel::<ArchiveEntryRow>::default()));
}

fn select_archive(w: &MainWindow, state: &Arc<AppState>, path: &Path, mode: TargetMode) {
    let out = default_output_dir(path, mode);
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    w.set_archive_path(path.to_string_lossy().as_ref().into());
    w.set_archive_name(fname.into());
    w.set_output_dir(out.to_string_lossy().as_ref().into());
    clear_result(w);
    clear_entries(w, state);
    trigger_check(w, state, false);
}

fn trigger_list(w: &MainWindow, state: &Arc<AppState>) {
    let archive_str = w.get_archive_path().to_string();
    if archive_str.is_empty() {
        return;
    }
    let archive = PathBuf::from(archive_str);
    let password = {
        let pw = w.get_password().to_string();
        if pw.is_empty() { None } else { Some(pw) }
    };
    let seq = state.list_seq.fetch_add(1, Ordering::AcqRel) + 1;
    w.set_is_listing(true);
    w.set_list_error("".into());
    w.set_list_summary("".into());

    let weak = w.as_weak();
    let st = Arc::clone(state);
    std::thread::spawn(move || {
        let res = list_archive(&archive, &password);
        let _ = weak.upgrade_in_event_loop(move |w| {
            if st.list_seq.load(Ordering::Acquire) != seq || !w.get_show_entries() {
                return;
            }
            w.set_is_listing(false);
            match res {
                Ok(entries) => {
                    let filter = w.get_list_filter().to_string();
                    let (summary, model) = build_filtered_rows(&entries, &filter);
                    *st.all_entries.lock().unwrap() = entries;
                    w.set_list_summary(summary.into());
                    w.set_entry_rows(model);
                }
                Err(err) => {
                    if matches!(err, MeltzipError::PasswordRequired(_)) {
                        w.set_show_password_row(true);
                        w.set_list_error("Password dibutuhkan untuk melihat isi arsip.".into());
                    } else {
                        w.set_list_error(err.to_string().into());
                    }
                }
            }
        });
    });
}

fn trigger_check(w: &MainWindow, state: &Arc<AppState>, preserve_result: bool) {
    let archive_str = w.get_archive_path().to_string();
    if archive_str.is_empty() {
        return;
    }
    let archive = PathBuf::from(&archive_str);
    let output_dir_str = w.get_output_dir().to_string();
    let output_dir = if output_dir_str.is_empty() {
        let out = default_output_dir(&archive, TargetMode::ToFolder);
        w.set_output_dir(out.to_string_lossy().as_ref().into());
        out
    } else {
        PathBuf::from(&output_dir_str)
    };
    let password = {
        let pw = w.get_password().to_string();
        if pw.is_empty() { None } else { Some(pw) }
    };

    let seq = state.check_seq.fetch_add(1, Ordering::AcqRel) + 1;
    w.set_is_checking(true);
    w.set_check_error("".into());
    w.set_can_extract(false);

    let weak = w.as_weak();
    let st = Arc::clone(state);
    std::thread::spawn(move || {
        let opts = CheckOptions {
            password,
            ..CheckOptions::default()
        };
        let res = check_archive(&archive, &output_dir, &opts);
        let _ = weak.upgrade_in_event_loop(move |w| {
            if st.check_seq.load(Ordering::Acquire) != seq || w.get_is_running() {
                return;
            }
            w.set_is_checking(false);
            if !preserve_result {
                w.set_result_kind(0);
                w.set_result_message("".into());
            }
            match res {
                Ok(report) => apply_report(&w, &st, &report),
                Err(err) => {
                    w.set_has_report(false);
                    w.set_has_pending_journal(false);
                    w.set_can_extract(false);
                    if matches!(err, MeltzipError::PasswordRequired(_)) {
                        w.set_show_password_row(true);
                        w.set_check_error("Arsip terkunci password. Masukkan sandi di atas.".into());
                    } else {
                        w.set_check_error(err.to_string().into());
                    }
                }
            }
        });
    });
}

fn apply_report(w: &MainWindow, state: &Arc<AppState>, report: &ArchiveReport) {
    state
        .original_archive_size
        .store(report.archive_size, Ordering::Release);

    let mut fmt_label = report.format.short_name().to_string();
    if report.is_solid {
        fmt_label.push_str(" solid");
    }
    if report.volumes.len() > 1 {
        fmt_label.push_str(&format!(" • {} bagian", report.volumes.len()));
    }

    let entries_label = if report.has_pending_journal {
        format!("{} selesai", report.entry_count)
    } else if report.format.is_tar_family()
        && report.entry_count == 0
        && report.total_uncompressed_size.is_none()
    {
        "Stream".to_string()
    } else if report.dir_count > 0 {
        format!("{} file, {} folder", report.file_count, report.dir_count)
    } else {
        format!("{} file", report.file_count)
    };

    let uncompressed_label = report
        .total_uncompressed_size
        .map(format_bytes)
        .unwrap_or_else(|| "—".to_string());
    let free_label = format_bytes(report.output_volume.available_bytes);
    let extra_label = report
        .estimated_extra_bytes_needed
        .map(|b| format!("~{}", format_bytes(b)))
        .unwrap_or_else(|| "—".to_string());
    let normal_label = report
        .total_uncompressed_size
        .map(|b| format!("~{}", format_bytes(b)))
        .unwrap_or_else(|| "—".to_string());

    let (fits_state, fits_label) = match report.fits {
        Some(true) => (1, "aman"),
        Some(false) => (2, "penuh"),
        None => (0, "Perkiraan"),
    };

    let mut can_resume = true;
    if let Some(pending) = &report.pending_resume {
        can_resume = pending.can_resume;
        w.set_has_pending_journal(true);
        w.set_output_dir(pending.output_dir.to_string_lossy().as_ref().into());
        let summary = if pending.can_resume {
            format!(
                "Ekstraksi tertunda: {} file selesai, sisa {} dari {}.",
                pending.completed_files,
                format_bytes(pending.remaining_bytes),
                format_bytes(pending.original_total_bytes),
            )
        } else {
            "Ekstraksi tertunda ini tidak dapat dilanjutkan.".to_string()
        };
        w.set_pending_summary(summary.into());
    } else {
        w.set_has_pending_journal(false);
        w.set_pending_summary("".into());
    }

    let solid_info = if !report.solid_blocks.is_empty() {
        format!(
            "Arsip 7z solid besar ({} blok) — ruang dibebaskan bertahap saat ekstraksi.",
            report.solid_blocks.len()
        )
    } else {
        String::new()
    };

    w.set_report_format(fmt_label.into());
    w.set_report_entries(entries_label.into());
    w.set_report_archive_size(format_bytes(report.archive_size).into());
    w.set_report_uncompressed(uncompressed_label.into());
    w.set_report_free_space(free_label.into());
    w.set_report_extra_needed(extra_label.into());
    w.set_report_normal_needed(normal_label.into());
    w.set_report_fits_state(fits_state);
    w.set_report_fits_label(fits_label.into());
    w.set_report_solid_info(solid_info.into());
    w.set_report_warnings(report.warnings.join("\n").into());
    w.set_has_report(true);

    let enough_space = report.has_pending_journal || report.fits != Some(false);
    let can_go = can_resume && enough_space && !w.get_output_dir().is_empty();
    w.set_can_extract(can_go);
}

fn start_extraction(w: &MainWindow, state: &Arc<AppState>) {
    let archive_str = w.get_archive_path().to_string();
    let output_str = w.get_output_dir().to_string();
    if archive_str.is_empty() || output_str.is_empty() {
        return;
    }

    let archive = PathBuf::from(archive_str);
    let output_dir = PathBuf::from(output_str);
    let password = {
        let pw = w.get_password().to_string();
        if pw.is_empty() { None } else { Some(pw) }
    };
    let settings = current_settings(w);
    let is_resume = w.get_has_pending_journal();
    let original_size = state.original_archive_size.load(Ordering::Acquire);

    state.cancel_flag.store(false, Ordering::Release);
    let started_at = Instant::now();
    *state.started_at.lock().unwrap() = Some(started_at);
    *state.last_extracted_dir.lock().unwrap() = Some(output_dir.clone());

    w.set_is_running(true);
    w.set_is_cancelling(false);
    w.set_can_extract(false);
    w.set_can_open_folder(false);
    w.set_show_progress(true);
    w.set_show_entries(false);
    w.set_result_kind(0);
    w.set_result_message("".into());
    w.set_progress_title(if is_resume { "Melanjutkan" } else { "Mengekstrak" }.into());
    w.set_percent_num("0".into());
    w.set_eta_label("menghitung…".into());
    w.set_elapsed_text("0.0s".into());
    w.set_progress_fraction(0.0);
    w.set_progress_current_file("".into());
    w.set_progress_speed_text("".into());
    w.set_archive_shrink_text(
        if original_size > 0 {
            format!("sisa arsip {}", format_bytes(original_size))
        } else {
            String::new()
        }
        .into(),
    );

    let tracker = Arc::new(Mutex::new(ProgressTracker::new(
        started_at,
        is_resume,
        original_size,
    )));
    let weak_prog = w.as_weak();
    let tracker_cb = Arc::clone(&tracker);
    let mut opts = build_extract_options(
        &output_dir,
        password,
        &settings,
        Arc::clone(&state.cancel_flag),
    );
    opts.on_progress = Some(Arc::new(move |ev: &ProgressEvent| {
        let mut t = tracker_cb.lock().unwrap();
        let force = t.apply_event(ev);
        let now = Instant::now();
        if force || now.duration_since(t.last_emit) >= Duration::from_millis(50) {
            t.last_emit = now;
            let snap = t.snapshot();
            let _ = weak_prog.upgrade_in_event_loop(move |w| {
                if !w.get_is_running() {
                    return;
                }
                if !w.get_is_cancelling() {
                    w.set_progress_title(snap.title.into());
                }
                w.set_percent_num(snap.percent_num.into());
                w.set_progress_fraction(snap.fraction);
                w.set_eta_label(snap.eta_label.into());
                w.set_progress_current_file(snap.current_file.into());
                w.set_progress_speed_text(snap.speed_text.into());
                w.set_archive_shrink_text(snap.shrink_text.into());
            });
        }
    }));

    let weak_done = w.as_weak();
    let st = Arc::clone(state);
    std::thread::spawn(move || {
        let res = extract_archive(&archive, &opts);
        let elapsed = started_at.elapsed();
        *st.started_at.lock().unwrap() = None;

        let _ = weak_done.upgrade_in_event_loop(move |w| {
            w.set_is_running(false);
            w.set_is_cancelling(false);
            w.set_elapsed_text(format_duration(elapsed).into());

            match res {
                Ok(outcome) => {
                    let (kind, msg) = format_outcome_message(&outcome, elapsed);
                    w.set_percent_num("100".into());
                    w.set_progress_fraction(1.0);
                    w.set_eta_label(format!("Selesai • {}", format_duration(elapsed)).into());
                    w.set_progress_current_file("File arsip asli sudah dihapus.".into());
                    w.set_archive_shrink_text("sisa arsip 0 B".into());
                    w.set_has_pending_journal(false);
                    w.set_can_extract(false);
                    w.set_can_open_folder(true);
                    w.set_result_kind(kind);
                    w.set_result_message(msg.into());
                }
                Err(MeltzipError::Interrupted(_)) => {
                    w.set_eta_label("Tersimpan".into());
                    w.set_result_kind(2);
                    w.set_result_message(
                        "Dibatalkan dengan aman. Progres tersimpan — klik 'Lanjutkan' kapan saja."
                            .into(),
                    );
                    w.set_can_open_folder(true);
                    trigger_check(&w, &st, true);
                }
                Err(MeltzipError::PasswordRequired(_)) => {
                    w.set_show_password_row(true);
                    w.set_result_kind(3);
                    w.set_result_message("Password salah atau dibutuhkan.".into());
                    w.set_can_extract(true);
                }
                Err(err) => {
                    w.set_eta_label("Gagal".into());
                    w.set_result_kind(3);
                    w.set_result_message(err.to_string().into());
                    trigger_check(&w, &st, true);
                }
            }
        });
    });
}

fn default_output_dir(archive: &Path, mode: TargetMode) -> PathBuf {
    let parent = archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match mode {
        TargetMode::Here => parent.to_path_buf(),
        TargetMode::ToFolder | TargetMode::Auto => {
            let stem = clean_archive_stem(archive);
            let candidate = parent.join(&stem);
            if candidate == archive {
                parent.join(format!("{stem}_extracted"))
            } else {
                candidate
            }
        }
    }
}

/// Strip compound archive & split-volume suffixes while preserving original stem casing.
fn clean_archive_stem(path: &Path) -> String {
    let Some(raw) = path.file_name().and_then(|n| n.to_str()) else {
        return "extracted".to_string();
    };
    let mut s = raw;

    if let Some((head, ext)) = s.rsplit_once('.')
        && ext.len() == 3
        && ext.bytes().all(|b| b.is_ascii_digit())
    {
        s = head;
    }

    let lower = s.to_ascii_lowercase();
    let compound_or_single = [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst",
        ".tar", ".zip", ".7z", ".rar", ".gz", ".bz2", ".xz", ".zst",
    ];
    let mut was_rar = false;
    let mut stripped = false;
    for suffix in compound_or_single {
        if lower.ends_with(suffix) {
            was_rar = suffix == ".rar";
            s = &s[..s.len() - suffix.len()];
            stripped = true;
            break;
        }
    }

    if !stripped
        && let Some((head, ext)) = s.rsplit_once('.')
        && ext.len() == 3
        && ext.as_bytes()[0].eq_ignore_ascii_case(&b'r')
        && ext.as_bytes()[1..].iter().all(u8::is_ascii_digit)
    {
        s = head;
        was_rar = true;
    }

    if was_rar
        && let Some((head, tail)) = s.rsplit_once('.')
        && tail.len() > 4
        && tail[..4].eq_ignore_ascii_case("part")
        && tail[4..].bytes().all(|b| b.is_ascii_digit())
    {
        s = head;
    }

    let trimmed = s.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        "extracted".to_string()
    } else {
        trimmed.to_string()
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let total = d.as_secs();
        let h = total / 3600;
        let m = (total % 3600) / 60;
        let s = total % 60;
        if h > 0 {
            format!("{h}j {m:02}m {s:02}d")
        } else {
            format!("{m}m {s:02}d")
        }
    }
}

fn format_eta(secs: f64) -> String {
    let s = secs.ceil().max(1.0) as u64;
    if s < 60 {
        format!("{s} dtk")
    } else if s < 3600 {
        format!("{}m {:02}d", s / 60, s % 60)
    } else {
        format!("{}j {:02}m", s / 3600, (s % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_stem_handles_compound_and_split_archives() {
        assert_eq!(clean_archive_stem(Path::new("My Photos.ZIP")), "My Photos");
        assert_eq!(clean_archive_stem(Path::new("backup.tar.gz")), "backup");
        assert_eq!(clean_archive_stem(Path::new("data.tar.zst.001")), "data");
        assert_eq!(clean_archive_stem(Path::new("split.7z.001")), "split");
        assert_eq!(clean_archive_stem(Path::new("Movie.part01.rar")), "Movie");
        assert_eq!(clean_archive_stem(Path::new("Movie.PART2.RAR")), "Movie");
        assert_eq!(clean_archive_stem(Path::new("legacy.r00")), "legacy");
        assert_eq!(clean_archive_stem(Path::new("archive.tbz2")), "archive");
        assert_eq!(clean_archive_stem(Path::new(".zip")), "extracted");
    }

    #[test]
    fn output_dir_avoids_colliding_with_extensionless_file() {
        let out = default_output_dir(Path::new(r"C:\tmp\noext"), TargetMode::ToFolder);
        assert_eq!(out, PathBuf::from(r"C:\tmp\noext_extracted"));
    }

    #[test]
    fn parses_launch_arguments() {
        assert_eq!(
            parse_args(["meltzip-gui.exe".into(), "--install-menu".into()]),
            LaunchAction::InstallMenu
        );
        assert_eq!(
            parse_args(["meltzip-gui.exe".into(), "--uninstall-menu".into()]),
            LaunchAction::UninstallMenu
        );
        assert_eq!(
            parse_args([
                "meltzip-gui.exe".into(),
                r"C:\a\test.zip".into(),
                "--here".into(),
            ]),
            LaunchAction::Open {
                archive: Some(PathBuf::from(r"C:\a\test.zip")),
                mode: TargetMode::Here,
            }
        );
    }

    #[test]
    fn eta_formats_human_readably() {
        assert_eq!(format_eta(0.4), "1 dtk");
        assert_eq!(format_eta(6.2), "7 dtk");
        assert_eq!(format_eta(75.0), "1m 15d");
        assert_eq!(format_eta(3720.0), "1j 02m");
    }
}
