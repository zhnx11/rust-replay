#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod overlay;
mod platform;
mod ui;

use std::fs::{File, OpenOptions};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT,
    SetConsoleCtrlHandler,
};
use windows::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, CreateMutexW, GetCurrentProcess, SetPriorityClass,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::{BOOL, HSTRING};

use replay_core::{AppConfig, AudioModeConfig, CaptureSource};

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
    test_save_after: Option<Duration>,
    buffer_secs_override: Option<u32>,
    capture_window_override: Option<String>,
    audio_mode_override: Option<AudioModeConfig>,
    audio_pid_override: Option<u32>,
    audio_bitrate_override: Option<u32>,
    mic_override: Option<bool>,
    mic_separate_override: Option<bool>,
}

impl CliArgs {
    fn parse() -> Result<Self> {
        let mut args = std::env::args().skip(1);
        let mut test_save_after: Option<Duration> = None;
        let mut buffer_secs_override: Option<u32> = None;
        let mut capture_window_override: Option<String> = None;
        let mut audio_mode_override: Option<AudioModeConfig> = None;
        let mut audio_pid_override: Option<u32> = None;
        let mut audio_bitrate_override: Option<u32> = None;
        let mut mic_override: Option<bool> = None;
        let mut mic_separate_override: Option<bool> = None;

        while let Some(arg) = args.next() {
            match arg.as_str() {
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
            test_save_after,
            buffer_secs_override,
            capture_window_override,
            audio_mode_override,
            audio_pid_override,
            audio_bitrate_override,
            mic_override,
            mic_separate_override,
        })
    }
}

#[derive(Clone)]
struct DualLogMakeWriter {
    file: Option<Arc<Mutex<File>>>,
    also_stdout: bool,
}

struct DualLogWriter {
    file: Option<Arc<Mutex<File>>>,
    also_stdout: bool,
}

impl<'a> MakeWriter<'a> for DualLogMakeWriter {
    type Writer = DualLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        DualLogWriter {
            file: self.file.clone(),
            also_stdout: self.also_stdout,
        }
    }
}

impl io::Write for DualLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(ref f) = self.file {
            if let Ok(mut guard) = f.lock() {
                let _ = guard.write_all(buf);
            }
        }
        if self.also_stdout {
            let _ = io::stdout().write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(ref f) = self.file {
            if let Ok(mut guard) = f.lock() {
                let _ = guard.flush();
            }
        }
        if self.also_stdout {
            let _ = io::stdout().flush();
        }
        Ok(())
    }
}

fn init_logging(headless_test: bool) {
    let also_stdout = cfg!(debug_assertions) || headless_test;
    if headless_test && !cfg!(debug_assertions) {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }

    let log_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("rust-replay.log")))
        .unwrap_or_else(|| PathBuf::from("rust-replay.log"));

    // Rotate rust-replay.log -> rust-replay.old.log when exceeding 5 MB so logs never grow unbounded
    // while preserving crash diagnostics across restarts.
    const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
    if let Ok(meta) = std::fs::metadata(&log_path) {
        if meta.len() >= MAX_LOG_BYTES {
            let old_path = log_path.with_file_name("rust-replay.old.log");
            let _ = std::fs::remove_file(&old_path);
            let _ = std::fs::rename(&log_path, &old_path);
        }
    }

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .or_else(|_| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open("rust-replay.log")
        })
        .ok()
        .map(|f| Arc::new(Mutex::new(f)));

    let writer = DualLogMakeWriter { file, also_stdout };

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_target(false)
        .with_writer(writer)
        .init();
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
    let cli = CliArgs::parse()?;
    let headless_test = cli.test_save_after.is_some();

    // Prevent duplicate background GUI instances from conflicting over DXGI/GPU and global hotkeys
    // (checked before opening rust-replay.log so a duplicate launch never truncates the active log).
    let _single_instance_guard = if !headless_test {
        match acquire_single_instance_guard() {
            Some(guard) => Some(guard),
            None => return Ok(()),
        }
    } else {
        None
    };

    init_logging(headless_test);

    info!(
        "Starting rust-replay v{} (Zero-Copy GPU + Mixed/Multi-Track WASAPI + Safe Overlay)",
        env!("CARGO_PKG_VERSION")
    );

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
        if let Err(err) = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS) {
            warn!(?err, "Could not elevate process priority to ABOVE_NORMAL_PRIORITY_CLASS");
        } else {
            info!("Process priority elevated to ABOVE_NORMAL_PRIORITY_CLASS");
        }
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
    config.sanitize();

    if !headless_test && config.autostart {
        if let Err(err) = apply_autostart(true) {
            warn!(error = %err, "Could not sync Windows autostart entry");
        }
    }

    let engine = Arc::new(ReplayEngine::new(
        cli.audio_pid_override,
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
        return run_headless_regression_test(engine, config, test_duration);
    }

    if let Err(err) = engine.start(config.clone()) {
        error!(error = %err, "Initial ReplayEngine start failed (user can adjust settings in UI)");
    }

    ui::run_tray_ui(config, config_path, engine)
}

fn run_headless_regression_test(
    engine: Arc<ReplayEngine>,
    config: AppConfig,
    duration: Duration,
) -> Result<()> {
    info!(
        duration_secs = duration.as_secs_f64(),
        codec = ?config.codec,
        fps = config.fps,
        bitrate_mbps = config.bitrate_mbps,
        audio_mode = ?config.audio_mode,
        mic_enabled = config.mic_enabled,
        mic_gain = config.mic_gain,
        mic_separate_track = config.mic_separate_track,
        "Running headless regression test (--test-save-after)"
    );

    engine.start(config)?;
    let start = Instant::now();

    while start.elapsed() < duration && !STOP_REQUESTED.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(25));
    }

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

    engine.stop();
    info!("Headless regression test completed cleanly.");
    Ok(())
}
