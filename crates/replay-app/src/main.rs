#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod i18n;
mod overlay;
mod platform;
mod ui;
mod ui_widgets;
mod updater;
mod wgl_interop;

use std::backtrace::Backtrace;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Local;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_ALWAYS,
};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT,
    SetConsoleCtrlHandler,
};
use windows::Win32::System::Diagnostics::Debug::{
    EXCEPTION_POINTERS, SetUnhandledExceptionFilter,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::{BOOL, HSTRING, PCWSTR};

use replay_core::{
    AppConfig, AudioModeConfig, CaptureSource, OutputResolution, RateControlMode, ScaleMode,
};

use crate::engine::{ReplayEngine, SaveSoundSettings};
use crate::platform::apply_autostart;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            BOOL(1)
        }
        _ => BOOL(0),
    }
}

struct CliArgs {
    autostart_launch: bool,
    relaunch_after_update: bool,
    test_save_after: Option<Duration>,
    test_preview_path: Option<PathBuf>,
    test_compress_path: Option<PathBuf>,
    test_svtav1_path: Option<PathBuf>,
    test_double_save: bool,
    test_simulate_reinit_secs: Option<f64>,
    buffer_secs_override: Option<u32>,
    capture_window_override: Option<String>,
    resolution_override: Option<OutputResolution>,
    scale_mode_override: Option<ScaleMode>,
    audio_mode_override: Option<AudioModeConfig>,
    audio_pid_override: Option<u32>,
    audio_bitrate_override: Option<u32>,
    output_device_override: Option<String>,
    mic_device_override: Option<String>,
    extra_apps_override: Vec<String>,
    rate_control_override: Option<RateControlMode>,
    qp_override: Option<u32>,
    mic_override: Option<bool>,
    mic_separate_override: Option<bool>,
}

impl CliArgs {
    fn parse() -> Result<Self> {
        let mut args = std::env::args().skip(1);
        let mut autostart_launch = false;
        let mut relaunch_after_update = false;
        let mut test_save_after: Option<Duration> = None;
        let mut test_preview_path: Option<PathBuf> = None;
        let mut test_compress_path: Option<PathBuf> = None;
        let mut test_svtav1_path: Option<PathBuf> = None;
        let mut test_double_save = false;
        let mut test_simulate_reinit_secs: Option<f64> = None;
        let mut buffer_secs_override: Option<u32> = None;
        let mut capture_window_override: Option<String> = None;
        let mut resolution_override: Option<OutputResolution> = None;
        let mut scale_mode_override: Option<ScaleMode> = None;
        let mut audio_mode_override: Option<AudioModeConfig> = None;
        let mut audio_pid_override: Option<u32> = None;
        let mut audio_bitrate_override: Option<u32> = None;
        let mut output_device_override: Option<String> = None;
        let mut mic_device_override: Option<String> = None;
        let mut extra_apps_override: Vec<String> = Vec::new();
        let mut rate_control_override: Option<RateControlMode> = None;
        let mut qp_override: Option<u32> = None;
        let mut mic_override: Option<bool> = None;
        let mut mic_separate_override: Option<bool> = None;

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--autostart" => {
                    autostart_launch = true;
                }
                "--relaunch" => {
                    relaunch_after_update = true;
                }
                "--test-save-after" => {
                    let val = args
                        .next()
                        .context("--test-save-after requires a number of seconds")?;
                    let secs: f64 = val.parse().with_context(|| {
                        format!("Invalid seconds value for --test-save-after: {val}")
                    })?;
                    if secs <= 0.0 || !secs.is_finite() {
                        bail!("--test-save-after must be a positive number");
                    }
                    test_save_after = Some(Duration::from_secs_f64(secs));
                }
                "--test-preview" => {
                    let val = args
                        .next()
                        .context("--test-preview requires a path to an .mp4 clip")?;
                    test_preview_path = Some(PathBuf::from(val));
                }
                "--test-compress" => {
                    let val = args
                        .next()
                        .context("--test-compress requires a path to an .mp4 clip")?;
                    test_compress_path = Some(PathBuf::from(val));
                }
                "--test-svtav1" => {
                    let val = args
                        .next()
                        .context("--test-svtav1 requires a path to an .mp4 clip")?;
                    test_svtav1_path = Some(PathBuf::from(val));
                }
                "--buffer-secs" => {
                    let val = args
                        .next()
                        .context("--buffer-secs requires a number of seconds")?;
                    let secs: u32 = val
                        .parse()
                        .with_context(|| format!("Invalid seconds value for --buffer-secs: {val}"))?;
                    if secs == 0 {
                        bail!("--buffer-secs must be at least 1");
                    }
                    buffer_secs_override = Some(secs);
                }
                "--capture-window" => {
                    let query = args
                        .next()
                        .context("--capture-window requires a window title or exe query")?;
                    capture_window_override = Some(query);
                }
                "--resolution" => {
                    let raw = args
                        .next()
                        .context("--resolution requires native, 720p, 1080p, 1440p, 2160p, or WxH")?
                        .to_lowercase();
                    resolution_override = Some(match raw.as_str() {
                        "native" => OutputResolution::Native,
                        "720p" | "1280x720" => OutputResolution::P720,
                        "1080p" | "1920x1080" => OutputResolution::P1080,
                        "1440p" | "2560x1440" => OutputResolution::P1440,
                        "2160p" | "4k" | "3840x2160" => OutputResolution::P2160,
                        other => {
                            let (w_str, h_str) = other.split_once('x').with_context(|| {
                                format!("Invalid --resolution '{other}'; expected e.g. 1280x720 or 1280x960")
                            })?;
                            let w: u32 = w_str.parse().context("Invalid width in --resolution")?;
                            let h: u32 = h_str.parse().context("Invalid height in --resolution")?;
                            OutputResolution::Custom {
                                width: w,
                                height: h,
                            }
                            .sanitized()
                        }
                    });
                }
                "--scale-mode" => {
                    let raw = args
                        .next()
                        .context("--scale-mode requires stretch or fit")?
                        .to_lowercase();
                    scale_mode_override = Some(match raw.as_str() {
                        "stretch" => ScaleMode::Stretch,
                        "fit" => ScaleMode::Fit,
                        other => bail!("Invalid --scale-mode '{other}'; expected stretch or fit"),
                    });
                }
                "--test-double-save" => {
                    test_double_save = true;
                }
                "--test-simulate-reinit" => {
                    let val = args
                        .next()
                        .context("--test-simulate-reinit requires a number of seconds")?;
                    let secs: f64 = val.parse().with_context(|| {
                        format!("Invalid seconds value for --test-simulate-reinit: {val}")
                    })?;
                    if secs <= 0.0 || !secs.is_finite() {
                        bail!("--test-simulate-reinit must be a positive number");
                    }
                    test_simulate_reinit_secs = Some(secs);
                }
                "--audio-mode" => {
                    let mode = args
                        .next()
                        .context("--audio-mode requires one of: system, process, off")?
                        .to_lowercase();
                    audio_mode_override = Some(match mode.as_str() {
                        "system" => AudioModeConfig::SystemLoopback,
                        "process" => AudioModeConfig::ProcessLoopback,
                        "off" => AudioModeConfig::Off,
                        other => {
                            bail!("Invalid --audio-mode '{other}'; expected system, process, or off")
                        }
                    });
                }
                "--audio-pid" => {
                    let val = args
                        .next()
                        .context("--audio-pid requires a numeric process ID")?;
                    let pid: u32 = val
                        .parse()
                        .with_context(|| format!("Invalid PID for --audio-pid: {val}"))?;
                    if pid == 0 {
                        bail!("--audio-pid must be > 0");
                    }
                    audio_pid_override = Some(pid);
                }
                "--audio-bitrate" => {
                    let val = args
                        .next()
                        .context("--audio-bitrate requires kbps (128, 192, 256, or 320)")?;
                    let kbps: u32 = val
                        .parse()
                        .with_context(|| format!("Invalid kbps for --audio-bitrate: {val}"))?;
                    audio_bitrate_override = Some(kbps);
                }
                "--output-device" => {
                    let val = args
                        .next()
                        .context("--output-device requires an endpoint ID or friendly name")?;
                    output_device_override = Some(val);
                }
                "--mic-device" => {
                    let val = args
                        .next()
                        .context("--mic-device requires an endpoint ID or friendly name")?;
                    mic_device_override = Some(val);
                }
                "--extra-app" => {
                    let val = args
                        .next()
                        .context("--extra-app requires an executable name (e.g. Spotify.exe)")?;
                    extra_apps_override.push(val);
                }
                "--rate-control" => {
                    let raw = args
                        .next()
                        .context("--rate-control requires quality, vbr, or cbr")?
                        .to_lowercase();
                    rate_control_override = Some(match raw.as_str() {
                        "quality" | "cqp" => RateControlMode::Quality,
                        "vbr" => RateControlMode::Vbr,
                        "cbr" => RateControlMode::Cbr,
                        other => bail!("Invalid --rate-control '{other}'; expected quality, vbr, or cbr"),
                    });
                }
                "--qp" => {
                    let val = args
                        .next()
                        .context("--qp requires an integer in 16..=35")?;
                    let qp: u32 = val
                        .parse()
                        .with_context(|| format!("Invalid value for --qp: {val}"))?;
                    qp_override = Some(qp);
                }
                "--mic" => mic_override = Some(true),
                "--no-mic" => mic_override = Some(false),
                "--mic-separate" => mic_separate_override = Some(true),
                "--mic-mix" => mic_separate_override = Some(false),
                "-h" | "--help" => {
                    unsafe {
                        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
                    }
                    println!(
                        "rust-replay — ultra-lightweight zero-copy replay recorder\n\n\
                         USAGE:\n  rust-replay.exe [OPTIONS]\n\n\
                         OPTIONS:\n  \
                           --buffer-secs <N>                  Override ring buffer duration (seconds)\n  \
                           --audio-mode <system|process|off>  Override game/system audio capture mode\n  \
                           --audio-pid <PID>                  Pin Process Loopback to a specific PID\n  \
                           --mic / --no-mic                   Enable or disable microphone\n  \
                           --mic-mix / --mic-separate         Mix mic into track 1 or record separate track 2\n  \
                           --test-save-after <N>              Headless auto-save test after N seconds\n  \
                           -h, --help                         Show this help message"
                    );
                    std::process::exit(0);
                }
                other => {
                    bail!("Unknown argument: {other} (use --help for usage)");
                }
            }
        }

        Ok(Self {
            autostart_launch,
            relaunch_after_update,
            test_save_after,
            test_preview_path,
            test_compress_path,
            test_svtav1_path,
            test_double_save,
            test_simulate_reinit_secs,
            buffer_secs_override,
            capture_window_override,
            resolution_override,
            scale_mode_override,
            audio_mode_override,
            audio_pid_override,
            audio_bitrate_override,
            output_device_override,
            mic_device_override,
            extra_apps_override,
            rate_control_override,
            qp_override,
            mic_override,
            mic_separate_override,
        })
    }
}

static CRASH_LOG_PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();
/// Pre-encoded null-terminated UTF-16 paths so `unhandled_seh_filter` can append crash reports
/// with zero heap allocations or Rust std I/O locks.
static CRASH_LOG_WIDE_PATHS: OnceLock<Vec<Vec<u16>>> = OnceLock::new();
static LOGGING_INITIALIZED: AtomicBool = AtomicBool::new(false);

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const MAX_ROTATED_LOG_ARCHIVES: usize = 2; // Active `rust-replay.log` + `.1.log` + `.2.log` = 3 files max

struct RotatingLogFile {
    path: PathBuf,
    file: File,
    written_bytes: u64,
    next_rotate_bytes: u64,
}

impl RotatingLogFile {
    fn open(path: PathBuf) -> Option<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        purge_excess_rotated_logs(&path);
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() >= MAX_LOG_BYTES {
                rotate_log_files(&path, MAX_ROTATED_LOG_ARCHIVES);
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()?;
        let written_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        // If startup rename failed (e.g. file locked by another tool), keep writing to the
        // current file without panicking and defer the next rotation attempt by MAX_LOG_BYTES.
        let next_rotate_bytes = if written_bytes >= MAX_LOG_BYTES {
            written_bytes.saturating_add(MAX_LOG_BYTES)
        } else {
            MAX_LOG_BYTES
        };
        Some(Self {
            path,
            file,
            written_bytes,
            next_rotate_bytes,
        })
    }

    fn write_and_maybe_rotate(&mut self, buf: &[u8], urgent: bool) {
        if self.written_bytes.saturating_add(buf.len() as u64) >= self.next_rotate_bytes
            && self.written_bytes > 0
        {
            let _ = self.file.flush();
            // Replace handle with a temporary dummy or reopen after shifting on Windows:
            // on Windows a file cannot be renamed while an open handle exists, so open the
            // rotated path cleanly after dropping the old File handle via Option swap.
            if let Ok(tmp_null) = OpenOptions::new().write(true).open("NUL") {
                let old_file = std::mem::replace(&mut self.file, tmp_null);
                drop(old_file);
                rotate_log_files(&self.path, MAX_ROTATED_LOG_ARCHIVES);
                if let Ok(fresh) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                {
                    let fresh_len = fresh.metadata().map(|m| m.len()).unwrap_or(0);
                    self.file = fresh;
                    self.written_bytes = fresh_len;
                    self.next_rotate_bytes = fresh_len.saturating_add(MAX_LOG_BYTES);
                } else {
                    // Do not spin retrying rename/open on every subsequent log line.
                    self.next_rotate_bytes = self.written_bytes.saturating_add(MAX_LOG_BYTES);
                }
            } else {
                self.next_rotate_bytes = self.written_bytes.saturating_add(MAX_LOG_BYTES);
            }
        }
        if self.file.write_all(buf).is_ok() {
            self.written_bytes = self.written_bytes.saturating_add(buf.len() as u64);
        }
        if urgent {
            let _ = self.file.flush();
        }
    }

    fn flush(&mut self) {
        let _ = self.file.flush();
    }
}

/// Returns the rotated sibling path for generation `index` (`1` -> `rust-replay.1.log`, `2` -> `rust-replay.2.log`).
fn rotated_log_path(base: &std::path::Path, index: usize) -> PathBuf {
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("rust-replay");
    let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("log");
    base.with_file_name(format!("{stem}.{index}.{ext}"))
}

/// Deletes legacy `rust-replay.old.log` and any numbered archive older than `MAX_ROTATED_LOG_ARCHIVES`
/// (e.g. `.3.log`, `.4.log`, ...) so `%LOCALAPPDATA%\rust-replay\` never grows unbounded.
fn purge_excess_rotated_logs(base: &std::path::Path) {
    let legacy_old = base.with_file_name("rust-replay.old.log");
    if legacy_old.exists() {
        let _ = std::fs::remove_file(&legacy_old);
    }
    let Some(parent) = base.parent() else {
        return;
    };
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("rust-replay");
    let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("log");
    let prefix = format!("{stem}.");
    let suffix = format!(".{ext}");
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if let Some(middle) = name_str
                .strip_prefix(&prefix)
                .and_then(|s| s.strip_suffix(&suffix))
            {
                if let Ok(idx) = middle.parse::<usize>() {
                    if idx == 0 || idx > MAX_ROTATED_LOG_ARCHIVES {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

/// Shifts `rust-replay.1.log -> .2.log` and `rust-replay.log -> .1.log`, removing anything older
/// than `max_archives` (keeping at most `1 + max_archives = 3` files total).
fn rotate_log_files(base: &std::path::Path, max_archives: usize) {
    purge_excess_rotated_logs(base);
    if max_archives == 0 {
        let _ = std::fs::remove_file(base);
        return;
    }
    let oldest = rotated_log_path(base, max_archives);
    if oldest.exists() {
        let _ = std::fs::remove_file(&oldest);
    }
    for idx in (1..max_archives).rev() {
        let src = rotated_log_path(base, idx);
        let dst = rotated_log_path(base, idx + 1);
        if src.exists() {
            let _ = std::fs::remove_file(&dst);
            let _ = std::fs::rename(&src, &dst);
        }
    }
    if base.exists() {
        let first = rotated_log_path(base, 1);
        let _ = std::fs::remove_file(&first);
        let _ = std::fs::rename(base, &first);
    }
}

#[derive(Clone)]
struct DualLogMakeWriter {
    files: Vec<Arc<Mutex<RotatingLogFile>>>,
    also_stdout: bool,
}

struct DualLogWriter {
    files: Vec<Arc<Mutex<RotatingLogFile>>>,
    also_stdout: bool,
}

impl<'a> MakeWriter<'a> for DualLogMakeWriter {
    type Writer = DualLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        DualLogWriter {
            files: self.files.clone(),
            also_stdout: self.also_stdout,
        }
    }
}

impl io::Write for DualLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let is_urgent = buf.windows(5).any(|w| w == b"ERROR")
            || buf.windows(4).any(|w| w == b"WARN")
            || buf.windows(8).any(|w| w == b"WGC step")
            || buf.windows(12).any(|w| w == b"WGC fallback")
            || buf.windows(14).any(|w| w == b"Reinitializing");
        for f in &self.files {
            // Recover from a poisoned mutex so logging never stops even after another thread panics.
            let mut guard = f.lock().unwrap_or_else(|e| e.into_inner());
            guard.write_and_maybe_rotate(buf, is_urgent);
        }
        if self.also_stdout {
            let _ = io::stdout().write_all(buf);
            if is_urgent {
                let _ = io::stdout().flush();
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        for f in &self.files {
            let mut guard = f.lock().unwrap_or_else(|e| e.into_inner());
            guard.flush();
        }
        if self.also_stdout {
            let _ = io::stdout().flush();
        }
        Ok(())
    }
}

fn append_crash_report_to_logs(report: &str) {
    let paths = CRASH_LOG_PATHS
        .get()
        .cloned()
        .unwrap_or_else(candidate_log_paths);
    for path in paths {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(report.as_bytes());
            let _ = f.flush();
            let _ = f.sync_all();
        }
    }
    let _ = io::stderr().write_all(report.as_bytes());
    let _ = io::stderr().flush();
}

/// Fixed-capacity stack buffer for allocation-free formatting inside `unhandled_seh_filter`.
struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackBuf<N> {
    const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> std::fmt::Write for StackBuf<N> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let avail = N.saturating_sub(self.len);
        let n = s.len().min(avail);
        if n > 0 {
            self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
        }
        Ok(())
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn WriteFile(
        h_file: *mut core::ffi::c_void,
        lp_buffer: *const u8,
        n_number_of_bytes_to_write: u32,
        lp_number_of_bytes_written: *mut u32,
        lp_overlapped: *mut core::ffi::c_void,
    ) -> i32;
}

static UNHANDLED_SEH_LOGGED: AtomicBool = AtomicBool::new(false);

/// Allocation-free, lock-free native crash logger installed via `SetUnhandledExceptionFilter`.
/// Intentionally does NOT install a first-chance VEH (`AddVectoredExceptionHandler(1, ...)`) so
/// recoverable `__try/__except` blocks inside `ntdll` / NVIDIA `nvoglv64.dll` / `nvwgf2umx.dll`
/// are never hijacked and can never double-fault into `Unknown Hard Error`.
unsafe extern "system" fn unhandled_seh_filter(exception_info: *const EXCEPTION_POINTERS) -> i32 {
    if UNHANDLED_SEH_LOGGED.swap(true, Ordering::SeqCst) {
        return 0;
    }
    let tid = unsafe { GetCurrentThreadId() };
    let (code, flags, addr) = if !exception_info.is_null() {
        let rec = unsafe { (*exception_info).ExceptionRecord };
        if !rec.is_null() {
            unsafe {
                (
                    (*rec).ExceptionCode.0 as u32,
                    (*rec).ExceptionFlags,
                    (*rec).ExceptionAddress as usize,
                )
            }
        } else {
            (0, 0, 0)
        }
    } else {
        (0, 0, 0)
    };

    let mut msg = StackBuf::<512>::new();
    let _ = writeln!(
        msg,
        "\n========================================================================"
    );
    let _ = writeln!(
        msg,
        "FATAL NATIVE UNHANDLED SEH CRASH (v{})",
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(
        msg,
        "Thread ID: {tid}  ExceptionCode: 0x{code:08X}  Flags: 0x{flags:08X}  Address: 0x{addr:016X}"
    );
    let _ = writeln!(
        msg,
        "========================================================================"
    );

    if let Some(paths) = CRASH_LOG_WIDE_PATHS.get() {
        let bytes = msg.as_bytes();
        for wide in paths {
            unsafe {
                if let Ok(handle) = CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    FILE_APPEND_DATA.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                ) {
                    let mut written = 0u32;
                    let _ = WriteFile(
                        handle.0,
                        bytes.as_ptr(),
                        bytes.len() as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    );
                    let _ = CloseHandle(handle);
                }
            }
        }
    }

    // EXCEPTION_CONTINUE_SEARCH = 0
    0
}

fn install_crash_hooks() {
    std::panic::set_hook(Box::new(|panic_info| {
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        let tid = unsafe { GetCurrentThreadId() };
        let payload = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let location = panic_info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        let bt = Backtrace::force_capture();
        let report = format!(
            "\n========================================================================\n\
             [{ts}] FATAL RUST PANIC (v{})\n\
             Thread: {thread_name} (TID {tid})\n\
             Location: {location}\n\
             Message: {payload}\n\
             Backtrace:\n{bt}\n\
             ========================================================================\n",
            env!("CARGO_PKG_VERSION")
        );
        append_crash_report_to_logs(&report);
    }));

    unsafe {
        let _ = SetUnhandledExceptionFilter(Some(unhandled_seh_filter));
    }
}

fn candidate_log_paths() -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(2);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("rust-replay.log"));
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let fallback = PathBuf::from(local_app_data)
            .join("rust-replay")
            .join("rust-replay.log");
        if !paths.iter().any(|p| p == &fallback) {
            paths.push(fallback);
        }
    }
    if paths.is_empty() {
        paths.push(PathBuf::from("rust-replay.log"));
    }
    paths
}

fn open_rotated_log_file(path: &PathBuf) -> Option<Arc<Mutex<RotatingLogFile>>> {
    RotatingLogFile::open(path.clone()).map(|f| Arc::new(Mutex::new(f)))
}

struct LocalLogTimer;

impl tracing_subscriber::fmt::time::FormatTime for LocalLogTimer {
    fn format_time(
        &self,
        w: &mut tracing_subscriber::fmt::format::Writer<'_>,
    ) -> std::fmt::Result {
        write!(w, "{}", Local::now().format("%Y-%m-%d %H:%M:%S%.3f"))
    }
}

fn init_logging(headless_test: bool) {
    let also_stdout = cfg!(debug_assertions) || headless_test;
    if headless_test && !cfg!(debug_assertions) {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }

    let candidates = candidate_log_paths();
    let mut files = Vec::new();
    let mut active_paths = Vec::new();

    for path in &candidates {
        if let Some(f) = open_rotated_log_file(path) {
            files.push(f);
            active_paths.push(path.clone());
        }
    }
    if files.is_empty() {
        let cwd_path = PathBuf::from("rust-replay.log");
        if let Some(f) = open_rotated_log_file(&cwd_path) {
            files.push(f);
            active_paths.push(cwd_path);
        }
    }
    let chosen_paths = if active_paths.is_empty() {
        candidates
    } else {
        active_paths
    };
    let wide_paths: Vec<Vec<u16>> = chosen_paths
        .iter()
        .map(|p| {
            p.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        })
        .collect();
    let _ = CRASH_LOG_PATHS.set(chosen_paths);
    let _ = CRASH_LOG_WIDE_PATHS.set(wide_paths);

    let writer = DualLogMakeWriter { files, also_stdout };

    tracing_subscriber::fmt()
        .with_timer(LocalLogTimer)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_target(false)
        .with_writer(writer)
        .init();

    LOGGING_INITIALIZED.store(true, Ordering::Release);
    install_crash_hooks();
}

struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Acquires the per-session named mutex `Local\rust-replay-single-instance`.
/// Returns `None` if another GUI instance of `rust-replay` is already running.
fn acquire_single_instance_guard() -> Option<SingleInstanceGuard> {
    let mutex_name = HSTRING::from("Local\\rust-replay-single-instance");
    match unsafe { CreateMutexW(None, false, &mutex_name) } {
        Ok(handle) => {
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return None;
            }
            Some(SingleInstanceGuard(handle))
        }
        Err(_) => None,
    }
}

fn main() -> Result<()> {
    match run_main() {
        Ok(()) => Ok(()),
        Err(err) => {
            if LOGGING_INITIALIZED.load(Ordering::Acquire) {
                error!(error = %format!("{err:#}"), "Fatal startup/runtime error before exit");
            } else {
                let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
                let report = format!(
                    "[{ts}] ERROR Fatal startup error (v{}): {err:#}\n",
                    env!("CARGO_PKG_VERSION")
                );
                append_crash_report_to_logs(&report);
            }
            Err(err)
        }
    }
}

fn run_main() -> Result<()> {
    let cli = CliArgs::parse()?;
    let headless_test = cli.test_save_after.is_some()
        || cli.test_preview_path.is_some()
        || cli.test_compress_path.is_some()
        || cli.test_svtav1_path.is_some();

    // Prevent duplicate background GUI instances from conflicting over DXGI/GPU and global hotkeys.
    // When relaunched right after self-update (`--relaunch`), wait up to 5 seconds for the previous
    // process to exit and release its single-instance mutex handle cleanly.
    let _single_instance_guard = if !headless_test {
        let mut guard = acquire_single_instance_guard();
        if guard.is_none() && cli.relaunch_after_update {
            let wait_deadline = Instant::now() + Duration::from_secs(5);
            while guard.is_none() && Instant::now() < wait_deadline {
                std::thread::sleep(Duration::from_millis(120));
                guard = acquire_single_instance_guard();
            }
        }
        match guard {
            Some(g) => Some(g),
            None => return Ok(()),
        }
    } else {
        None
    };

    init_logging(headless_test);
    updater::cleanup_old_binary();

    info!(
        "Starting rust-replay v{} (Zero-Copy GPU + Mixed/Multi-Track WASAPI + Safe Overlay)",
        env!("CARGO_PKG_VERSION")
    );

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
    }

    if let Some(preview_path) = cli.test_preview_path {
        return run_headless_preview_timing_test(&preview_path);
    }

    if let Some(compress_path) = cli.test_compress_path {
        return run_headless_compress_benchmark(&compress_path);
    }

    if let Some(svtav1_path) = cli.test_svtav1_path {
        return run_headless_svtav1_and_sync_test(&svtav1_path);
    }

    let (mut config, config_path) = AppConfig::load_or_default();

    if let Some(secs) = cli.buffer_secs_override {
        config.buffer_secs = secs;
    }
    if let Some(query) = cli.capture_window_override {
        config.capture_source = CaptureSource::Window {
            title_or_exe: query,
        };
    }
    if let Some(res) = cli.resolution_override {
        config.output_resolution = res;
    }
    if let Some(sm) = cli.scale_mode_override {
        config.scale_mode = sm;
    }
    if let Some(mode) = cli.audio_mode_override {
        config.audio_mode = mode;
    }
    if let Some(mic) = cli.mic_override {
        config.mic_enabled = mic;
    }
    if let Some(sep) = cli.mic_separate_override {
        config.mic_separate_track = sep;
    }
    if let Some(kbps) = cli.audio_bitrate_override {
        config.audio_bitrate_kbps = kbps;
    }
    if let Some(dev) = cli.output_device_override {
        config.output_device_id = Some(dev);
    }
    if let Some(dev) = cli.mic_device_override {
        config.mic_device_id = Some(dev);
    }
    if !cli.extra_apps_override.is_empty() {
        config.extra_audio_apps = cli.extra_apps_override;
    }
    if let Some(rc) = cli.rate_control_override {
        config.rate_control = rc;
    }
    if let Some(qp) = cli.qp_override {
        config.quality_qp = qp;
    }
    config.sanitize();

    if !headless_test && config.autostart {
        if let Err(err) = apply_autostart(true) {
            warn!(error = %err, "Could not sync Windows autostart entry");
        }
    }

    // Defer initial engine startup slightly on Windows cold boot (uptime < 30 s) or `--autostart`
    // launch so `Audiosrv`, USB/Bluetooth audio drivers, and GPU desktop services finish starting.
    let system_uptime_ms = unsafe { GetTickCount64() };
    let is_cold_boot_launch = !headless_test && (cli.autostart_launch || system_uptime_ms < 30_000);
    if is_cold_boot_launch {
        info!(
            autostart_flag = cli.autostart_launch,
            uptime_secs = format_args!("{:.1}", system_uptime_ms as f64 / 1000.0),
            delay_ms = 2500,
            "Cold boot / Windows autostart detected; waiting 2.5s for Audiosrv and audio/GPU drivers to initialize"
        );
        std::thread::sleep(Duration::from_millis(2500));
    }

    let engine = Arc::new(ReplayEngine::new(
        cli.audio_pid_override,
        cli.test_simulate_reinit_secs,
        config.mic_gain,
        config.mic_noise_gate,
        config.mic_noise_suppression,
        config.mic_noise_suppression_strength,
        config.system_volume,
        config.audio_offset_ms,
        config.extra_audio_apps.clone(),
        SaveSoundSettings::from_config(&config),
    ));

    if let Some(test_duration) = cli.test_save_after {
        return run_headless_regression_test(engine, config, test_duration, cli.test_double_save);
    }

    let max_attempts = if is_cold_boot_launch { 3 } else { 1 };
    for attempt in 1..=max_attempts {
        match engine.start(config.clone()) {
            Ok(()) => {
                if attempt > 1 {
                    info!(attempt, "ReplayEngine started cleanly on cold-boot retry");
                }
                break;
            }
            Err(err) if attempt < max_attempts => {
                warn!(
                    attempt,
                    max_attempts,
                    error = %err,
                    "Initial ReplayEngine start deferred during cold boot; retrying in 2s..."
                );
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(err) => {
                error!(
                    error = %err,
                    "Initial ReplayEngine start failed (user can adjust settings in UI)"
                );
            }
        }
    }

    ui::run_tray_ui(config, config_path, engine, cli.autostart_launch)
}

fn run_headless_regression_test(
    engine: Arc<ReplayEngine>,
    config: AppConfig,
    duration: Duration,
    test_double_save: bool,
) -> Result<()> {
    info!(
        duration_secs = duration.as_secs_f64(),
        codec = ?config.codec,
        output_resolution = ?config.output_resolution,
        scale_mode = ?config.scale_mode,
        fps = config.fps,
        bitrate_mbps = config.bitrate_mbps,
        audio_mode = ?config.audio_mode,
        mic_enabled = config.mic_enabled,
        mic_gain = config.mic_gain,
        mic_separate_track = config.mic_separate_track,
        test_double_save,
        "Running headless regression test (--test-save-after)"
    );

    engine.start(config)?;
    let start = Instant::now();

    while start.elapsed() < duration && !STOP_REQUESTED.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(25));
    }

    if test_double_save {
        let first = engine.save_replay();
        std::thread::sleep(Duration::from_millis(100));
        let second = engine.save_replay();
        info!(
            first_queued = first,
            second_queued = second,
            "Double rapid save_replay() debounce check completed"
        );
        // Wait briefly for the first background save to finalize before clean shutdown.
        let wait_start = Instant::now();
        while engine.is_saving() && wait_start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(25));
        }
        std::thread::sleep(Duration::from_millis(150));
        let st = engine.status();
        info!(
            last_saved_path = ?st.last_saved_path,
            is_saving_after = engine.is_saving(),
            last_error = ?st.last_error,
            "Double-save test finished cleanly"
        );
    } else {
        let saved_path = engine.save_replay_blocking()?;
        let st = engine.status();
        let sys_peak_max = engine.system_audio_session_max_peak();
        let mic_peak_max = engine.mic_session_max_peak();
        info!(
            path = %saved_path.display(),
            codec = %st.active_codec,
            resolution = format_args!("{}x{}", st.resolution.0, st.resolution.1),
            fps = st.fps,
            buffer_ram_mb = format_args!("{:.2}", st.buffer_ram_mb),
            buffered_secs = format_args!("{:.2}", st.buffered_secs),
            system_audio_peak_max = format_args!("{:.4}", sys_peak_max),
            system_audio_signal_detected = sys_peak_max > 0.0005,
            mic_active = st.mic_active,
            mic_mixed_into_track1 = st.mic_mixed_into_track1,
            mic_peak_max = format_args!("{:.4}", mic_peak_max),
            mic_signal_detected = mic_peak_max > 0.0005,
            "Headless regression test saved replay successfully"
        );
    }

    engine.stop();
    info!("Headless regression test completed cleanly.");
    Ok(())
}

fn run_headless_preview_timing_test(path: &std::path::Path) -> Result<()> {
    use crate::wgl_interop::{HeadlessWglContext, WglDxInteropPresenter};
    use replay_media::{PreviewFramePayload, VideoPreviewPlayer};

    info!(
        path = %path.display(),
        "Running headless VideoPreviewPlayer timing benchmark (BEFORE staging_ring vs AFTER WGL zero-copy)"
    );

    let mut wgl_ctx = match HeadlessWglContext::new() {
        Ok(ctx) => Some(ctx),
        Err(err) => {
            warn!(error = %err, "Headless WGL context unavailable; benchmarking staging_ring fallback only");
            None
        }
    };
    let mut presenter = WglDxInteropPresenter::new();

    // 1. Pixel / Color / Gamma / Y-Axis Orientation Parity Verification (Frame 0: CPU vs Zero-Copy)
    //    Both paths decode at the same resolution (`0` = native) so every pixel can be compared 1:1.
    if let Some(ref wgl) = wgl_ctx {
        let ref_rgba = {
            let p_ref = VideoPreviewPlayer::open_with_max_width_override(
                path.to_path_buf(),
                0.0,
                true,
                false,
                Some(0),
                Arc::new(|| {}),
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut got = None;
            while Instant::now() < deadline {
                let s = p_ref.snapshot();
                if let Some(f) = p_ref.drain_latest_frame(s.position_secs, false) {
                    if let PreviewFramePayload::CpuRgba(rgba) = f.payload {
                        got = Some((f.width, f.height, rgba));
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            got
        };

        if let Some((rw, rh, ref_bytes)) = ref_rgba {
            let p_zc = VideoPreviewPlayer::open_with_max_width_override(
                path.to_path_buf(),
                0.0,
                true,
                true,
                Some(0),
                Arc::new(|| {}),
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let s = p_zc.snapshot();
                if let Some(f) = p_zc.drain_latest_frame(s.position_secs, false) {
                    match f.payload {
                        PreviewFramePayload::SharedVram(lease) => {
                            match presenter.present_lease_headless(&wgl.gl, &lease) {
                                Ok(_) => match presenter.read_display_rgba_for_test(&wgl.gl) {
                                    Ok((zw, zh, zc_bytes))
                                        if zw == rw && zh == rh && zc_bytes.len() == ref_bytes.len() =>
                                    {
                                        let row_stride = (rw as usize) * 4;
                                        let h = rh as usize;
                                        let mut direct_diff_sum = 0u64;
                                        let mut flipped_diff_sum = 0u64;
                                        let mut rb_swap_diff_sum = 0u64;
                                        let mut count = 0u64;
                                        for y in (0..h).step_by(4) {
                                            let fy = h - 1 - y;
                                            for x in (0..(rw as usize)).step_by(4) {
                                                let i = y * row_stride + x * 4;
                                                let fi = fy * row_stride + x * 4;
                                                for c in 0..3 {
                                                    direct_diff_sum += (zc_bytes[i + c] as i64
                                                        - ref_bytes[i + c] as i64)
                                                        .unsigned_abs();
                                                    flipped_diff_sum += (zc_bytes[fi + c] as i64
                                                        - ref_bytes[i + c] as i64)
                                                        .unsigned_abs();
                                                }
                                                rb_swap_diff_sum +=
                                                    (zc_bytes[i + 2] as i64 - ref_bytes[i] as i64)
                                                        .unsigned_abs()
                                                        + (zc_bytes[i + 1] as i64
                                                            - ref_bytes[i + 1] as i64)
                                                            .unsigned_abs()
                                                        + (zc_bytes[i] as i64
                                                            - ref_bytes[i + 2] as i64)
                                                            .unsigned_abs();
                                                count += 3;
                                            }
                                        }
                                        let direct_mae = direct_diff_sum as f64 / count.max(1) as f64;
                                        let flipped_mae =
                                            flipped_diff_sum as f64 / count.max(1) as f64;
                                        let rb_swap_mae =
                                            rb_swap_diff_sum as f64 / count.max(1) as f64;
                                        info!(
                                            res = format_args!("{rw}x{rh}"),
                                            direct_y_mae = format_args!("{direct_mae:.2}"),
                                            flipped_y_mae = format_args!("{flipped_mae:.2}"),
                                            rb_swapped_mae = format_args!("{rb_swap_mae:.2}"),
                                            "Zero-copy WGL vs CPU ColorImage pixel/gamma/Y-orientation parity check"
                                        );
                                    }
                                    Ok((zw, zh, _)) => {
                                        warn!(
                                            ref_res = format_args!("{rw}x{rh}"),
                                            zc_res = format_args!("{zw}x{zh}"),
                                            "Parity check skipped: resolution mismatch"
                                        );
                                    }
                                    Err(err) => {
                                        warn!(error = %format!("{err:#}"), "Parity check glReadPixels failed");
                                    }
                                },
                                Err(err) => {
                                    presenter.log_fallback_once(&err);
                                }
                            }
                            drop(lease);
                        }
                        PreviewFramePayload::CpuRgba(_) => {
                            warn!("Parity check received CpuRgba instead of SharedVram (zero-copy fell back before frame 0)");
                        }
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            presenter.mark_slots_stale();
            presenter.release_clip_slots_if_stale(&wgl.gl);
        }
    }

    // 2. Benchmark BEFORE (`allow_zero_copy = false` @ 1.0x) vs AFTER (`allow_zero_copy = true` @ 1.0x, 0.5x, 2.0x)
    let cases = [
        (false, 1.0f32),
        (true, 1.0f32),
        (true, 0.5f32),
        (true, 2.0f32),
    ];

    for (allow_zc, speed) in cases {
        // Keep WASAPI audio active (at volume 0.0 so test is silent) to measure real A/V sync drift!
        let player = VideoPreviewPlayer::open_with_options(
            path.to_path_buf(),
            0.0,
            false,
            allow_zc,
            Arc::new(|| {}),
        );
        if (speed - 1.0).abs() >= 0.01 {
            player.set_speed(speed);
        }
        let start = Instant::now();
        let mut last_drift_log = Instant::now();
        let mut drained_frames = 0u64;
        let mut color_img_ms: Vec<f32> = Vec::with_capacity(512);
        let mut gl_blit_ms: Vec<f32> = Vec::with_capacity(512);
        let mut tick_intervals_ms: Vec<f32> = Vec::with_capacity(512);
        let mut last_tick = Instant::now();
        let max_wait = Duration::from_secs(6);
        let mut last_snap = player.snapshot();
        while start.elapsed() < max_wait {
            let tick_dt = last_tick.elapsed().as_secs_f32() * 1000.0;
            last_tick = Instant::now();
            if drained_frames > 0 {
                tick_intervals_ms.push(tick_dt);
            }
            let snap = player.snapshot();
            last_snap = snap.clone();
            if let Some(frame) = player.drain_latest_frame(snap.position_secs, snap.playing) {
                match frame.payload {
                    PreviewFramePayload::SharedVram(lease) => {
                        let t_blit = Instant::now();
                        let ok = if let Some(ref wgl) = wgl_ctx {
                            match presenter.present_lease_headless(&wgl.gl, &lease) {
                                Ok(_) => true,
                                Err(err) => {
                                    presenter.log_fallback_once(&err);
                                    false
                                }
                            }
                        } else {
                            false
                        };
                        drop(lease);
                        if ok {
                            color_img_ms.push(0.0);
                            gl_blit_ms.push(t_blit.elapsed().as_secs_f32() * 1000.0);
                            drained_frames += 1;
                        } else {
                            player.disable_zero_copy_fallback();
                        }
                    }
                    PreviewFramePayload::CpuRgba(rgba) => {
                        let t_ci = Instant::now();
                        let _img = eframe::egui::ColorImage::from_rgba_unmultiplied(
                            [frame.width as usize, frame.height as usize],
                            &rgba,
                        );
                        color_img_ms.push(t_ci.elapsed().as_secs_f32() * 1000.0);
                        gl_blit_ms.push(0.0);
                        drained_frames += 1;
                        player.recycle_buffer(rgba);
                    }
                }
            }
            if (speed - 1.0).abs() < 0.01 && last_drift_log.elapsed() >= Duration::from_secs(2) {
                last_drift_log = Instant::now();
                if let Some(drift_ms) = player.current_av_drift_ms() {
                    info!(
                        zero_copy_req = allow_zc,
                        pos_secs = format_args!("{:.2}", snap.position_secs),
                        av_drift_ms = format_args!("{:+.1}", drift_ms),
                        "Live preview A/V drift sample"
                    );
                }
            }
            if let Some(err) = snap.error {
                bail!("Preview error at {speed}x: {err}");
            }
            if snap.finished {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        {
            let snap = last_snap;
            let wall = start.elapsed().as_secs_f64();
            let perf = player.perf_report();
            let (ci_avg, ci_p95, ci_max) = summarize_f32_ms(&color_img_ms);
            let (bl_avg, bl_p95, bl_max) = summarize_f32_ms(&gl_blit_ms);
            let (ti_avg, ti_p95, ti_max) = summarize_f32_ms(&tick_intervals_ms);
            info!(
                mode = if allow_zc { "AFTER_ZERO_COPY" } else { "BEFORE_STAGING_RING" },
                speed = format_args!("{speed:.2}x"),
                zero_copy = perf.zero_copy_active,
                hw_decode = perf.hw_decode_active,
                gpu_convert = perf.gpu_convert_active,
                src_res = format_args!("{}x{}", perf.src_width, perf.src_height),
                out_res = format_args!("{}x{}", perf.out_width, perf.out_height),
                clip_dur = format_args!("{:.2}s", snap.duration_secs),
                pos_reached = format_args!("{:.2}s", snap.position_secs),
                wall = format_args!("{:.2}s", wall),
                eff_fps = format_args!("{:.1}", drained_frames as f64 / wall.max(0.01)),
                rendered = drained_frames,
                dropped_late = perf.dropped_late,
                dropped_paced = perf.dropped_paced,
                dropped_queue = perf.dropped_queue,
                read_sample_ms = format_args!(
                    "avg={:.2} p95={:.2} max={:.2}",
                    perf.read_sample.avg_ms, perf.read_sample.p95_ms, perf.read_sample.max_ms
                ),
                convert_rgba_ms = format_args!(
                    "avg={:.2} p95={:.2} max={:.2}",
                    perf.convert_rgba.avg_ms, perf.convert_rgba.p95_ms, perf.convert_rgba.max_ms
                ),
                color_image_ms = format_args!("avg={ci_avg:.2} p95={ci_p95:.2} max={ci_max:.2}"),
                gl_blit_ms = format_args!("avg={bl_avg:.2} p95={bl_p95:.2} max={bl_max:.2}"),
                tick_interval_ms = format_args!("avg={ti_avg:.2} p95={ti_p95:.2} max={ti_max:.2}"),
                av_drift_ms = format_args!(
                    "avg={:+.1} max_abs={:.1} (n={})",
                    perf.av_drift_avg_ms, perf.av_drift_max_abs_ms, perf.av_drift_samples
                ),
                "Preview benchmark completed"
            );
        }
        drop(player);
        if let Some(ref wgl) = wgl_ctx {
            presenter.mark_slots_stale();
            presenter.release_clip_slots_if_stale(&wgl.gl);
        }
    }

    if let Some(ref mut wgl) = wgl_ctx {
        presenter.destroy(Some(&wgl.gl));
    } else {
        presenter.destroy(None);
    }
    drop(wgl_ctx);
    Ok(())
}

fn run_headless_compress_benchmark(path: &std::path::Path) -> Result<()> {
    use std::sync::atomic::AtomicU32;
    use replay_media::{
        AudioMixSettings, CompressBackend, CompressMode, CompressRequest, compress_clip,
        compress_clip_legacy_for_benchmark, compute_compress_plan, detect_ffmpeg_svtav1_path,
        peek_mp4_metadata,
    };

    if !path.exists() {
        bail!("Clip not found for --test-compress: {}", path.display());
    }
    let orig_bytes = std::fs::metadata(path)
        .with_context(|| format!("Cannot stat {}", path.display()))?
        .len();
    let meta = peek_mp4_metadata(path)
        .with_context(|| format!("Cannot parse MP4 metadata for {}", path.display()))?;
    let has_audio = meta.audio_track_count > 0;
    let clip_dur = meta.duration_secs.max(1.0);
    let ffmpeg_avail = detect_ffmpeg_svtav1_path().is_some();

    info!(
        path = %path.display(),
        orig_mb = format_args!("{:.2}", orig_bytes as f64 / (1024.0 * 1024.0)),
        res = format_args!("{}x{}", meta.width, meta.height),
        fps = format_args!("{:.1}", meta.fps),
        dur = format_args!("{:.2}s", clip_dur),
        audio_tracks = meta.audio_track_count,
        ffmpeg_svtav1_available = ffmpeg_avail,
        "Running headless offline compression benchmark (--test-compress): BEFORE legacy CPU vs AFTER v0.4.6 GPU zero-copy"
    );

    let tmp_dir = std::env::temp_dir().join(format!("rust-replay-bench-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);

    for target_mb in [10u32, 25u32] {
        let plan = compute_compress_plan(
            clip_dur,
            meta.width,
            meta.height,
            has_audio,
            CompressMode::TargetSizeMb(target_mb),
        );

        // 1. BEFORE: legacy v0.4.5 CPU IMFSinkWriter path
        let legacy_dst = tmp_dir.join(format!("bench_before_{target_mb}mb.mp4"));
        let req_before = CompressRequest {
            src_path: path.to_path_buf(),
            dst_path: legacy_dst.clone(),
            in_secs: None,
            out_secs: None,
            plan: plan.clone(),
            audio_mix: AudioMixSettings::default(),
            backend: CompressBackend::HardwareGpu,
        };
        let prog_b = Arc::new(AtomicU32::new(0));
        let cancel_b = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let res_before = compress_clip_legacy_for_benchmark(
            &req_before,
            prog_b,
            cancel_b,
            Arc::new(|| {}),
        )?;
        let wall_before = t0.elapsed().as_secs_f64();
        let out_mb_before = res_before.size_bytes as f64 / (1024.0 * 1024.0);
        let meta_before = peek_mp4_metadata(&legacy_dst);
        let _ = std::fs::remove_file(&legacy_dst);

        info!(
            target_mb,
            mode = "BEFORE_LEGACY_CPU",
            elapsed_s = format_args!("{:.2}", wall_before),
            speed_x = format_args!("{:.2}x", clip_dur / wall_before.max(0.01)),
            out_mb = format_args!("{:.2}", out_mb_before),
            fits_target = out_mb_before <= target_mb as f64,
            out_res = format_args!("{}x{}", plan.out_width, plan.out_height),
            valid_mp4 = meta_before.is_some(),
            out_dur = format_args!(
                "{:.2}s",
                meta_before.as_ref().map(|m| m.duration_secs).unwrap_or(0.0)
            ),
            out_audio_tracks = meta_before.as_ref().map(|m| m.audio_track_count).unwrap_or(0),
            "Compress benchmark BEFORE result"
        );

        // 2. AFTER: v0.4.6 zero-copy VRAM GPU pipeline
        let gpu_dst = tmp_dir.join(format!("bench_after_{target_mb}mb.mp4"));
        let req_after = CompressRequest {
            src_path: path.to_path_buf(),
            dst_path: gpu_dst.clone(),
            in_secs: None,
            out_secs: None,
            plan: plan.clone(),
            audio_mix: AudioMixSettings::default(),
            backend: CompressBackend::HardwareGpu,
        };
        let prog_a = Arc::new(AtomicU32::new(0));
        let cancel_a = Arc::new(AtomicBool::new(false));
        let t1 = Instant::now();
        let res_after = compress_clip(&req_after, prog_a, cancel_a, Arc::new(|| {}))?;
        let wall_after = t1.elapsed().as_secs_f64();
        let out_mb_after = res_after.size_bytes as f64 / (1024.0 * 1024.0);
        let meta_after = peek_mp4_metadata(&gpu_dst);
        let _ = std::fs::remove_file(&gpu_dst);

        let out_dur_after = meta_after
            .as_ref()
            .map(|m| m.duration_secs)
            .filter(|d| *d > 0.0)
            .unwrap_or(clip_dur);
        let target_total_kbps = (plan.video_bitrate_bps / 1000) + plan.audio_bitrate_kbps;
        let actual_total_kbps = ((res_after.size_bytes as f64 * 8.0) / out_dur_after / 1000.0).round() as u32;
        info!(
            target_mb,
            mode = "AFTER_GPU_ZERO_COPY",
            elapsed_s = format_args!("{:.2}", wall_after),
            speed_x = format_args!("{:.2}x", clip_dur / wall_after.max(0.01)),
            speedup_vs_before = format_args!("{:.2}x", wall_before / wall_after.max(0.01)),
            out_mb = format_args!("{:.2}", out_mb_after),
            fits_target = out_mb_after <= target_mb as f64,
            out_res = format_args!(
                "{}x{}",
                meta_after.as_ref().map(|m| m.width).unwrap_or(plan.out_width),
                meta_after.as_ref().map(|m| m.height).unwrap_or(plan.out_height)
            ),
            out_fps = meta_after.as_ref().map(|m| m.fps).unwrap_or(0),
            target_kbps = target_total_kbps,
            actual_kbps = actual_total_kbps,
            valid_mp4 = meta_after.is_some(),
            out_dur = format_args!("{:.2}s", out_dur_after),
            out_audio_tracks = meta_after.as_ref().map(|m| m.audio_track_count).unwrap_or(0),
            "Compress benchmark AFTER result"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    info!("Headless offline compression benchmark completed cleanly.");
    Ok(())
}

fn run_headless_svtav1_and_sync_test(path: &std::path::Path) -> Result<()> {
    use std::sync::atomic::AtomicU32;
    use replay_media::{
        AudioMixSettings, CompressBackend, CompressMode, CompressRequest, PreviewFramePayload,
        VideoPreviewPlayer, compress_clip, compute_compress_plan, peek_mp4_metadata,
    };

    if !path.exists() {
        bail!("Clip not found for --test-svtav1: {}", path.display());
    }
    let meta = peek_mp4_metadata(path)
        .with_context(|| format!("Cannot parse MP4 metadata for {}", path.display()))?;
    let has_audio = meta.audio_track_count > 0;
    let clip_dur = meta.duration_secs.max(1.0);
    let in_secs: Option<f64> = if clip_dur > 8.0 { Some(1.5) } else { None };
    let out_secs: Option<f64> = if clip_dur > 8.0 { Some(7.5) } else { None };
    let eff_dur = match (in_secs, out_secs) {
        (Some(i), Some(o)) => (o - i).max(1.0),
        _ => clip_dur,
    };

    let tmp_dir = std::env::temp_dir().join(format!("rust-replay-v048-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);

    let measure_av_drift = |clip: &std::path::Path, label: &str| -> Result<()> {
        let player = VideoPreviewPlayer::open_with_options(
            clip.to_path_buf(),
            0.0,
            false,
            false,
            Arc::new(|| {}),
        );
        let start = Instant::now();
        let max_wait = Duration::from_secs(5);
        while start.elapsed() < max_wait {
            let snap = player.snapshot();
            if let Some(frame) = player.drain_latest_frame(snap.position_secs, snap.playing) {
                if let PreviewFramePayload::CpuRgba(buf) = frame.payload {
                    player.recycle_buffer(buf);
                }
            }
            if snap.finished || snap.error.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        let perf = player.perf_report();
        info!(
            backend = label,
            av_drift_avg_ms = format_args!("{:+.1}", perf.av_drift_avg_ms),
            av_drift_max_abs_ms = format_args!("{:.1}", perf.av_drift_max_abs_ms),
            av_drift_samples = perf.av_drift_samples,
            "Compressed clip A/V sync measurement"
        );
        Ok(())
    };

    // 1. GPU zero-copy compressed clip (with Trim In/Out if clip > 8s)
    let gpu_dst = tmp_dir.join("v048_gpu.mp4");
    let plan_gpu = compute_compress_plan(eff_dur, meta.width, meta.height, has_audio, CompressMode::Quality(85));
    let t0 = Instant::now();
    let res_gpu = compress_clip(
        &CompressRequest {
            src_path: path.to_path_buf(),
            dst_path: gpu_dst.clone(),
            in_secs,
            out_secs,
            plan: plan_gpu,
            audio_mix: AudioMixSettings::default(),
            backend: CompressBackend::HardwareGpu,
        },
        Arc::new(AtomicU32::new(0)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(|| {}),
    )?;
    let gpu_meta = peek_mp4_metadata(&gpu_dst);
    info!(
        elapsed_s = format_args!("{:.2}", t0.elapsed().as_secs_f64()),
        size_mb = format_args!("{:.2}", res_gpu.size_bytes as f64 / (1024.0 * 1024.0)),
        out_dur = format_args!("{:.2}s", gpu_meta.as_ref().map(|m| m.duration_secs).unwrap_or(0.0)),
        audio_tracks = gpu_meta.as_ref().map(|m| m.audio_track_count).unwrap_or(0),
        "v0.4.8 GPU zero-copy compress check OK"
    );
    measure_av_drift(&gpu_dst, "gpu-zero-copy")?;
    let _ = std::fs::remove_file(&gpu_dst);

    // 2. ffmpeg SVT-AV1 compressed clip (85% quality, exact repro settings)
    let svt_dst = tmp_dir.join("v048_svtav1.mp4");
    let plan_svt = compute_compress_plan(eff_dur, 1280, 720, has_audio, CompressMode::Quality(85));
    let t1 = Instant::now();
    let res_svt = compress_clip(
        &CompressRequest {
            src_path: path.to_path_buf(),
            dst_path: svt_dst.clone(),
            in_secs,
            out_secs,
            plan: plan_svt,
            audio_mix: AudioMixSettings::default(),
            backend: CompressBackend::FfmpegSvtAv1,
        },
        Arc::new(AtomicU32::new(0)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(|| {}),
    )?;
    let svt_meta = peek_mp4_metadata(&svt_dst);
    info!(
        elapsed_s = format_args!("{:.2}", t1.elapsed().as_secs_f64()),
        size_mb = format_args!("{:.2}", res_svt.size_bytes as f64 / (1024.0 * 1024.0)),
        out_res = format_args!(
            "{}x{}",
            svt_meta.as_ref().map(|m| m.width).unwrap_or(0),
            svt_meta.as_ref().map(|m| m.height).unwrap_or(0)
        ),
        out_dur = format_args!("{:.2}s", svt_meta.as_ref().map(|m| m.duration_secs).unwrap_or(0.0)),
        audio_tracks = svt_meta.as_ref().map(|m| m.audio_track_count).unwrap_or(0),
        "v0.4.8 ffmpeg SVT-AV1 compress check OK"
    );
    measure_av_drift(&svt_dst, "ffmpeg-svtav1")?;
    let _ = std::fs::remove_file(&svt_dst);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    Ok(())
}

fn summarize_f32_ms(samples: &[f32]) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut s = samples.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let avg = s.iter().map(|&v| v as f64).sum::<f64>() / s.len() as f64;
    let p95_idx = ((s.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(s.len() - 1);
    (avg, s[p95_idx] as f64, *s.last().unwrap_or(&0.0) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_rotation_keeps_at_most_three_files_and_purges_older() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rust-replay-logrot-{unique}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let base = dir.join("rust-replay.log");
        let r1 = rotated_log_path(&base, 1);
        let r2 = rotated_log_path(&base, 2);
        let r3 = rotated_log_path(&base, 3);
        let legacy = dir.join("rust-replay.old.log");

        // Pre-seed stale legacy/excess files that must be deleted by rotation.
        std::fs::write(&r3, b"stale-3").expect("write .3");
        std::fs::write(&legacy, b"stale-old").expect("write .old");

        // Simulate 4 rotations -> only `.log`, `.1.log`, `.2.log` may remain!
        for rev in 1..=4u32 {
            std::fs::write(&base, format!("gen-{rev}")).expect("write active log");
            if rev < 4 {
                rotate_log_files(&base, MAX_ROTATED_LOG_ARCHIVES);
            }
        }

        assert_eq!(std::fs::read_to_string(&base).expect("read active"), "gen-4");
        assert_eq!(std::fs::read_to_string(&r1).expect("read .1"), "gen-3");
        assert_eq!(std::fs::read_to_string(&r2).expect("read .2"), "gen-2");
        assert!(!r3.exists(), "logs older than .2.log must be deleted");
        assert!(!legacy.exists(), "legacy rust-replay.old.log must be purged");

        let remaining_logs: Vec<_> = std::fs::read_dir(&dir)
            .expect("read_dir")
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("log"))
            .collect();
        assert_eq!(
            remaining_logs.len(),
            3,
            "at most 3 log files (.log, .1.log, .2.log) may exist"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotating_log_file_open_rotates_oversized_log_at_startup() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rust-replay-logopen-{unique}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let base = dir.join("rust-replay.log");
        let r1 = rotated_log_path(&base, 1);

        // Pre-create an oversized log (>= MAX_LOG_BYTES) before startup.
        {
            let f = File::create(&base).expect("create oversized log");
            f.set_len(MAX_LOG_BYTES + 128).expect("set oversized len");
        }

        let mut log = RotatingLogFile::open(base.clone()).expect("open rotating log");
        assert!(r1.exists(), "oversized startup log must rotate to .1.log");
        assert_eq!(
            std::fs::metadata(&r1).expect("r1 meta").len(),
            MAX_LOG_BYTES + 128
        );
        assert_eq!(log.written_bytes, 0);

        log.write_and_maybe_rotate(b"fresh-line\n", true);
        drop(log);
        assert_eq!(
            std::fs::read_to_string(&base).expect("read active log"),
            "fresh-line\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
