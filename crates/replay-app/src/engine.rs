use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{RecvTimeoutError, TrySendError, bounded};
use replay_capture::{
    AudioCaptureWorker, AudioMode, CaptureOutcome, DesktopCapturer, ExtraAppLoopbackWorker,
    ExtraAppsMixer, GpuConverter, GraphicsContext, MicMixerWorker, MicRuntimeControls,
    RuntimeGuard, SendDxgiManager, SendTexture2D, SharedMicPcm, SystemAudioRuntimeControls,
    current_foreground_game_process, current_foreground_pid, enumerate_audio_session_apps,
    extract_exe_from_window_query, is_process_alive, process_exe_name_for_pid,
    resolve_best_audio_pid_for_window, resolve_window_target_pid, spawn_extra_app_loopback_worker,
    spawn_game_audio_worker, spawn_mic_mixer_worker, spawn_mic_separate_worker,
    spawn_process_loopback_idle_worker, spawn_process_loopback_worker,
};
use replay_core::{
    AppConfig, AudioModeConfig, AudioTrack, CaptureSource, EncoderLatencyMode, EngineStatus,
    RingBuffer, SaveSoundPreset, SavedReplayInfo,
};
use replay_media::{
    EncodeFrameTimings, EncoderConfig, HardwareEncoder, LiveMp4Recorder, LivePacketHub,
    MuxMediaTypes, QUALITY_VS_SPEED_FLOOR, SaveOptions, SendMediaType, extract_hresult,
    spawn_save_replay,
};
use tracing::{error, info, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, OpenProcess,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::core::PWSTR;

use crate::platform::play_save_sound;

/// Interval for periodic `Pipeline telemetry` summaries written to `rust-replay.log`.
const TELEMETRY_LOG_INTERVAL_SECS: f64 = 30.0;
/// Minimum interval between consecutive `SaveReplay` triggers to prevent accidental double saves.
const SAVE_REPLAY_DEBOUNCE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct SaveSoundSettings {
    pub enabled: bool,
    pub preset: SaveSoundPreset,
    pub volume: f32,
    pub custom_path: Option<PathBuf>,
}

impl SaveSoundSettings {
    pub fn from_config(cfg: &AppConfig) -> Self {
        Self {
            enabled: cfg.play_sound_on_save,
            preset: cfg.save_sound_preset,
            volume: cfg.save_sound_volume,
            custom_path: cfg.save_sound_custom_path.clone(),
        }
    }

    pub fn play_if_enabled(&self) {
        if self.enabled {
            play_save_sound(self.preset, self.volume, self.custom_path.as_deref());
        }
    }
}

type SavedCallback = Arc<dyn Fn(SavedReplayInfo) + Send + Sync>;
type SaveErrorCallback = Arc<dyn Fn(String) + Send + Sync>;

/// RAII guard guaranteeing `is_saving` is ALWAYS cleared even if the muxer returns `Err` or panics.
struct SavingGuard(Arc<AtomicBool>);

impl Drop for SavingGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct EncodeFrameJob {
    texture: SendTexture2D,
    pts_100ns: i64,
    duration_100ns: i64,
}

#[derive(Default)]
struct EncoderThreadTelemetry {
    encode_count: u64,
    encode_sum_ms: f64,
    encode_max_ms: f64,
    wait_sum_ms: f64,
    wait_max_ms: f64,
    input_sum_ms: f64,
    input_max_ms: f64,
    output_sum_ms: f64,
    output_max_ms: f64,
    encoded_packets: u64,
}

#[derive(Default)]
struct EncoderTelemetrySnapshot {
    encode_count: u64,
    encode_sum_ms: f64,
    encode_max_ms: f64,
    wait_sum_ms: f64,
    wait_max_ms: f64,
    input_sum_ms: f64,
    input_max_ms: f64,
    output_sum_ms: f64,
    output_max_ms: f64,
    encoded_packets: u64,
}

impl EncoderThreadTelemetry {
    fn record(&mut self, timings: EncodeFrameTimings, packets: u64) {
        let total = timings.total_ms();
        self.encode_count += 1;
        self.encode_sum_ms += total;
        if total > self.encode_max_ms {
            self.encode_max_ms = total;
        }
        self.wait_sum_ms += timings.wait_event_ms;
        if timings.wait_event_ms > self.wait_max_ms {
            self.wait_max_ms = timings.wait_event_ms;
        }
        self.input_sum_ms += timings.process_input_ms;
        if timings.process_input_ms > self.input_max_ms {
            self.input_max_ms = timings.process_input_ms;
        }
        self.output_sum_ms += timings.process_output_ms;
        if timings.process_output_ms > self.output_max_ms {
            self.output_max_ms = timings.process_output_ms;
        }
        self.encoded_packets += packets;
    }

    fn record_poll_output(&mut self, output_ms: f64, packets: u64) {
        self.output_sum_ms += output_ms;
        if output_ms > self.output_max_ms {
            self.output_max_ms = output_ms;
        }
        self.encoded_packets += packets;
    }

    fn take_snapshot(&mut self) -> EncoderTelemetrySnapshot {
        let snap = EncoderTelemetrySnapshot {
            encode_count: self.encode_count,
            encode_sum_ms: self.encode_sum_ms,
            encode_max_ms: self.encode_max_ms,
            wait_sum_ms: self.wait_sum_ms,
            wait_max_ms: self.wait_max_ms,
            input_sum_ms: self.input_sum_ms,
            input_max_ms: self.input_max_ms,
            output_sum_ms: self.output_sum_ms,
            output_max_ms: self.output_max_ms,
            encoded_packets: self.encoded_packets,
        };
        *self = Self::default();
        snap
    }
}

struct SharedVideoMediaType(Mutex<SendMediaType>);

impl SharedVideoMediaType {
    fn new(mt: SendMediaType) -> Self {
        Self(Mutex::new(mt))
    }

    fn update(&self, mt: SendMediaType) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = mt;
    }

    fn clone_media_type(&self) -> Result<SendMediaType> {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        SendMediaType::from_media_type(guard.as_inner())
    }
}

/// Poison-resilient shared engine status paired with an atomic revision counter so 60 FPS UI
/// repaints skip mutex locking and `String`/`Vec`/`PathBuf` cloning whenever status is unchanged.
struct SharedEngineStatus {
    inner: Mutex<EngineStatus>,
    version: AtomicU64,
}

impl SharedEngineStatus {
    fn new() -> Self {
        Self {
            inner: Mutex::new(EngineStatus::default()),
            version: AtomicU64::new(1),
        }
    }

    #[inline]
    fn modify(&self, f: impl FnOnce(&mut EngineStatus)) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard);
        self.version.fetch_add(1, Ordering::Release);
    }

    fn snapshot(&self) -> EngineStatus {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn snapshot_if_changed(&self, last_version: &mut u64) -> Option<EngineStatus> {
        let cur = self.version.load(Ordering::Acquire);
        if cur == *last_version {
            return None;
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *last_version = self.version.load(Ordering::Acquire);
        Some(guard.clone())
    }
}

enum EngineCmd {
    SaveReplay {
        reply: Option<mpsc::SyncSender<Result<PathBuf>>>,
    },
    ToggleDirectRecording {
        reply: Option<mpsc::SyncSender<bool>>,
    },
    Stop,
}

struct RunningSession {
    cmd_tx: mpsc::Sender<EngineCmd>,
    stop_flag: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// Managed replay recording engine controlling DXGI capture, D3D11 NV12 conversion,
/// hardware video MFT, WASAPI + AAC audio workers, PCM mic mixing + Noise Gate, RingBuffer,
/// passthrough replay muxing, and live direct-to-disk recording (`Alt+F9`).
pub struct ReplayEngine {
    session: Mutex<Option<RunningSession>>,
    status: Arc<SharedEngineStatus>,
    mic_controls: Arc<MicRuntimeControls>,
    system_audio_controls: Arc<SystemAudioRuntimeControls>,
    extra_audio_apps: Arc<Mutex<Vec<String>>>,
    save_sound: Arc<Mutex<SaveSoundSettings>>,
    on_saved: Arc<Mutex<Option<SavedCallback>>>,
    on_save_error: Arc<Mutex<Option<SaveErrorCallback>>>,
    is_saving: Arc<AtomicBool>,
    overlay_visible: Arc<AtomicBool>,
    last_save_request: Arc<Mutex<Option<Instant>>>,
    pinned_audio_pid: Option<u32>,
    simulate_reinit_secs: Option<f64>,
}

impl ReplayEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pinned_audio_pid: Option<u32>,
        simulate_reinit_secs: Option<f64>,
        initial_mic_gain: f32,
        initial_noise_gate: f32,
        initial_noise_suppression: bool,
        initial_noise_suppression_strength: f32,
        initial_system_volume: f32,
        initial_audio_offset_ms: i32,
        initial_extra_audio_apps: Vec<String>,
        initial_save_sound: SaveSoundSettings,
    ) -> Self {
        Self {
            session: Mutex::new(None),
            status: Arc::new(SharedEngineStatus::new()),
            mic_controls: Arc::new(MicRuntimeControls::new(
                initial_mic_gain,
                initial_noise_gate,
                initial_noise_suppression,
                initial_noise_suppression_strength,
            )),
            system_audio_controls: Arc::new(SystemAudioRuntimeControls::new(
                initial_system_volume,
                initial_audio_offset_ms,
            )),
            extra_audio_apps: Arc::new(Mutex::new(initial_extra_audio_apps)),
            save_sound: Arc::new(Mutex::new(initial_save_sound)),
            on_saved: Arc::new(Mutex::new(None)),
            on_save_error: Arc::new(Mutex::new(None)),
            is_saving: Arc::new(AtomicBool::new(false)),
            overlay_visible: Arc::new(AtomicBool::new(false)),
            last_save_request: Arc::new(Mutex::new(None)),
            pinned_audio_pid,
            simulate_reinit_secs,
        }
    }

    pub fn overlay_visible_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.overlay_visible)
    }

    pub fn set_extra_audio_apps(&self, apps: Vec<String>) {
        *self
            .extra_audio_apps
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = apps;
    }

    pub fn system_audio_peak(&self) -> f32 {
        self.system_audio_controls.peak()
    }

    pub fn system_audio_session_max_peak(&self) -> f32 {
        self.system_audio_controls.session_max_peak()
    }

    pub fn set_system_volume(&self, volume: f32) {
        self.system_audio_controls.set_volume(volume);
    }

    pub fn set_audio_offset_ms(&self, offset_ms: i32) {
        self.system_audio_controls.set_offset_ms(offset_ms);
    }

    pub fn set_save_sound(&self, settings: SaveSoundSettings) {
        *self
            .save_sound
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = settings;
    }

    pub fn set_on_saved_callback(&self, cb: SavedCallback) {
        *self.on_saved.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    pub fn set_on_save_error_callback(&self, cb: SaveErrorCallback) {
        *self
            .on_save_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    pub fn is_saving(&self) -> bool {
        self.is_saving.load(Ordering::Acquire)
    }

    pub fn mic_peak(&self) -> f32 {
        self.mic_controls.peak()
    }

    pub fn mic_session_max_peak(&self) -> f32 {
        self.mic_controls.session_max_peak()
    }

    pub fn set_mic_gain(&self, gain: f32) {
        self.mic_controls.set_gain(gain);
    }

    pub fn set_mic_noise_gate(&self, threshold: f32) {
        self.mic_controls.set_noise_gate(threshold);
    }

    pub fn set_mic_noise_suppression(&self, enabled: bool) {
        self.mic_controls.set_noise_suppression(enabled);
    }

    pub fn set_mic_noise_suppression_strength(&self, strength: f32) {
        self.mic_controls.set_noise_suppression_strength(strength);
    }

    pub fn is_mic_muted(&self) -> bool {
        self.mic_controls.is_muted()
    }

    pub fn toggle_mic_mute(&self) -> bool {
        let next = !self.mic_controls.is_muted();
        self.mic_controls.set_muted(next);
        info!(mic_muted = next, "Microphone mute toggled");
        next
    }

    pub fn start(&self, config: AppConfig) -> Result<()> {
        let mut session_guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if session_guard.is_some() {
            return Ok(());
        }

        self.mic_controls.set_gain(config.mic_gain);
        self.mic_controls.set_noise_gate(config.mic_noise_gate);
        self.mic_controls
            .set_noise_suppression(config.mic_noise_suppression);
        self.mic_controls
            .set_noise_suppression_strength(config.mic_noise_suppression_strength);
        self.mic_controls.reset_session_peaks();
        self.system_audio_controls.set_volume(config.system_volume);
        self.system_audio_controls
            .set_offset_ms(config.audio_offset_ms);
        self.system_audio_controls.reset_session_peaks();
        self.set_extra_audio_apps(config.extra_audio_apps.clone());
        self.set_save_sound(SaveSoundSettings::from_config(&config));

        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCmd>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<()>>(1);
        let stop_flag = Arc::new(AtomicBool::new(false));

        let status_shared = Arc::clone(&self.status);
        let mic_controls = Arc::clone(&self.mic_controls);
        let system_audio_controls = Arc::clone(&self.system_audio_controls);
        let extra_audio_apps = Arc::clone(&self.extra_audio_apps);
        let save_sound = Arc::clone(&self.save_sound);
        let on_saved = Arc::clone(&self.on_saved);
        let on_save_error = Arc::clone(&self.on_save_error);
        let is_saving = Arc::clone(&self.is_saving);
        let overlay_visible = Arc::clone(&self.overlay_visible);
        let stop_for_thread = Arc::clone(&stop_flag);
        let pinned_pid = self.pinned_audio_pid;
        let simulate_reinit_secs = self.simulate_reinit_secs;

        let thread = thread::Builder::new()
            .name("replay-engine".to_string())
            .spawn(move || {
                run_engine_thread(
                    config,
                    pinned_pid,
                    simulate_reinit_secs,
                    cmd_rx,
                    stop_for_thread,
                    status_shared,
                    mic_controls,
                    system_audio_controls,
                    extra_audio_apps,
                    save_sound,
                    on_saved,
                    on_save_error,
                    is_saving,
                    overlay_visible,
                    init_tx,
                );
            })
            .context("Failed to spawn replay-engine thread")?;

        match init_rx.recv() {
            Ok(Ok(())) => {
                *session_guard = Some(RunningSession {
                    cmd_tx,
                    stop_flag,
                    thread,
                });
                Ok(())
            }
            Ok(Err(err)) => {
                let _ = thread.join();
                self.status.modify(|st| {
                    st.is_recording = false;
                    st.last_error = Some(format!("{err:#}"));
                });
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                let err = anyhow::anyhow!("Replay engine thread exited before completing startup");
                self.status.modify(|st| {
                    st.is_recording = false;
                    st.last_error = Some(format!("{err:#}"));
                });
                Err(err)
            }
        }
    }

    pub fn stop(&self) {
        let running = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(session) = running {
            info!("stop(): signaling stop_flag and sending EngineCmd::Stop");
            session.stop_flag.store(true, Ordering::SeqCst);
            let _ = session.cmd_tx.send(EngineCmd::Stop);
            info!("stop(): joining replay-engine thread");
            let _ = session.thread.join();
            info!("stop(): engine stopped");
        }
        self.is_saving.store(false, Ordering::Release);
        self.status.modify(|st| {
            st.is_recording = false;
            st.is_direct_recording = false;
            st.direct_recording_secs = 0.0;
            st.buffer_ram_mb = 0.0;
            st.buffered_secs = 0.0;
            st.encoded_video_bytes = 0;
            st.capture_warning = None;
            st.process_loopback_pid = None;
            st.process_loopback_name = None;
            st.process_loopback_error = None;
            st.active_extra_audio_apps.clear();
        });
    }

    pub fn restart(&self, new_config: AppConfig) -> Result<()> {
        info!("Restarting ReplayEngine with updated configuration...");
        self.stop();
        self.start(new_config)
    }

    pub fn is_running(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Triggers an asynchronous replay save with a 1.0 s anti-duplicate debounce and re-entry guard.
    /// Returns `true` if the save request was queued, or `false` if debounced / paused / already saving.
    pub fn save_replay(&self) -> bool {
        {
            let mut last = self
                .last_save_request
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ts) = *last {
                if ts.elapsed() < SAVE_REPLAY_DEBOUNCE {
                    info!(
                        elapsed_ms = ts.elapsed().as_millis(),
                        "SaveReplay debounced (ignored duplicate trigger within 1.0 s)"
                    );
                    return false;
                }
            }
            if self.is_saving.load(Ordering::Acquire) {
                info!("SaveReplay ignored because a previous replay save is still finalizing");
                return false;
            }
            *last = Some(Instant::now());
        }

        let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref session) = *guard {
            if let Err(err) = session.cmd_tx.send(EngineCmd::SaveReplay { reply: None }) {
                warn!(?err, "Could not send SaveReplay command to engine");
                if let Some(ref cb) = *self
                    .on_save_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                {
                    cb("Движок записи недоступен".to_string());
                }
                return false;
            }
            true
        } else {
            warn!("Save replay requested while recording is paused");
            if let Some(ref cb) = *self
                .on_save_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
                cb("Запись на паузе — сначала возобновите буфер".to_string());
            }
            false
        }
    }

    /// Toggles direct streaming recording to disk (`Alt+F9`).
    /// Returns `Some(true)` if recording started, `Some(false)` if stopped, or `None` if engine paused.
    pub fn toggle_direct_recording(&self) -> Option<bool> {
        let (tx, rx) = mpsc::sync_channel::<bool>(1);
        {
            let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            let session = guard.as_ref()?;
            session
                .cmd_tx
                .send(EngineCmd::ToggleDirectRecording { reply: Some(tx) })
                .ok()?;
        }
        rx.recv().ok()
    }

    pub fn save_replay_blocking(&self) -> Result<PathBuf> {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<PathBuf>>(1);
        {
            let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            let session = guard
                .as_ref()
                .context("Cannot save replay: ReplayEngine is not running")?;
            session
                .cmd_tx
                .send(EngineCmd::SaveReplay {
                    reply: Some(reply_tx),
                })
                .context("Failed to send SaveReplay command to ReplayEngine")?;
        }
        reply_rx
            .recv()
            .context("ReplayEngine dropped reply channel before completing save")?
    }

    pub fn status(&self) -> EngineStatus {
        self.status.snapshot()
    }

    /// Returns a cloned `EngineStatus` only when its atomic revision counter changed since
    /// `*last_version`, avoiding mutex locks and heap clones on unchanged 60 FPS UI frames.
    pub fn status_if_changed(&self, last_version: &mut u64) -> Option<EngineStatus> {
        self.status.snapshot_if_changed(last_version)
    }
}

impl Drop for ReplayEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Resolves the best Process Loopback `(pid, exe_name)` for the current foreground application
/// in Monitor mode: ignores Windows shell and `rust-replay`, and automatically upgrades to the
/// sibling `AudioSessionStateActive` PID when the foreground app is multi-process (e.g. Chromium
/// browsers, Electron apps, Spotify, or games with separate audio/wrapper processes).
fn resolve_foreground_audio_target() -> Option<(u32, String)> {
    let (win_pid, exe_name) = current_foreground_game_process()?;
    let best_pid = resolve_best_audio_pid_for_window(Some(win_pid), Some(&exe_name))?;
    if best_pid == 0 || best_pid == std::process::id() {
        return None;
    }
    let name = process_exe_name_for_pid(best_pid).unwrap_or(exe_name);
    Some((best_pid, name))
}

/// Unified PID resolver for `CaptureSource::Window` + `AudioModeConfig::ProcessLoopback`.
/// Immediately extracts the target window's PID via `GetWindowThreadProcessId(hwnd)` (or config
/// query) without waiting for any video frame, and automatically resolves the active audio-session
/// PID for multi-process apps (Spotify, Discord, browsers, wrappers) when applicable.
fn resolve_window_audio_target(
    capturer: &mut DesktopCapturer,
    window_query: &str,
) -> Option<(u32, String)> {
    let mut win_pid = capturer.target_window_pid();
    let mut exe_name = win_pid
        .and_then(process_exe_name_for_pid)
        .or_else(|| capturer.target_window_exe_name())
        .or_else(|| extract_exe_from_window_query(window_query).map(|s| s.to_string()));

    if win_pid.is_none() {
        if let Some((pid, exe)) = resolve_window_target_pid(window_query) {
            win_pid = Some(pid);
            if !exe.is_empty() {
                exe_name = Some(exe);
            }
        }
    }

    let best_pid = resolve_best_audio_pid_for_window(win_pid, exe_name.as_deref())?;
    if best_pid == 0 || best_pid == std::process::id() {
        return None;
    }
    let name = process_exe_name_for_pid(best_pid)
        .or(exe_name)
        .unwrap_or_else(|| format!("PID {best_pid}"));
    Some((best_pid, name))
}

/// Detects the foreground process name (e.g. `cs2`, `eldenring`) and sanitizes it for filenames.
/// Returns `"Desktop"` when focused on Windows shell / desktop / rust-replay itself.
pub fn detect_foreground_game_name() -> String {
    let Some(pid) = current_foreground_pid() else {
        return "Desktop".to_string();
    };
    if pid == std::process::id() {
        return "Desktop".to_string();
    }

    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => h,
        Err(_) => return "Desktop".to_string(),
    };

    let mut wide_buf = vec![0u16; 1024];
    let mut size = wide_buf.len() as u32;
    let query_ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(wide_buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(handle);
    }

    if !query_ok || size == 0 {
        return "Desktop".to_string();
    }

    let full_path = String::from_utf16_lossy(&wide_buf[..size as usize]);
    let stem = Path::new(&full_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Desktop");

    let lower = stem.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "explorer"
            | "shellexperiencehost"
            | "searchhost"
            | "startmenuexperiencehost"
            | "applicationframehost"
            | "lockapp"
            | "dwm"
            | "rust-replay"
    ) {
        return "Desktop".to_string();
    }

    sanitize_filename_segment(stem)
}

fn sanitize_filename_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    for ch in raw.chars() {
        if out.len() >= 48 {
            break;
        }
        let forbidden = matches!(
            ch,
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
        ) || ch.is_control();
        if !forbidden {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if trimmed.is_empty() {
        "Desktop".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Exact CFR presentation offset in 100-nanosecond ticks (`round(frame_index * 10_000_000 / fps)`),
/// keeping video strictly constant-frame-rate with zero cumulative drift against WASAPI audio.
#[inline]
fn cfr_offset_100ns(frame_index: u64, fps: u32) -> i64 {
    let fps_u128 = fps.max(1) as u128;
    let num = (frame_index as u128) * 10_000_000u128 + (fps_u128 / 2);
    (num / fps_u128) as i64
}

struct HighResTimer {
    handle: Option<HANDLE>,
}

impl HighResTimer {
    fn new() -> Self {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|err| {
                warn!(
                    ?err,
                    "CREATE_WAITABLE_TIMER_HIGH_RESOLUTION unsupported on this Windows build; falling back to standard waitable timer"
                );
                CreateWaitableTimerExW(None, None, 0, TIMER_ALL_ACCESS.0)
            })
            .ok()
        };
        if handle.is_none() {
            warn!("CreateWaitableTimerExW unavailable; falling back to std::thread::sleep pacing");
        }
        Self { handle }
    }

    /// Pure waitable-timer sleep (zero CPU busy-spin even at 120 FPS): Windows 10/11
    /// `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` wakes within ~0.3-0.5 ms without stealing CPU
    /// cores from high-FPS games like CS2. Safely falls back to standard timer / `thread::sleep`.
    fn sleep_until(&self, target: Instant) {
        let now = Instant::now();
        if target <= now {
            return;
        }
        let sleep_dur = target - now;
        if let Some(handle) = self.handle {
            let due_time: i64 = -((sleep_dur.as_nanos() / 100).max(1) as i64);
            unsafe {
                if SetWaitableTimer(handle, &due_time, 0, None, None, false).is_ok() {
                    let _ = WaitForSingleObject(handle, INFINITE);
                    return;
                }
            }
        }
        thread::sleep(sleep_dur);
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

struct PipelineTelemetry {
    window_start: Instant,
    new_dxgi_frames: u64,
    static_timeout_frames: u64,
    cursor_only_frames: u64,
    cached_nv12_reuses: u64,
    dropped_frames: u64,
    reinit_ticks: u64,
    capture_count: u64,
    capture_sum_ms: f64,
    capture_max_ms: f64,
    convert_count: u64,
    convert_sum_ms: f64,
    convert_max_ms: f64,
}

impl PipelineTelemetry {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            new_dxgi_frames: 0,
            static_timeout_frames: 0,
            cursor_only_frames: 0,
            cached_nv12_reuses: 0,
            dropped_frames: 0,
            reinit_ticks: 0,
            capture_count: 0,
            capture_sum_ms: 0.0,
            capture_max_ms: 0.0,
            convert_count: 0,
            convert_sum_ms: 0.0,
            convert_max_ms: 0.0,
        }
    }

    fn record_capture(&mut self, ms: f64) {
        self.capture_count += 1;
        self.capture_sum_ms += ms;
        if ms > self.capture_max_ms {
            self.capture_max_ms = ms;
        }
    }

    fn record_convert(&mut self, ms: f64) {
        self.convert_count += 1;
        self.convert_sum_ms += ms;
        if ms > self.convert_max_ms {
            self.convert_max_ms = ms;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn maybe_log_and_reset(
        &mut self,
        capturer: &mut DesktopCapturer,
        converter: &GpuConverter,
        target_fps: u32,
        overlay_visible: &AtomicBool,
        rnnoise_status: &'static str,
        enc_telemetry: &Mutex<EncoderThreadTelemetry>,
        force: bool,
    ) {
        let elapsed = self.window_start.elapsed().as_secs_f64();
        if (!force && elapsed < TELEMETRY_LOG_INTERVAL_SECS) || (force && self.capture_count == 0) {
            return;
        }
        let avg_capture_ms = if self.capture_count > 0 {
            self.capture_sum_ms / self.capture_count as f64
        } else {
            0.0
        };
        let avg_convert_ms = if self.convert_count > 0 {
            self.convert_sum_ms / self.convert_count as f64
        } else {
            0.0
        };
        let enc_snap = enc_telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_snapshot();
        let enc_denom = enc_snap.encode_count.max(1) as f64;
        let avg_encode_ms = if enc_snap.encode_count > 0 {
            enc_snap.encode_sum_ms / enc_denom
        } else {
            0.0
        };
        let avg_wait_ms = if enc_snap.encode_count > 0 {
            enc_snap.wait_sum_ms / enc_denom
        } else {
            0.0
        };
        let avg_input_ms = if enc_snap.encode_count > 0 {
            enc_snap.input_sum_ms / enc_denom
        } else {
            0.0
        };
        let avg_output_ms = if enc_snap.encode_count > 0 {
            enc_snap.output_sum_ms / enc_denom
        } else {
            0.0
        };
        let dxgi_access_lost = capturer.take_access_lost_events();
        let (capture_cursor, cursor_drawn, pointer_shape, cursor_src) =
            capturer.take_cursor_diagnostics();
        let cursor_mode = converter.cursor_compositor_mode();
        let frame_interval_ms = 1000.0 / target_fps.max(1) as f64;
        let frame_budget_pct =
            ((avg_capture_ms + avg_convert_ms + avg_input_ms) / frame_interval_ms) * 100.0;
        let effective_fps = enc_snap.encoded_packets as f64 / elapsed.max(0.001);
        let is_overlay_visible = overlay_visible.load(Ordering::Relaxed);

        info!(
            backend = capturer.backend_name(),
            fps = target_fps,
            effective_fps = format_args!("{:.1}", effective_fps),
            window_secs = format_args!("{:.2}", elapsed),
            new_dxgi_frames = self.new_dxgi_frames,
            static_timeout_frames = self.static_timeout_frames,
            cursor_only_frames = self.cursor_only_frames,
            cached_nv12_reuses = self.cached_nv12_reuses,
            dropped_frames = self.dropped_frames,
            reinit_ticks = self.reinit_ticks,
            dxgi_access_lost,
            capture_cursor,
            cursor_src,
            cursor_mode,
            cursor_drawn,
            pointer_shape,
            encoded_packets = enc_snap.encoded_packets,
            src_res = format_args!("{}x{}", capturer.width(), capturer.height()),
            out_res = format_args!("{}x{}", converter.output_width(), converter.output_height()),
            src_fmt = capturer.format_id(),
            overlay_visible = is_overlay_visible,
            rnnoise = rnnoise_status,
            frame_budget_pct = format_args!("{:.1}", frame_budget_pct),
            avg_capture_ms = format_args!("{:.2}", avg_capture_ms),
            max_capture_ms = format_args!("{:.2}", self.capture_max_ms),
            avg_convert_ms = format_args!("{:.2}", avg_convert_ms),
            max_convert_ms = format_args!("{:.2}", self.convert_max_ms),
            avg_encode_ms = format_args!("{:.2}", avg_encode_ms),
            max_encode_ms = format_args!("{:.2}", enc_snap.encode_max_ms),
            avg_wait_ms = format_args!("{:.2}", avg_wait_ms),
            max_wait_ms = format_args!("{:.2}", enc_snap.wait_max_ms),
            avg_input_ms = format_args!("{:.2}", avg_input_ms),
            max_input_ms = format_args!("{:.2}", enc_snap.input_max_ms),
            avg_output_ms = format_args!("{:.2}", avg_output_ms),
            max_output_ms = format_args!("{:.2}", enc_snap.output_max_ms),
            "Pipeline telemetry"
        );

        *self = Self::new();
    }
}

struct EncoderThreadInit {
    codec_name: &'static str,
    codec_short_name: &'static str,
    mft_name: String,
    video_media_type: Arc<SharedVideoMediaType>,
}

const QUALITY_WATCHDOG_WARMUP_SECS: f64 = 2.0;
const QUALITY_WATCHDOG_WINDOW_SECS: f64 = 4.0;
const QUALITY_WATCHDOG_COOLDOWN_SECS: f64 = 10.0;
const QUALITY_WATCHDOG_MAX_INPUT_MS: f64 = 12.0;
const QUALITY_WATCHDOG_MIN_DROPPED: u64 = 3;
const QUALITY_WATCHDOG_STEP: u32 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchdogAction {
    None,
    TryLiveStepDown { from_qvs: u32, to_qvs: u32 },
    ReinitMft { from_qvs: u32, to_qvs: u32 },
}

/// 2-window (`2 × 4.0 s`) hysteresis watchdog for `latency_mode == EncoderLatencyMode::Quality`.
/// Never triggers during healthy capture (e.g. RX 9070 XT `avg_input_ms = 0.13 ms, drops = 0`).
/// If a slower/older GPU stalls (`window_avg_input_ms > 12.0` AND `window_dropped >= 3`):
/// - Window #1 tries a non-disruptive live `ICodecAPI::SetValue(QualityVsSpeed - 15)`.
/// - Window #2 (if overload persists) performs an in-place MFT re-init on `replay-encoder`
///   with a `10.0 s` post-reinit cooldown and latches `at_floor = true` once re-initialized at `35`.
struct QualityWatchdog {
    enabled: bool,
    current_qvs: u32,
    consecutive_overload_windows: u32,
    pending_target_qvs: Option<u32>,
    last_live_set_applied: bool,
    cooldown_remaining_secs: f64,
    at_floor: bool,
}

impl QualityWatchdog {
    fn new(latency_mode: EncoderLatencyMode, initial_qvs: u32) -> Self {
        Self {
            enabled: latency_mode == EncoderLatencyMode::Quality,
            current_qvs: initial_qvs,
            consecutive_overload_windows: 0,
            pending_target_qvs: None,
            last_live_set_applied: false,
            cooldown_remaining_secs: 0.0,
            at_floor: false,
        }
    }

    fn record_live_set_outcome(&mut self, target_qvs: u32, applied: bool) {
        self.last_live_set_applied = applied;
        if applied {
            self.current_qvs = target_qvs;
        }
    }

    fn record_reinit_completed(&mut self, new_qvs: u32) {
        self.current_qvs = new_qvs;
        self.consecutive_overload_windows = 0;
        self.pending_target_qvs = None;
        self.last_live_set_applied = false;
        self.cooldown_remaining_secs = QUALITY_WATCHDOG_COOLDOWN_SECS;
        if new_qvs <= QUALITY_VS_SPEED_FLOOR {
            self.at_floor = true;
        }
    }

    fn evaluate_window(
        &mut self,
        session_elapsed_secs: f64,
        window_secs: f64,
        window_frames: u64,
        window_avg_input_ms: f64,
        window_dropped_frames: u64,
    ) -> WatchdogAction {
        if !self.enabled || self.at_floor {
            return WatchdogAction::None;
        }
        if session_elapsed_secs < QUALITY_WATCHDOG_WARMUP_SECS + QUALITY_WATCHDOG_WINDOW_SECS * 0.5 {
            return WatchdogAction::None;
        }
        // If `window_secs > 6.0` (e.g. capture paused / minimized / Alt-Tab `Reinitializing`
        // starved `frame_rx`), treat the window as a pause rather than real-time overload or
        // cooldown progress.
        if window_secs > QUALITY_WATCHDOG_WINDOW_SECS + 2.0 || window_frames < 60 {
            self.consecutive_overload_windows = 0;
            self.pending_target_qvs = None;
            self.last_live_set_applied = false;
            return WatchdogAction::None;
        }
        if self.cooldown_remaining_secs > 0.0 {
            self.cooldown_remaining_secs = (self.cooldown_remaining_secs - window_secs).max(0.0);
            self.consecutive_overload_windows = 0;
            self.pending_target_qvs = None;
            return WatchdogAction::None;
        }

        let overloaded = window_avg_input_ms > QUALITY_WATCHDOG_MAX_INPUT_MS
            && window_dropped_frames >= QUALITY_WATCHDOG_MIN_DROPPED;

        if !overloaded {
            self.consecutive_overload_windows = 0;
            self.pending_target_qvs = None;
            self.last_live_set_applied = false;
            return WatchdogAction::None;
        }

        self.consecutive_overload_windows = self.consecutive_overload_windows.saturating_add(1);

        if self.consecutive_overload_windows == 1 {
            let target_qvs = self
                .current_qvs
                .saturating_sub(QUALITY_WATCHDOG_STEP)
                .max(QUALITY_VS_SPEED_FLOOR);
            if target_qvs < self.current_qvs {
                self.pending_target_qvs = Some(target_qvs);
                return WatchdogAction::TryLiveStepDown {
                    from_qvs: self.current_qvs,
                    to_qvs: target_qvs,
                };
            }
            // Already at floor value without having done an MFT reinit at floor yet.
            return WatchdogAction::ReinitMft {
                from_qvs: self.current_qvs,
                to_qvs: QUALITY_VS_SPEED_FLOOR,
            };
        }

        // Window #2 consecutively overloaded: escalate to in-place MFT re-initialization.
        let from_qvs = self.current_qvs;
        let to_qvs = if self.last_live_set_applied {
            // Live SetValue succeeded in Window #1 (e.g. 70 -> 55), yet Window #2 STILL overloaded:
            // step down once more on re-init (e.g. 55 -> 40, floored at 35).
            self.current_qvs
                .saturating_sub(QUALITY_WATCHDOG_STEP)
                .max(QUALITY_VS_SPEED_FLOOR)
        } else {
            // Driver latched QualityVsSpeed at stream start and ignored live SetValue:
            // re-init at the target chosen in Window #1 (e.g. 70 -> 55).
            self.pending_target_qvs.unwrap_or_else(|| {
                self.current_qvs
                    .saturating_sub(QUALITY_WATCHDOG_STEP)
                    .max(QUALITY_VS_SPEED_FLOOR)
            })
        };

        WatchdogAction::ReinitMft { from_qvs, to_qvs }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_encoder_thread(
    dxgi_manager: SendDxgiManager,
    enc_config: EncoderConfig,
    frame_rx: crossbeam_channel::Receiver<EncodeFrameJob>,
    ring_buffer: Arc<RingBuffer>,
    live_hub: LivePacketHub,
    enc_telemetry: Arc<Mutex<EncoderThreadTelemetry>>,
    total_packets_produced: Arc<AtomicU64>,
    encoded_video_bytes: Arc<AtomicU64>,
    dropped_encode_frames: Arc<AtomicU64>,
    last_encode_error: Arc<Mutex<Option<String>>>,
) -> Result<(EncoderThreadInit, JoinHandle<()>)> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<EncoderThreadInit>>(1);

    let handle = thread::Builder::new()
        .name("replay-encoder".to_string())
        .spawn(move || {
            let _runtime = match RuntimeGuard::init() {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };

            let mut encoder = match HardwareEncoder::new(&dxgi_manager.0, &enc_config) {
                Ok(enc) => enc,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };

            let initial_mt = match encoder.clone_output_media_type() {
                Ok(mt) => mt,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };

            let shared_mt = Arc::new(SharedVideoMediaType::new(initial_mt));
            let mut last_mt_ver = encoder.output_type_version();

            let _ = ready_tx.send(Ok(EncoderThreadInit {
                codec_name: encoder.codec().name(),
                codec_short_name: encoder.codec().short_name(),
                mft_name: encoder.mft_name().to_string(),
                video_media_type: Arc::clone(&shared_mt),
            }));

            let publish_packets = |packets: &mut Vec<replay_core::EncodedPacket>,
                                   encoder: &mut HardwareEncoder,
                                   last_mt_ver: &mut u64| {
                // Publish refreshed sequence header (av1C / SPS+PPS) as soon as MFT finalizes it.
                let cur_ver = encoder.output_type_version();
                if cur_ver != *last_mt_ver {
                    if let Ok(updated_mt) = encoder.clone_output_media_type() {
                        shared_mt.update(updated_mt);
                        *last_mt_ver = cur_ver;
                    }
                }
                if encoder.has_sequence_header_changed() {
                    if let Some(first_kf) = packets.iter().find(|p| p.is_keyframe) {
                        let _ = encoder.take_sequence_header_changed();
                        warn!(
                            new_idr_pts_100ns = first_kf.pts_100ns,
                            "MFT sequence header changed across QualityVsSpeed reinit; trimming pre-reinit video GOPs to new IDR"
                        );
                        ring_buffer.trim_video_before_pts(first_kf.pts_100ns);
                    }
                }
                let count = packets.len() as u64;
                if count > 0 {
                    total_packets_produced.fetch_add(count, Ordering::Relaxed);
                    let mut err_guard =
                        last_encode_error.lock().unwrap_or_else(|e| e.into_inner());
                    if err_guard.is_some() {
                        *err_guard = None;
                    }
                }
                for pkt in packets.drain(..) {
                    encoded_video_bytes.fetch_add(pkt.data.len() as u64, Ordering::Relaxed);
                    let pkt = Arc::new(pkt);
                    live_hub.send_video(&pkt);
                    ring_buffer.push_video(pkt);
                }
                count
            };

            let enc_session_start = Instant::now();
            let mut watchdog =
                QualityWatchdog::new(encoder.latency_mode(), encoder.current_quality_vs_speed());
            let mut wd_window_start = Instant::now();
            let mut wd_window_frames: u64 = 0;
            let mut wd_window_input_sum_ms: f64 = 0.0;
            let mut wd_prev_dropped: u64 = dropped_encode_frames.load(Ordering::Relaxed);
            let mut pkt_buf: Vec<replay_core::EncodedPacket> = Vec::with_capacity(4);
            let mut consecutive_enc_errors: u32 = 0;
            let mut last_enc_reinit_at: Option<Instant> = None;

            let mut is_async = encoder.is_async();
            loop {
                // Non-blocking event drain for Async MFTs ONLY when frames are still in flight or
                // awaiting an input slot — avoids ~180 idle wakeups/s + COM GetEvent polls when
                // the previous frame already emitted its packet and freed its input token.
                let in_flight = is_async && encoder.has_in_flight_work();
                if in_flight {
                    match encoder.poll_events_into(&mut pkt_buf) {
                        Ok(out_ms) => {
                            let count = publish_packets(&mut pkt_buf, &mut encoder, &mut last_mt_ver);
                            if count > 0 || out_ms > 0.0 {
                                enc_telemetry
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .record_poll_output(out_ms, count);
                            }
                        }
                        Err(err) => {
                            let hr = extract_hresult(&err);
                            let err_msg = format!("{err:#}");
                            *last_encode_error.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(err_msg.clone());
                            consecutive_enc_errors = consecutive_enc_errors.saturating_add(1);
                            warn!(
                                hresult = format_args!("0x{hr:08X}"),
                                consecutive_errors = consecutive_enc_errors,
                                error = %err_msg,
                                "Hardware MFT transient async poll error"
                            );
                        }
                    }
                }

                let job = if is_async {
                    let wait = if encoder.has_in_flight_work() {
                        Duration::from_millis(2)
                    } else {
                        Duration::from_millis(25)
                    };
                    match frame_rx.recv_timeout(wait) {
                        Ok(j) => j,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match frame_rx.recv() {
                        Ok(j) => j,
                        Err(_) => break,
                    }
                };

                let enc_res = encoder.encode_frame_timed_into(
                    &job.texture.0,
                    job.pts_100ns,
                    job.duration_100ns,
                    &mut pkt_buf,
                );

                match enc_res {
                    Ok(timings) => {
                        consecutive_enc_errors = 0;
                        let count = publish_packets(&mut pkt_buf, &mut encoder, &mut last_mt_ver);
                        enc_telemetry
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .record(timings, count);
                        wd_window_frames += 1;
                        wd_window_input_sum_ms += timings.wait_event_ms + timings.process_input_ms;
                    }
                    Err(err) => {
                        let hr = extract_hresult(&err);
                        consecutive_enc_errors = consecutive_enc_errors.saturating_add(1);
                        enc_telemetry
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .record(EncodeFrameTimings::default(), 0);
                        let err_msg = format!("{err:#}");
                        *last_encode_error.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(err_msg.clone());
                        warn!(
                            hresult = format_args!("0x{hr:08X}"),
                            consecutive_errors = consecutive_enc_errors,
                            device_lost = encoder.is_device_lost(),
                            error = %err_msg,
                            "Hardware MFT transient encode error; skipping frame"
                        );

                        // Recover NVENC/AMF MFT automatically after repeated MF_E_*/E_FAIL errors
                        // during fullscreen Alt-Tab without terminating the process.
                        let should_reinit =
                            (consecutive_enc_errors >= 5 || encoder.is_device_lost())
                                && last_enc_reinit_at
                                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
                        if should_reinit {
                            last_enc_reinit_at = Some(Instant::now());
                            let qvs = encoder.current_quality_vs_speed();
                            warn!(
                                mft = %encoder.mft_name(),
                                hresult = format_args!("0x{hr:08X}"),
                                consecutive_errors = consecutive_enc_errors,
                                "Reinitializing capture/encoder: reason=encoder_mft_error, src_res={}x{} -> {}x{}, hresult=0x{:08X}",
                                enc_config.width,
                                enc_config.height,
                                enc_config.width,
                                enc_config.height,
                                hr
                            );
                            // Brief settle window so NVIDIA/DWM finishes fullscreen transition
                            // before recreating the hardware MFT.
                            thread::sleep(Duration::from_millis(250));
                            while frame_rx.try_recv().is_ok() {}
                            match encoder.reinit_with_quality_vs_speed(&dxgi_manager.0, qvs) {
                                Ok(_) => {
                                    is_async = encoder.is_async();
                                    consecutive_enc_errors = 0;
                                    info!(
                                        mft = %encoder.mft_name(),
                                        qvs,
                                        "Hardware MFT recovered cleanly after Alt-Tab/transient error"
                                    );
                                }
                                Err(reinit_err) => {
                                    let reinit_hr = extract_hresult(&reinit_err);
                                    warn!(
                                        hresult = format_args!("0x{reinit_hr:08X}"),
                                        error = %format!("{reinit_err:#}"),
                                        "Hardware MFT recovery reinit failed; will retry after 3s cooldown"
                                    );
                                }
                            }
                        }
                    }
                }

                // Evaluate 4.0-second QualityVsSpeed watchdog window (active only in Quality mode).
                let wd_elapsed = wd_window_start.elapsed().as_secs_f64();
                if wd_elapsed >= QUALITY_WATCHDOG_WINDOW_SECS {
                    let cur_dropped = dropped_encode_frames.load(Ordering::Relaxed);
                    let window_dropped = cur_dropped.saturating_sub(wd_prev_dropped);
                    let window_avg_input_ms = if wd_window_frames > 0 {
                        wd_window_input_sum_ms / wd_window_frames as f64
                    } else {
                        0.0
                    };

                    match watchdog.evaluate_window(
                        enc_session_start.elapsed().as_secs_f64(),
                        wd_elapsed,
                        wd_window_frames,
                        window_avg_input_ms,
                        window_dropped,
                    ) {
                        WatchdogAction::None => {}
                        WatchdogAction::TryLiveStepDown { from_qvs, to_qvs } => {
                            let applied = encoder.try_set_quality_vs_speed_live(to_qvs);
                            watchdog.record_live_set_outcome(to_qvs, applied);
                            warn!(
                                mft = %encoder.mft_name(),
                                stage = "live-setvalue",
                                from_qvs,
                                to_qvs,
                                applied,
                                window_avg_input_ms = format_args!("{:.2}", window_avg_input_ms),
                                window_dropped,
                                "Quality watchdog detected real-time MFT overload (window #1); stepping down QualityVsSpeed"
                            );
                        }
                        WatchdogAction::ReinitMft { from_qvs, to_qvs } => {
                            warn!(
                                mft = %encoder.mft_name(),
                                stage = "mft-reinit",
                                from_qvs,
                                to_qvs,
                                window_avg_input_ms = format_args!("{:.2}", window_avg_input_ms),
                                window_dropped,
                                "Quality watchdog detected persistent MFT overload (window #2); reinitializing MFT in-place"
                            );
                            match encoder.reinit_with_quality_vs_speed(&dxgi_manager.0, to_qvs) {
                                Ok(flushed_pkts) => {
                                    // Push packets drained from the OLD MFT directly without touching
                                    // `shared_mt` or consuming the NEW MFT's sequence-header flag.
                                    let flushed_count = flushed_pkts.len() as u64;
                                    if flushed_count > 0 {
                                        total_packets_produced
                                            .fetch_add(flushed_count, Ordering::Relaxed);
                                        for pkt in flushed_pkts {
                                            encoded_video_bytes.fetch_add(
                                                pkt.data.len() as u64,
                                                Ordering::Relaxed,
                                            );
                                            let pkt = Arc::new(pkt);
                                            live_hub.send_video(&pkt);
                                            ring_buffer.push_video(pkt);
                                        }
                                    }
                                    is_async = encoder.is_async();
                                    watchdog.record_reinit_completed(
                                        encoder.current_quality_vs_speed(),
                                    );

                                    // Drain stale pre-reinit backlog from `frame_rx`, keeping ONLY
                                    // the freshest captured frame with its original monotonic
                                    // `pts_100ns` so encoding resumes with an immediate IDR keyframe
                                    // and zero A/V timestamp drift!
                                    let mut freshest_job: Option<EncodeFrameJob> = None;
                                    while let Ok(pending_job) = frame_rx.try_recv() {
                                        freshest_job = Some(pending_job);
                                    }
                                    if let Some(fresh) = freshest_job {
                                        if let Ok(timings) = encoder.encode_frame_timed_into(
                                            &fresh.texture.0,
                                            fresh.pts_100ns,
                                            fresh.duration_100ns,
                                            &mut pkt_buf,
                                        ) {
                                            let count = publish_packets(
                                                &mut pkt_buf,
                                                &mut encoder,
                                                &mut last_mt_ver,
                                            );
                                            enc_telemetry
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .record(timings, count);
                                        }
                                    }
                                }
                                Err(err) => {
                                    warn!(
                                        error = %format!("{err:#}"),
                                        to_qvs,
                                        "In-place QualityVsSpeed MFT reinit failed; arming cooldown to preserve session"
                                    );
                                    watchdog.record_reinit_completed(to_qvs);
                                }
                            }
                        }
                    }

                    wd_window_start = Instant::now();
                    wd_window_frames = 0;
                    wd_window_input_sum_ms = 0.0;
                    wd_prev_dropped = dropped_encode_frames.load(Ordering::Relaxed);
                }
            }

            if let Ok(drained) = encoder.drain() {
                let count = drained.len() as u64;
                if count > 0 {
                    total_packets_produced.fetch_add(count, Ordering::Relaxed);
                }
                for pkt in drained {
                    encoded_video_bytes.fetch_add(pkt.data.len() as u64, Ordering::Relaxed);
                    let pkt = Arc::new(pkt);
                    live_hub.send_video(&pkt);
                    ring_buffer.push_video(pkt);
                }
            }
            drop(encoder);
            drop(dxgi_manager);
        })
        .context("Failed to spawn replay-encoder thread")?;

    match ready_rx.recv() {
        Ok(Ok(info)) => Ok((info, handle)),
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => {
            let _ = handle.join();
            Err(anyhow::anyhow!(
                "replay-encoder thread exited before completing initialization"
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_engine_thread(
    config: AppConfig,
    pinned_audio_pid: Option<u32>,
    simulate_reinit_secs: Option<f64>,
    cmd_rx: mpsc::Receiver<EngineCmd>,
    stop_flag: Arc<AtomicBool>,
    status_shared: Arc<SharedEngineStatus>,
    mic_controls: Arc<MicRuntimeControls>,
    system_audio_controls: Arc<SystemAudioRuntimeControls>,
    extra_audio_apps: Arc<Mutex<Vec<String>>>,
    save_sound: Arc<Mutex<SaveSoundSettings>>,
    on_saved: Arc<Mutex<Option<SavedCallback>>>,
    on_save_error: Arc<Mutex<Option<SaveErrorCallback>>>,
    is_saving: Arc<AtomicBool>,
    overlay_visible: Arc<AtomicBool>,
    init_tx: mpsc::SyncSender<Result<()>>,
) {
    let _runtime = match RuntimeGuard::init() {
        Ok(rt) => rt,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    if let Err(err) = run_session_inner(
        config,
        pinned_audio_pid,
        simulate_reinit_secs,
        cmd_rx,
        stop_flag,
        status_shared,
        mic_controls,
        system_audio_controls,
        extra_audio_apps,
        save_sound,
        on_saved,
        on_save_error,
        is_saving,
        overlay_visible,
        init_tx,
    ) {
        error!(error = %err, "ReplayEngine session terminated with error");
    }

    info!("ReplayEngine thread released all COM & Media Foundation resources cleanly.");
}

#[allow(clippy::too_many_arguments)]
fn run_session_inner(
    config: AppConfig,
    pinned_audio_pid: Option<u32>,
    simulate_reinit_secs: Option<f64>,
    cmd_rx: mpsc::Receiver<EngineCmd>,
    stop_flag: Arc<AtomicBool>,
    status_shared: Arc<SharedEngineStatus>,
    mic_controls: Arc<MicRuntimeControls>,
    system_audio_controls: Arc<SystemAudioRuntimeControls>,
    extra_audio_apps: Arc<Mutex<Vec<String>>>,
    save_sound: Arc<Mutex<SaveSoundSettings>>,
    on_saved: Arc<Mutex<Option<SavedCallback>>>,
    on_save_error: Arc<Mutex<Option<SaveErrorCallback>>>,
    is_saving: Arc<AtomicBool>,
    overlay_visible: Arc<AtomicBool>,
    init_tx: mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    let target_fps = config.fps.max(30);
    let root_output_dir = config.resolved_output_dir();
    let buffer_duration = Duration::from_secs(config.buffer_secs as u64);

    let ring_buffer = Arc::new(RingBuffer::new(buffer_duration));
    let live_hub = LivePacketHub::new();
    let enc_telemetry = Arc::new(Mutex::new(EncoderThreadTelemetry::default()));
    let total_video_packets = Arc::new(AtomicU64::new(0));
    let encoded_video_bytes = Arc::new(AtomicU64::new(0));
    let dropped_encode_frames = Arc::new(AtomicU64::new(0));
    let last_encode_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let (frame_tx, frame_rx) = bounded::<EncodeFrameJob>(4);

    let init_res = (|| -> Result<(
        GraphicsContext,
        DesktopCapturer,
        GpuConverter,
        EncoderThreadInit,
        JoinHandle<()>,
        HighResTimer,
    )> {
        let gfx = GraphicsContext::new()?;
        info!(gpu = %gfx.adapter_name, "Graphics context ready");

        let capturer = DesktopCapturer::new(
            gfx.device.clone(),
            gfx.context.clone(),
            &config.capture_source,
            config.capture_backend,
            config.capture_cursor,
        )?;
        let (out_w, out_h) = config
            .output_resolution
            .resolve(capturer.width(), capturer.height());
        let converter = GpuConverter::new(
            gfx.device.clone(),
            gfx.context.clone(),
            capturer.width(),
            capturer.height(),
            out_w,
            out_h,
            target_fps,
            config.color_range,
            config.scale_mode,
        )?;

        let enc_config = EncoderConfig::from_app_settings(
            converter.output_width(),
            converter.output_height(),
            target_fps,
            config.bitrate_mbps,
            config.gop_secs,
            config.rate_control,
            config.quality_qp,
            config.color_range,
            config.latency_mode,
            config.codec,
        )
        .with_gpu_adapter(gfx.vendor_id, gfx.adapter_name.clone());
        let (enc_info, encoder_thread) = spawn_encoder_thread(
            SendDxgiManager(gfx.dxgi_manager.clone()),
            enc_config,
            frame_rx,
            Arc::clone(&ring_buffer),
            live_hub.clone(),
            Arc::clone(&enc_telemetry),
            Arc::clone(&total_video_packets),
            Arc::clone(&encoded_video_bytes),
            Arc::clone(&dropped_encode_frames),
            Arc::clone(&last_encode_error),
        )?;
        let timer = HighResTimer::new();
        Ok((gfx, capturer, converter, enc_info, encoder_thread, timer))
    })();

    let (gfx, mut capturer, mut converter, enc_info, encoder_thread, timer) = match init_res {
        Ok(v) => v,
        Err(err) => {
            let _ = init_tx.send(Err(anyhow::anyhow!("{err:#}")));
            return Err(err);
        }
    };

    let mut frame_tx_opt = Some(frame_tx);
    let session_start = Instant::now();
    let self_pid = std::process::id();

    let window_capture_query: Option<&str> = match &config.capture_source {
        CaptureSource::Window { title_or_exe } => Some(title_or_exe.as_str()),
        CaptureSource::Monitor => None,
    };
    let is_window_capture = window_capture_query.is_some();
    let dynamic_process_mode =
        config.audio_mode == AudioModeConfig::ProcessLoopback && pinned_audio_pid.is_none();

    let mix_mic_into_track1 =
        config.mic_enabled && !config.mic_separate_track && config.audio_mode != AudioModeConfig::Off;

    let mic_audio_stop = Arc::new(AtomicBool::new(false));
    let mut mic_mixer_worker: Option<MicMixerWorker> = None;
    let mut mic_separate_worker: Option<AudioCaptureWorker> = None;
    let mut shared_mic_pcm: Option<SharedMicPcm> = None;

    if mix_mic_into_track1 {
        let pcm_buf = SharedMicPcm::new();
        if let Some(worker) = spawn_mic_mixer_worker(
            config.mic_device_id.clone(),
            Arc::clone(&mic_controls),
            pcm_buf.clone(),
            Arc::clone(&mic_audio_stop),
        ) {
            mic_mixer_worker = Some(worker);
            shared_mic_pcm = Some(pcm_buf);
        }
    }

    let mut initial_process_name: Option<String> = None;
    let initial_audio_mode = match config.audio_mode {
        AudioModeConfig::SystemLoopback => AudioMode::SystemLoopback {
            device_id: config.output_device_id.clone(),
        },
        AudioModeConfig::Off => AudioMode::Off,
        AudioModeConfig::ProcessLoopback => {
            let pid = if let Some(pinned) = pinned_audio_pid {
                initial_process_name = process_exe_name_for_pid(pinned);
                Some(pinned)
            } else if let Some(query) = window_capture_query {
                // Unified Window Capture PID resolution at startup/restart (before any video frame):
                // extracts live PID directly via GetWindowThreadProcessId(hwnd) / config query,
                // and upgrades to the active audio-session PID for multi-process apps.
                if let Some((p, name)) = resolve_window_audio_target(&mut capturer, query) {
                    info!(
                        window_query = %query,
                        target_pid = p,
                        process = %name,
                        "Resolved initial Process Loopback target directly for Window Capture"
                    );
                    initial_process_name = Some(name);
                    Some(p)
                } else {
                    info!(
                        window_query = %query,
                        "Target window not open yet at startup; Process Loopback will attach automatically once window appears"
                    );
                    None
                }
            } else {
                // In Monitor mode, attach only to a real application/game (never rust-replay or shell),
                // resolving the active audio-session PID for multi-process apps (browsers, Electron, games).
                if let Some((p, name)) = resolve_foreground_audio_target() {
                    info!(
                        target_pid = p,
                        process = %name,
                        "Resolved initial Process Loopback target for foreground application"
                    );
                    initial_process_name = Some(name);
                    Some(p)
                } else {
                    None
                }
            };
            AudioMode::ProcessLoopback { target_pid: pid }
        }
    };

    let mut game_audio_stop = Arc::new(AtomicBool::new(false));
    let mut initial_process_error: Option<String> = None;
    let extra_apps_mixer = if config.audio_mode == AudioModeConfig::ProcessLoopback {
        Some(ExtraAppsMixer::new())
    } else {
        None
    };
    let mut extra_app_workers: Vec<ExtraAppLoopbackWorker> = Vec::new();
    let mut extra_app_cooldowns: HashMap<String, Instant> = HashMap::new();
    let mut extra_app_waiting_logged: HashSet<String> = HashSet::new();

    // Retry Track 1 audio startup briefly on transient cold-boot errors so neither game audio nor
    // mixed-in microphone ever stay permanently dead.
    let (mut game_audio_worker, mut current_process_pid, mut current_process_name) = {
        let mut spawn_result = None;
        for attempt in 1..=3 {
            game_audio_stop = Arc::new(AtomicBool::new(false));
            match spawn_game_audio_worker(
                initial_audio_mode.clone(),
                config.audio_bitrate_kbps,
                session_start,
                Arc::clone(&ring_buffer),
                live_hub.clone(),
                shared_mic_pcm.clone(),
                extra_apps_mixer.clone(),
                Arc::clone(&system_audio_controls),
                Arc::clone(&game_audio_stop),
            ) {
                Ok(ok) => {
                    spawn_result = Some(Ok(ok));
                    break;
                }
                Err(err) => {
                    if attempt < 3 && config.audio_mode != AudioModeConfig::ProcessLoopback {
                        warn!(
                            attempt,
                            error = %err,
                            "Audio Track 1 startup transient failure; retrying in 300ms..."
                        );
                        thread::sleep(Duration::from_millis(300));
                    } else {
                        spawn_result = Some(Err(err));
                        break;
                    }
                }
            }
        }
        match spawn_result.unwrap_or_else(|| Err(anyhow::anyhow!("Audio Track 1 did not initialize")))
        {
            Ok(Some((w, pid))) => {
                let name = pid.and_then(|p| {
                    initial_process_name
                        .clone()
                        .or_else(|| process_exe_name_for_pid(p))
                });
                (Some(w), pid, name)
            }
            Ok(None) => (None, None, None),
            Err(err) => {
                warn!(
                    error = %err,
                    process = ?initial_process_name,
                    "Audio Track 1 initial startup failed (e.g. Audiosrv initializing after boot or virtual mixer); keeping fallback mixer active"
                );
                if config.audio_mode == AudioModeConfig::ProcessLoopback {
                    initial_process_error = Some(format!("{err:#}"));
                    game_audio_stop = Arc::new(AtomicBool::new(false));
                    let idle_worker = spawn_process_loopback_idle_worker(
                        config.audio_bitrate_kbps,
                        session_start,
                        Arc::clone(&ring_buffer),
                        live_hub.clone(),
                        shared_mic_pcm.clone(),
                        extra_apps_mixer.clone(),
                        Arc::clone(&system_audio_controls),
                        Arc::clone(&game_audio_stop),
                    )
                    .ok();
                    (idle_worker, None, None)
                } else {
                    (None, None, None)
                }
            }
        }
    };

    // If Track 1 failed to spawn in mixed-mic mode, rescue the microphone by promoting it to a
    // standalone AAC Track 1 worker instead of letting `mic_mixer_worker` feed a dead queue!
    if config.mic_enabled && mix_mic_into_track1 && game_audio_worker.is_none() {
        warn!(
            "Track 1 system audio worker failed to start; promoting microphone to standalone Track 1 AAC worker so voice still records"
        );
        if let Some(mut old_mix) = mic_mixer_worker.take() {
            old_mix.stop_and_join();
        }
        shared_mic_pcm = None;
        mic_audio_stop.store(false, Ordering::SeqCst);
        game_audio_worker = spawn_mic_separate_worker(
            AudioTrack::GameSystem,
            config.mic_device_id.clone(),
            config.audio_bitrate_kbps,
            Arc::clone(&mic_controls),
            Arc::clone(&system_audio_controls),
            session_start,
            Arc::clone(&ring_buffer),
            live_hub.clone(),
            Arc::clone(&mic_audio_stop),
        );
    }

    if config.mic_enabled && !mix_mic_into_track1 {
        // Keep microphone on Track 2 whenever Track 1 audio is enabled (even if Process Loopback
        // is waiting for the target window to open), so game audio can attach to Track 1 later.
        let track = if config.audio_mode != AudioModeConfig::Off || game_audio_worker.is_some() {
            AudioTrack::Microphone
        } else {
            AudioTrack::GameSystem
        };
        let worker = spawn_mic_separate_worker(
            track,
            config.mic_device_id.clone(),
            config.audio_bitrate_kbps,
            Arc::clone(&mic_controls),
            Arc::clone(&system_audio_controls),
            session_start,
            Arc::clone(&ring_buffer),
            live_hub.clone(),
            Arc::clone(&mic_audio_stop),
        );
        if track == AudioTrack::GameSystem {
            game_audio_worker = worker;
        } else {
            mic_separate_worker = worker;
        }
    }

    let mic_active = mic_mixer_worker.is_some()
        || mic_separate_worker.is_some()
        || (config.mic_enabled && config.audio_mode == AudioModeConfig::Off && game_audio_worker.is_some());

    {
        status_shared.modify(|st| {
            st.is_recording = true;
            st.is_direct_recording = false;
            st.direct_recording_secs = 0.0;
            st.active_codec = enc_info.codec_short_name.to_string();
            st.capture_backend = capturer.backend_name().to_string();
            st.resolution = (converter.output_width(), converter.output_height());
            st.fps = target_fps;
            st.buffer_ram_mb = 0.0;
            st.buffered_secs = 0.0;
            st.encoded_video_bytes = 0;
            st.capture_warning = None;
            st.last_error = None;
            st.audio_track1_active = game_audio_worker.is_some();
            st.mic_active = mic_active;
            st.mic_mixed_into_track1 = mic_mixer_worker.is_some();
            st.process_loopback_pid = current_process_pid;
            st.process_loopback_name = current_process_name.clone();
            st.process_loopback_error = initial_process_error;
            st.active_extra_audio_apps.clear();
            st.window_capture_waiting = capturer.is_window_waiting();
        });
    }
    let _ = init_tx.send(Ok(()));

    info!(
        capture_backend = capturer.backend_name(),
        capture_cursor = config.capture_cursor,
        codec = enc_info.codec_name,
        mft = %enc_info.mft_name,
        width = converter.output_width(),
        height = converter.output_height(),
        fps = target_fps,
        bitrate_mbps = config.bitrate_mbps,
        buffer_secs = config.buffer_secs,
        audio_mode = ?config.audio_mode,
        mic_active,
        mic_mixed_into_track1 = mic_mixer_worker.is_some(),
        mic_rnnoise = config.mic_noise_suppression,
        mic_rnnoise_strength = format_args!("{:.0}%", config.mic_noise_suppression_strength * 100.0),
        mic_noise_gate = config.mic_noise_gate,
        "ReplayEngine capture loop started"
    );

    let frame_interval = Duration::from_secs_f64(1.0 / target_fps as f64);
    let frame_duration_hns: i64 = 10_000_000 / target_fps as i64;
    let mut video_origin_hns: Option<i64> = None;
    let mut frame_index: u64 = 0;
    let mut next_tick = Instant::now();
    let mut last_telemetry_update = Instant::now();
    let mut pipeline_telemetry = PipelineTelemetry::new();
    let mut last_fg_check = Instant::now();
    let mut last_extra_apps_check = Instant::now() - Duration::from_secs(2);
    let mut was_window_waiting = capturer.is_window_waiting();
    let mut total_captured_new_frames: u64 = 0;
    let mut last_capture_err_log: Option<Instant> = None;
    let mut last_resync_log: Option<Instant> = None;
    let mut failed_pid_cooldown: Option<(u32, Instant)> = None;
    let mut active_muxers: Vec<JoinHandle<Result<PathBuf>>> = Vec::new();
    let mut live_recorder: Option<LiveMp4Recorder> = None;

    while !stop_flag.load(Ordering::SeqCst) {
        let mut should_break = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                EngineCmd::Stop => {
                    should_break = true;
                    break;
                }
                EngineCmd::SaveReplay { reply } => {
                    let game_name = capturer
                        .target_window_exe_stem()
                        .map(|s| sanitize_filename_segment(&s))
                        .unwrap_or_else(detect_foreground_game_name);
                    let save_opts = SaveOptions {
                        root_output_dir: root_output_dir.clone(),
                        game_name,
                        sort_by_game_folder: config.sort_by_game_folder,
                        max_folder_gb: config.max_folder_gb,
                    };
                    dispatch_save(
                        &ring_buffer,
                        &enc_info.video_media_type,
                        game_audio_worker.as_ref(),
                        mic_separate_worker.as_ref(),
                        save_opts,
                        &save_sound,
                        &status_shared,
                        &on_saved,
                        &on_save_error,
                        &is_saving,
                        reply,
                        &mut active_muxers,
                    );
                }
                EngineCmd::ToggleDirectRecording { reply } => {
                    let started = if let Some(rec) = live_recorder.take() {
                        finish_live_recording(
                            rec,
                            &live_hub,
                            &save_sound,
                            &status_shared,
                            &on_saved,
                            &on_save_error,
                        );
                        false
                    } else {
                        let game_name = capturer
                            .target_window_exe_stem()
                            .map(|s| sanitize_filename_segment(&s))
                            .unwrap_or_else(detect_foreground_game_name);
                        match start_live_recording(
                            &enc_info.video_media_type,
                            game_audio_worker.as_ref(),
                            mic_separate_worker.as_ref(),
                            SaveOptions {
                                root_output_dir: root_output_dir.clone(),
                                game_name,
                                sort_by_game_folder: config.sort_by_game_folder,
                                max_folder_gb: config.max_folder_gb,
                            },
                            &live_hub,
                            &status_shared,
                        ) {
                            Ok(rec) => {
                                live_recorder = Some(rec);
                                true
                            }
                            Err(err) => {
                                error!(error = %err, "Failed to start direct recording");
                                let msg = format!("{err:#}");
                                status_shared.modify(|st| {
                                    st.last_error = Some(msg.clone());
                                });
                                if let Some(ref cb) = *on_save_error
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                {
                                    cb(msg);
                                }
                                false
                            }
                        }
                    };
                    if let Some(tx) = reply {
                        let _ = tx.send(started);
                    }
                }
            }
        }
        if should_break || stop_flag.load(Ordering::SeqCst) {
            break;
        }

        reap_finished_muxers(&mut active_muxers);

        let window_just_appeared = if is_window_capture {
            let now_waiting = capturer.is_window_waiting();
            let appeared = was_window_waiting && !now_waiting;
            was_window_waiting = now_waiting;
            appeared
        } else {
            false
        };

        let fg_poll_interval = if is_window_capture && capturer.is_window_waiting() {
            Duration::from_secs(1)
        } else {
            Duration::from_millis(250)
        };

        if dynamic_process_mode
            && (window_just_appeared || last_fg_check.elapsed() >= fg_poll_interval)
        {
            last_fg_check = Instant::now();
            let desired: Option<(u32, String)> = if let Some(query) = window_capture_query {
                // Keep Process Loopback strictly bound to the captured window's live PID even
                // across Alt-Tab, cold boot deferred launch, minimize/reopen, or multi-process audio spawn.
                resolve_window_audio_target(&mut capturer, query)
            } else {
                // Monitor mode: ignore shell/system windows and rust-replay itself so Alt-Tab
                // or opening the overlay never detaches game audio, while upgrading to the active
                // audio-session PID for multi-process apps (browsers, Electron, game wrappers).
                resolve_foreground_audio_target()
            };

            if let Some((target_pid, target_name)) = desired {
                let on_cooldown = failed_pid_cooldown
                    .is_some_and(|(fp, ts)| fp == target_pid && ts.elapsed() < Duration::from_secs(2));
                if target_pid != self_pid
                    && (Some(target_pid) != current_process_pid || game_audio_worker.is_none())
                    && !on_cooldown
                {
                    info!(
                        old_pid = ?current_process_pid,
                        old_process = ?current_process_name,
                        new_pid = target_pid,
                        new_process = %target_name,
                        window_locked = is_window_capture,
                        "Switching WASAPI Process Loopback to active game/application (without restarting video or RingBuffer)"
                    );
                    if let Some(mut old_worker) = game_audio_worker.take() {
                        old_worker.stop_and_join();
                    }
                    // Prevent double volume if the newly focused game is also in `extra_app_workers`.
                    if let Some(ref mixer) = extra_apps_mixer {
                        let mut i = 0;
                        while i < extra_app_workers.len() {
                            if extra_app_workers[i].pid == target_pid
                                || extra_app_workers[i]
                                    .exe_name
                                    .eq_ignore_ascii_case(&target_name)
                            {
                                let mut dup = extra_app_workers.swap_remove(i);
                                mixer.unregister_pid(dup.pid);
                                dup.stop_and_join();
                            } else {
                                i += 1;
                            }
                        }
                    }
                    system_audio_controls.reset_peak();
                    game_audio_stop = Arc::new(AtomicBool::new(false));
                    let mut attach_error: Option<String> = None;
                    match spawn_process_loopback_worker(
                        target_pid,
                        config.audio_bitrate_kbps,
                        session_start,
                        Arc::clone(&ring_buffer),
                        live_hub.clone(),
                        shared_mic_pcm.clone(),
                        extra_apps_mixer.clone(),
                        Arc::clone(&system_audio_controls),
                        Arc::clone(&game_audio_stop),
                    ) {
                        Ok(new_worker) => {
                            game_audio_worker = Some(new_worker);
                            current_process_pid = Some(target_pid);
                            current_process_name = Some(target_name);
                            failed_pid_cooldown = None;
                        }
                        Err(err) => {
                            warn!(
                                pid = target_pid,
                                process = %target_name,
                                error = %err,
                                "WASAPI Process Loopback activation failed for process (if using a virtual mixer/equalizer such as SteelSeries Sonar or Equalizer APO, switch audio mode to System Loopback)"
                            );
                            current_process_pid = None;
                            current_process_name = None;
                            failed_pid_cooldown = Some((target_pid, Instant::now()));
                            attach_error = Some(format!("{target_name}: {err:#}"));
                            // Keep Track 1 idle AAC mixer alive so extra_audio_apps & mic never drop out.
                            game_audio_stop = Arc::new(AtomicBool::new(false));
                            game_audio_worker = spawn_process_loopback_idle_worker(
                                config.audio_bitrate_kbps,
                                session_start,
                                Arc::clone(&ring_buffer),
                                live_hub.clone(),
                                shared_mic_pcm.clone(),
                                extra_apps_mixer.clone(),
                                Arc::clone(&system_audio_controls),
                                Arc::clone(&game_audio_stop),
                            )
                            .ok();
                        }
                    }
                    status_shared.modify(|st| {
                        st.audio_track1_active = game_audio_worker.is_some();
                        st.process_loopback_pid = current_process_pid;
                        st.process_loopback_name = current_process_name.clone();
                        st.process_loopback_error = attach_error;
                    });
                }
            } else if let Some(active_pid) = current_process_pid {
                // Keep capturing across Alt-Tab / temporary window minimize or HWND recreation
                // as long as the attached game process itself is still alive.
                let should_detach = !is_process_alive(active_pid);
                if should_detach {
                    info!(
                        old_pid = active_pid,
                        old_process = ?current_process_name,
                        "Tracked game/window process exited — switching Track 1 to idle Process Loopback mixer (keeping extra apps & mic active)"
                    );
                    if let Some(mut old_worker) = game_audio_worker.take() {
                        old_worker.stop_and_join();
                    }
                    system_audio_controls.reset_peak();
                    current_process_pid = None;
                    current_process_name = None;
                    game_audio_stop = Arc::new(AtomicBool::new(false));
                    game_audio_worker = spawn_process_loopback_idle_worker(
                        config.audio_bitrate_kbps,
                        session_start,
                        Arc::clone(&ring_buffer),
                        live_hub.clone(),
                        shared_mic_pcm.clone(),
                        extra_apps_mixer.clone(),
                        Arc::clone(&system_audio_controls),
                        Arc::clone(&game_audio_stop),
                    )
                    .ok();
                    status_shared.modify(|st| {
                        st.audio_track1_active = game_audio_worker.is_some();
                        st.process_loopback_pid = None;
                        st.process_loopback_name = None;
                        st.process_loopback_error = None;
                    });
                }
            }
        }

        // Reconcile per-app Process Loopback workers for user-selected extra apps
        // (e.g. Discord.exe, Spotify.exe, serein.exe) every 1.5 seconds via a single batched
        // `IAudioSessionManager2` scan so apps launched after Windows boot attach automatically!
        if let Some(ref mixer) = extra_apps_mixer {
            if last_extra_apps_check.elapsed() >= Duration::from_millis(1500) {
                last_extra_apps_check = Instant::now();
                let desired_exes = extra_audio_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();

                // Drop waiting-log entries for apps the user unchecked.
                extra_app_waiting_logged.retain(|k| {
                    desired_exes
                        .iter()
                        .any(|e| e.eq_ignore_ascii_case(k))
                });

                // 1. Stop workers that were unchecked, exited, or match the active game PID.
                let mut i = 0;
                while i < extra_app_workers.len() {
                    let keep = {
                        let w = &extra_app_workers[i];
                        let still_wanted = desired_exes
                            .iter()
                            .any(|e| e.eq_ignore_ascii_case(&w.exe_name));
                        let not_game_dup = Some(w.pid) != current_process_pid;
                        still_wanted && not_game_dup && w.is_alive() && is_process_alive(w.pid)
                    };
                    if !keep {
                        let mut removed = extra_app_workers.swap_remove(i);
                        info!(
                            pid = removed.pid,
                            exe = %removed.exe_name,
                            "Stopping extra-app Process Loopback worker"
                        );
                        mixer.unregister_pid(removed.pid);
                        removed.stop_and_join();
                    } else {
                        i += 1;
                    }
                }

                // 2. Scan active WASAPI audio sessions once and attach any newly launched / ready
                //    extra applications automatically without requiring manual UI refresh.
                if !desired_exes.is_empty() {
                    let active_sessions = enumerate_audio_session_apps();
                    for exe in &desired_exes {
                        if current_process_name
                            .as_deref()
                            .is_some_and(|cur| cur.eq_ignore_ascii_case(exe))
                        {
                            continue;
                        }
                        let key = exe.to_ascii_lowercase();
                        let found_pid = active_sessions
                            .iter()
                            .find(|app| app.exe_name.eq_ignore_ascii_case(exe))
                            .map(|app| app.pid);

                        let Some(active_pid) = found_pid else {
                            if extra_app_waiting_logged.insert(key) {
                                info!(
                                    app = %exe,
                                    "Waiting for extra audio app \"{}\" to open an audio session after boot...",
                                    exe
                                );
                            }
                            continue;
                        };

                        if active_pid == self_pid || Some(active_pid) == current_process_pid {
                            continue;
                        }
                        // If a worker already exists for this exe on a different (silent) PID, switch to the active one.
                        if let Some(pos) = extra_app_workers
                            .iter()
                            .position(|w| w.exe_name.eq_ignore_ascii_case(exe))
                        {
                            if extra_app_workers[pos].pid == active_pid {
                                continue;
                            }
                            let mut old = extra_app_workers.swap_remove(pos);
                            mixer.unregister_pid(old.pid);
                            old.stop_and_join();
                        }
                        if extra_app_workers.iter().any(|w| w.pid == active_pid) {
                            continue;
                        }
                        if extra_app_cooldowns
                            .get(&key)
                            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
                        {
                            continue;
                        }
                        let pcm_buf = mixer.register_channel(active_pid, exe.clone());
                        match spawn_extra_app_loopback_worker(active_pid, exe.clone(), pcm_buf) {
                            Ok(worker) => {
                                let was_waiting = extra_app_waiting_logged.remove(&key);
                                extra_app_cooldowns.remove(&key);
                                if was_waiting {
                                    info!(
                                        pid = active_pid,
                                        app = %exe,
                                        "Audio device/app reconnected automatically!"
                                    );
                                }
                                extra_app_workers.push(worker);
                            }
                            Err(err) => {
                                mixer.unregister_pid(active_pid);
                                extra_app_cooldowns.insert(key, Instant::now());
                                warn!(
                                    pid = active_pid,
                                    exe = %exe,
                                    error = %err,
                                    "Failed to start extra-app Process Loopback worker; will retry in 2s"
                                );
                            }
                        }
                    }
                }
            }
        }

        timer.sleep_until(next_tick);
        if stop_flag.load(Ordering::SeqCst) {
            break;
        }

        // Advance strictly by `frame_interval` (drift-free pacing). Only re-anchor if we fell
        // >4 frame intervals behind (e.g. OS suspend/stall), so tiny jitter never skips a slot.
        next_tick += frame_interval;
        let now_after = Instant::now();
        if now_after > next_tick + frame_interval * 4 {
            next_tick = now_after + frame_interval;
        }

        // HighResTimer already paces every frame slot cleanly; use non-blocking `0 ms` polling
        // after frame 0 so DXGI Desktop Duplication never blocks 8-19 ms in the kernel on static
        // desktop ticks (DWM already buffers the latest presented surface until we call Acquire).
        let acquire_timeout_ms = if frame_index > 0 { 0 } else { 50 };
        // Optional headless test hook: simulate a `CaptureOutcome::Reinitializing` pause starting
        // at t = 1.5 s so we can verify CFR PTS resync and A/V synchronization in `--test-save-after`.
        let simulated_reinit_active = simulate_reinit_secs.is_some_and(|gap_secs| {
            let elapsed = session_start.elapsed().as_secs_f64();
            elapsed >= 1.5 && elapsed < (1.5 + gap_secs)
        });

        let prev_backend_name = capturer.backend_name();
        let t_cap = Instant::now();
        let acquire_res = if simulated_reinit_active {
            Ok(CaptureOutcome::Reinitializing)
        } else {
            capturer.acquire_frame(acquire_timeout_ms)
        };
        pipeline_telemetry.record_capture(t_cap.elapsed().as_secs_f64() * 1000.0);

        // Capture a fresh frame or reuse the already-converted NV12 VRAM texture on static frames
        // (skipping redundant VideoProcessorBlt GPU work during StaticTimeout / CursorOnly).
        let nv12_opt = match acquire_res {
            Ok(CaptureOutcome::NewFrame {
                texture,
                cursor,
                cursor_only_skipped,
            }) => {
                pipeline_telemetry.new_dxgi_frames += 1;
                total_captured_new_frames += 1;
                pipeline_telemetry.cursor_only_frames += cursor_only_skipped as u64;

                let t_conv = Instant::now();
                let conv_res = converter.convert(texture, cursor);
                pipeline_telemetry.record_convert(t_conv.elapsed().as_secs_f64() * 1000.0);
                match conv_res {
                    Ok(nv12_tex) => Some(nv12_tex),
                    Err(err) => {
                        let hr = extract_hresult(&err);
                        warn!(
                            hresult = format_args!("0x{hr:08X}"),
                            error = %err,
                            "GPU VideoProcessor transient conversion error; skipping frame"
                        );
                        None
                    }
                }
            }
            Ok(CaptureOutcome::Timeout { cached }) => {
                pipeline_telemetry.static_timeout_frames += 1;
                match converter.reuse_last_nv12() {
                    Ok(Some(reused_nv12)) => {
                        pipeline_telemetry.cached_nv12_reuses += 1;
                        Some(reused_nv12)
                    }
                    Ok(None) => {
                        if let Some(bgra_tex) = cached {
                            let t_conv = Instant::now();
                            let conv_res = converter.convert(bgra_tex, None);
                            pipeline_telemetry
                                .record_convert(t_conv.elapsed().as_secs_f64() * 1000.0);
                            conv_res.ok()
                        } else {
                            None
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "GPU NV12 reuse CopyResource transient error; skipping frame");
                        None
                    }
                }
            }
            Ok(CaptureOutcome::CursorOnly {
                cached,
                cursor_only_skipped,
            }) => {
                pipeline_telemetry.cursor_only_frames += cursor_only_skipped.max(1) as u64;
                match converter.reuse_last_nv12() {
                    Ok(Some(reused_nv12)) => {
                        pipeline_telemetry.cached_nv12_reuses += 1;
                        Some(reused_nv12)
                    }
                    Ok(None) => {
                        if let Some(bgra_tex) = cached {
                            let t_conv = Instant::now();
                            let conv_res = converter.convert(bgra_tex, None);
                            pipeline_telemetry
                                .record_convert(t_conv.elapsed().as_secs_f64() * 1000.0);
                            conv_res.ok()
                        } else {
                            None
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "GPU NV12 reuse CopyResource transient error; skipping frame");
                        None
                    }
                }
            }
            Ok(CaptureOutcome::Reinitializing) => {
                pipeline_telemetry.reinit_ticks += 1;
                None
            }
            Err(err) => {
                if last_capture_err_log
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
                {
                    last_capture_err_log = Some(Instant::now());
                    warn!(error = %err, "Desktop capture transient error; retrying without resetting RingBuffer");
                }
                None
            }
        };

        if capturer.backend_name() != prev_backend_name {
            converter.invalidate_input_cache();
            let new_backend = capturer.backend_name().to_string();
            info!(
                backend_from = prev_backend_name,
                backend_to = %new_backend,
                src_res = format_args!("{}x{}", capturer.width(), capturer.height()),
                out_res = format_args!("{}x{}", converter.output_width(), converter.output_height()),
                "Reinitializing capture/encoder: reason=backend_switch_{}_to_{}, src_res={}x{} -> {}x{}, hresult=0x00000000",
                prev_backend_name,
                new_backend,
                capturer.width(),
                capturer.height(),
                converter.output_width(),
                converter.output_height()
            );
            status_shared.modify(|st| {
                st.capture_backend = new_backend;
            });
        }

        if let Some(nv12_tex) = nv12_opt {
            // Anchor frame 0 to the shared `session_start` clock (same epoch as WASAPI audio),
            // then step strictly by rational CFR `frame_index * 10_000_000 / target_fps`.
            // CRITICAL: If capture paused (`Reinitializing` during Windows logon / UAC / lock
            // screen / fullscreen switch / display sleep), advance `frame_index` to the current
            // wall-clock slot so video PTS never permanently falls behind WASAPI audio PTS and
            // `RingBuffer::snapshot()` never drops audio tracks!
            let wall_hns = (session_start.elapsed().as_nanos() / 100) as i64;
            let origin_hns = *video_origin_hns.get_or_insert(wall_hns);
            let cfr_pts = origin_hns + cfr_offset_100ns(frame_index, target_fps);
            if wall_hns.saturating_sub(cfr_pts) > frame_duration_hns.saturating_mul(2) {
                let delta_hns = wall_hns.saturating_sub(origin_hns).max(0) as u128;
                let wall_slot = ((delta_hns * target_fps.max(1) as u128 + 5_000_000u128)
                    / 10_000_000u128) as u64;
                if wall_slot > frame_index {
                    let skipped_slots = wall_slot - frame_index;
                    let gap_ms = (wall_hns - cfr_pts) as f64 / 10_000.0;
                    if gap_ms > 2000.0
                        && last_resync_log
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
                    {
                        last_resync_log = Some(Instant::now());
                        info!(
                            old_frame_index = frame_index,
                            new_frame_index = wall_slot,
                            skipped_slots,
                            gap_ms = format_args!("{:.1}", gap_ms),
                            "Resynced video CFR frame_index to wall-clock after capture pause/reinit (preserving A/V sync)"
                        );
                    }
                    frame_index = wall_slot;
                }
            }
            let pts_hns = origin_hns + cfr_offset_100ns(frame_index, target_fps);
            frame_index += 1;

            if let Some(ref tx) = frame_tx_opt {
                let job = EncodeFrameJob {
                    texture: SendTexture2D(nv12_tex),
                    pts_100ns: pts_hns,
                    duration_100ns: frame_duration_hns,
                };
                match tx.try_send(job) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        pipeline_telemetry.dropped_frames += 1;
                        dropped_encode_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        warn!("Hardware encoder channel disconnected unexpectedly");
                        frame_tx_opt = None;
                    }
                }
            }
        }

        let rnnoise_status = if config.mic_enabled {
            mic_controls.rnnoise_status_label()
        } else {
            "off"
        };
        pipeline_telemetry.maybe_log_and_reset(
            &mut capturer,
            &converter,
            target_fps,
            &overlay_visible,
            rnnoise_status,
            &enc_telemetry,
            false,
        );

        if last_telemetry_update.elapsed() >= Duration::from_millis(300) {
            last_telemetry_update = Instant::now();
            let stats = ring_buffer.stats();
            let enc_bytes = encoded_video_bytes.load(Ordering::Relaxed);
            let waiting_window = capturer.is_window_waiting();
            let backend_str = capturer.backend_name();
            let capture_warning = if session_start.elapsed() >= Duration::from_secs(5)
                && !waiting_window
            {
                if enc_bytes == 0 {
                    if let Some(err_msg) = last_encode_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                    {
                        Some(format!("Ошибка кодирования видео (0 байт): {err_msg}"))
                    } else if total_captured_new_frames == 0 {
                        Some(format!(
                            "Нет захвата экрана ({}, 0 кадров) — проверьте метод захвата (DXGI/WGC) в настройках",
                            backend_str
                        ))
                    } else {
                        Some(
                            "Энкодер не выдал ни одного видеокадра (0 байт) — проверьте кодек или разрешение"
                                .to_string(),
                        )
                    }
                } else {
                    None
                }
            } else {
                None
            };

            status_shared.modify(|st| {
                st.buffer_ram_mb = stats.total_bytes as f64 / (1024.0 * 1024.0);
                st.buffered_secs = stats.duration_secs;
                st.encoded_video_bytes = enc_bytes;
                st.capture_warning = capture_warning;
                st.is_direct_recording = live_recorder.is_some();
                st.direct_recording_secs =
                    live_recorder.as_ref().map(|r| r.elapsed_secs()).unwrap_or(0.0);
                st.window_capture_waiting = waiting_window;
                if st.capture_backend != backend_str {
                    st.capture_backend.clear();
                    st.capture_backend.push_str(backend_str);
                }
                let apps_changed = st.active_extra_audio_apps.len() != extra_app_workers.len()
                    || st
                        .active_extra_audio_apps
                        .iter()
                        .zip(extra_app_workers.iter())
                        .any(|(a, w)| a != &w.exe_name);
                if apps_changed {
                    st.active_extra_audio_apps.clear();
                    st.active_extra_audio_apps
                        .extend(extra_app_workers.iter().map(|w| w.exe_name.clone()));
                }
            });
        }
    }

    // Strict deterministic shutdown order:
    // 1. Signal stop flags for audio workers immediately so they begin exiting in parallel.
    stop_flag.store(true, Ordering::SeqCst);
    game_audio_stop.store(true, Ordering::SeqCst);
    mic_audio_stop.store(true, Ordering::SeqCst);

    // 2. Drop `frame_tx` BEFORE joining `encoder_thread` so `frame_rx.recv()` unblocks immediately.
    info!("stop(): dropping frame_tx");
    drop(frame_tx_opt);

    info!("stop(): joining encoder");
    let _ = encoder_thread.join();

    let final_rnnoise_status = if config.mic_enabled {
        mic_controls.rnnoise_status_label()
    } else {
        "off"
    };
    pipeline_telemetry.maybe_log_and_reset(
        &mut capturer,
        &converter,
        target_fps,
        &overlay_visible,
        final_rnnoise_status,
        &enc_telemetry,
        true,
    );

    // 3. Join WASAPI audio workers.
    info!("stop(): stopping audio");
    for mut w in extra_app_workers.drain(..) {
        w.stop_and_join();
    }
    if let Some(ref mixer) = extra_apps_mixer {
        mixer.clear();
    }
    if let Some(ref mut w) = mic_mixer_worker {
        w.stop_and_join();
    }
    if let Some(ref mut w) = game_audio_worker {
        w.stop_and_join();
    }
    if let Some(ref mut w) = mic_separate_worker {
        w.stop_and_join();
    }

    // 4. Finalize any active direct recording cleanly before shutting down.
    if let Some(rec) = live_recorder.take() {
        finish_live_recording(
            rec,
            &live_hub,
            &save_sound,
            &status_shared,
            &on_saved,
            &on_save_error,
        );
    }

    while let Ok(cmd) = cmd_rx.try_recv() {
        if let EngineCmd::SaveReplay { reply } = cmd {
            let game_name = capturer
                .target_window_exe_stem()
                .map(|s| sanitize_filename_segment(&s))
                .unwrap_or_else(detect_foreground_game_name);
            let save_opts = SaveOptions {
                root_output_dir: root_output_dir.clone(),
                game_name,
                sort_by_game_folder: config.sort_by_game_folder,
                max_folder_gb: config.max_folder_gb,
            };
            dispatch_save(
                &ring_buffer,
                &enc_info.video_media_type,
                game_audio_worker.as_ref(),
                mic_separate_worker.as_ref(),
                save_opts,
                &save_sound,
                &status_shared,
                &on_saved,
                &on_save_error,
                &is_saving,
                reply,
                &mut active_muxers,
            );
        }
    }

    for handle in active_muxers {
        match handle.join() {
            Ok(Ok(path)) => info!(path = %path.display(), "Background muxer thread finished"),
            Ok(Err(err)) => error!(error = %err, "Background muxer returned error"),
            Err(_) => error!("Background muxer thread panicked"),
        }
    }

    // 5. Explicitly close WGC (`session.Close()`, `frame_pool.Close()`) / DXGI duplication and
    //    release GPU converter & capture textures strictly BEFORE dropping the D3D11 device (`gfx`).
    info!("stop(): closing capture");
    capturer.close();
    drop(converter);
    drop(capturer);
    drop(gfx);

    status_shared.modify(|st| {
        st.is_recording = false;
        st.is_direct_recording = false;
        st.direct_recording_secs = 0.0;
    });
    let final_stats = ring_buffer.stats();
    info!(
        total_video_packets = total_video_packets.load(Ordering::Relaxed),
        ring_video_packets = final_stats.video_packets,
        ring_track1_audio_packets = final_stats.system_audio_packets,
        ring_track2_mic_packets = final_stats.mic_audio_packets,
        system_audio_peak_max = format_args!("{:.4}", system_audio_controls.session_max_peak()),
        mic_peak_max = format_args!("{:.4}", mic_controls.session_max_peak()),
        ring_secs = format_args!("{:.2}", final_stats.duration_secs),
        ring_ram_mb = format_args!("{:.2}", final_stats.total_bytes as f64 / (1024.0 * 1024.0)),
        "ReplayEngine session stopped cleanly"
    );
    Ok(())
}

fn start_live_recording(
    video_media_type: &SharedVideoMediaType,
    track1_audio: Option<&AudioCaptureWorker>,
    track2_mic: Option<&AudioCaptureWorker>,
    options: SaveOptions,
    live_hub: &LivePacketHub,
    status_shared: &Arc<SharedEngineStatus>,
) -> Result<LiveMp4Recorder> {
    let media_types = MuxMediaTypes {
        video: video_media_type.clone_media_type()?,
        system_audio: track1_audio.and_then(|w| w.clone_media_type().ok()),
        mic_audio: track2_mic.and_then(|w| w.clone_media_type().ok()),
    };
    let recorder = LiveMp4Recorder::start(media_types, options, live_hub)?;
    status_shared.modify(|st| {
        st.is_direct_recording = true;
        st.direct_recording_secs = 0.0;
        st.last_error = None;
    });
    Ok(recorder)
}

fn finish_live_recording(
    recorder: LiveMp4Recorder,
    live_hub: &LivePacketHub,
    save_sound: &Arc<Mutex<SaveSoundSettings>>,
    status_shared: &Arc<SharedEngineStatus>,
    on_saved: &Arc<Mutex<Option<SavedCallback>>>,
    on_save_error: &Arc<Mutex<Option<SaveErrorCallback>>>,
) {
    let res = recorder.finish(live_hub);
    status_shared.modify(|st| {
        st.is_direct_recording = false;
        st.direct_recording_secs = 0.0;
    });
    match res {
        Ok((path, duration_secs, size_mb)) => {
            status_shared.modify(|st| {
                st.last_saved_path = Some(path.clone());
                st.last_error = None;
            });
            save_sound
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .play_if_enabled();
            if let Some(ref cb) = *on_saved.lock().unwrap_or_else(|e| e.into_inner()) {
                cb(SavedReplayInfo {
                    path,
                    duration_secs,
                    size_mb,
                    is_direct_recording: true,
                });
            }
        }
        Err(err) => {
            error!(error = %err, "Failed to finalize direct MP4 recording");
            let msg = format!("{err:#}");
            status_shared.modify(|st| {
                st.last_error = Some(msg.clone());
            });
            if let Some(ref cb) = *on_save_error.lock().unwrap_or_else(|e| e.into_inner()) {
                cb(msg);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_save(
    ring_buffer: &RingBuffer,
    video_media_type: &SharedVideoMediaType,
    track1_audio: Option<&AudioCaptureWorker>,
    track2_mic: Option<&AudioCaptureWorker>,
    options: SaveOptions,
    save_sound: &Arc<Mutex<SaveSoundSettings>>,
    status_shared: &Arc<SharedEngineStatus>,
    on_saved: &Arc<Mutex<Option<SavedCallback>>>,
    on_save_error: &Arc<Mutex<Option<SaveErrorCallback>>>,
    is_saving: &Arc<AtomicBool>,
    reply: Option<mpsc::SyncSender<Result<PathBuf>>>,
    active_muxers: &mut Vec<JoinHandle<Result<PathBuf>>>,
) {
    // Acquire `is_saving` atomically and bind an RAII SavingGuard so even an early return,
    // muxer error, or thread panic ALWAYS clears `is_saving` cleanly!
    if is_saving
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        warn!("Skipping overlapping SaveReplay while previous muxer is still active");
        if let Some(tx) = reply {
            let _ = tx.send(Err(anyhow::anyhow!(
                "Сохранение уже выполняется — подождите секунду"
            )));
        }
        return;
    }
    let saving_guard = SavingGuard(Arc::clone(is_saving));

    let snap_start = Instant::now();
    let Some(snapshot) = ring_buffer.snapshot() else {
        let msg = "Буфер ещё не готов — подождите пару секунд".to_string();
        warn!("RingBuffer snapshot is empty (no IDR keyframe captured yet); skipping save");
        status_shared.modify(|st| {
            st.last_error = Some(msg.clone());
        });
        if let Some(ref cb) = *on_save_error.lock().unwrap_or_else(|e| e.into_inner()) {
            cb(msg.clone());
        }
        if let Some(tx) = reply {
            let _ = tx.send(Err(anyhow::anyhow!(msg)));
        }
        drop(saving_guard);
        return;
    };
    let snap_ms = snap_start.elapsed().as_secs_f64() * 1000.0;
    let duration_secs =
        snapshot.end_pts_100ns.saturating_sub(snapshot.start_pts_100ns) as f64 / 10_000_000.0;

    let video_mt = match video_media_type.clone_media_type() {
        Ok(mt) => mt,
        Err(err) => {
            error!(error = %err, "Failed to clone video output IMFMediaType");
            let msg = format!("{err:#}");
            status_shared.modify(|st| {
                st.last_error = Some(msg.clone());
            });
            if let Some(ref cb) = *on_save_error.lock().unwrap_or_else(|e| e.into_inner()) {
                cb(msg);
            }
            if let Some(tx) = reply {
                let _ = tx.send(Err(err));
            }
            drop(saving_guard);
            return;
        }
    };
    let system_audio_mt = track1_audio.and_then(|w| w.clone_media_type().ok());
    let mic_audio_mt = track2_mic.and_then(|w| w.clone_media_type().ok());

    info!(
        game = %options.game_name,
        video_packets = snapshot.video.len(),
        track1_audio_packets = snapshot.system_audio.len(),
        track2_mic_packets = snapshot.mic_audio.len(),
        first_is_keyframe = snapshot.video[0].is_keyframe,
        snapshot_ms = format_args!("{:.2}", snap_ms),
        "Spawning background passthrough MP4 muxer"
    );

    let media_types = MuxMediaTypes {
        video: video_mt,
        system_audio: system_audio_mt,
        mic_audio: mic_audio_mt,
    };

    let status_for_cb = Arc::clone(status_shared);
    let sound_for_cb = Arc::clone(save_sound);
    let on_saved_cb = on_saved.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let on_save_error_cb = on_save_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let is_saving_fallback = Arc::clone(is_saving);

    match spawn_save_replay(snapshot, media_types, options, move |res| {
        let _guard = saving_guard;
        match res {
            Ok(path) => {
                let size_mb = std::fs::metadata(path)
                    .map(|m| m.len() as f64 / (1024.0 * 1024.0))
                    .unwrap_or(0.0);
                status_for_cb.modify(|st| {
                    st.last_saved_path = Some(path.clone());
                    st.last_error = None;
                });
                sound_for_cb
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .play_if_enabled();
                if let Some(ref cb) = on_saved_cb {
                    cb(SavedReplayInfo {
                        path: path.clone(),
                        duration_secs,
                        size_mb,
                        is_direct_recording: false,
                    });
                }
                if let Some(tx) = reply {
                    let _ = tx.send(Ok(path.clone()));
                }
            }
            Err(err) => {
                let msg = format!("{err:#}");
                status_for_cb.modify(|st| {
                    st.last_error = Some(msg.clone());
                });
                if let Some(ref cb) = on_save_error_cb {
                    cb(msg);
                }
                if let Some(tx) = reply {
                    let _ = tx.send(Err(anyhow::anyhow!("{err:#}")));
                }
            }
        }
    }) {
        Ok(handle) => active_muxers.push(handle),
        Err(err) => {
            is_saving_fallback.store(false, Ordering::Release);
            error!(error = %err, "Failed to spawn muxer thread");
            if let Some(ref cb) = *on_save_error.lock().unwrap_or_else(|e| e.into_inner()) {
                cb(format!("Не удалось запустить муксер: {err:#}"));
            }
        }
    }
}

fn reap_finished_muxers(active_muxers: &mut Vec<JoinHandle<Result<PathBuf>>>) {
    let mut i = 0;
    while i < active_muxers.len() {
        if active_muxers[i].is_finished() {
            let handle = active_muxers.remove(i);
            match handle.join() {
                Ok(Ok(path)) => info!(path = %path.display(), "Async replay save completed"),
                Ok(Err(err)) => error!(error = %err, "Async replay save failed"),
                Err(_) => error!("Async replay muxer thread panicked"),
            }
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_watchdog_stays_silent_on_healthy_capture_and_transient_blips() {
        let mut wd = QualityWatchdog::new(EncoderLatencyMode::Quality, 70);

        // Normal RX 9070 XT operation: avg_input_ms = 0.13 ms, dropped = 0 -> None.
        assert_eq!(
            wd.evaluate_window(6.0, 4.0, 240, 0.13, 0),
            WatchdogAction::None
        );
        // Single OS scheduler blip (< 3 dropped frames) -> None.
        assert_eq!(
            wd.evaluate_window(10.0, 4.0, 240, 14.5, 2),
            WatchdogAction::None
        );
        // Drops without MFT input overload (avg_input_ms <= 12.0) -> None.
        assert_eq!(
            wd.evaluate_window(14.0, 4.0, 240, 4.0, 5),
            WatchdogAction::None
        );
        // Starved / alt-tabbed / capture-reinit window (long pause or < 60 frames) -> None.
        assert_eq!(
            wd.evaluate_window(18.0, 12.0, 200, 18.0, 10),
            WatchdogAction::None
        );
        assert_eq!(
            wd.evaluate_window(22.0, 4.0, 25, 18.0, 10),
            WatchdogAction::None
        );
        // Disabled in LowLatency mode.
        let mut wd_ll = QualityWatchdog::new(EncoderLatencyMode::LowLatency, 50);
        assert_eq!(
            wd_ll.evaluate_window(10.0, 4.0, 240, 20.0, 20),
            WatchdogAction::None
        );
    }

    #[test]
    fn quality_watchdog_2x4s_hysteresis_cooldown_and_floor_latch() {
        let mut wd = QualityWatchdog::new(EncoderLatencyMode::Quality, 70);

        // Window #1 overloaded -> tries live SetValue(70 -> 55).
        assert_eq!(
            wd.evaluate_window(6.0, 4.0, 200, 16.5, 8),
            WatchdogAction::TryLiveStepDown {
                from_qvs: 70,
                to_qvs: 55
            }
        );
        // Simulate driver ignoring live SetValue (`applied = false`).
        wd.record_live_set_outcome(55, false);

        // Window #2 still overloaded -> escalates to MFT reinit at 55!
        assert_eq!(
            wd.evaluate_window(10.0, 4.0, 200, 16.8, 10),
            WatchdogAction::ReinitMft {
                from_qvs: 70,
                to_qvs: 55
            }
        );
        wd.record_reinit_completed(55);

        // 10-second cooldown suppresses triggers during the next two 4s windows (4s + 4s = 8s)
        // and final 2s remainder (4s window clears cooldown).
        assert_eq!(
            wd.evaluate_window(14.0, 4.0, 200, 18.0, 10),
            WatchdogAction::None
        );
        assert_eq!(
            wd.evaluate_window(18.0, 4.0, 200, 18.0, 10),
            WatchdogAction::None
        );
        assert_eq!(
            wd.evaluate_window(22.0, 4.0, 200, 18.0, 10),
            WatchdogAction::None
        );

        // After cooldown expires: Window #1 overloaded at 55 -> tries live SetValue(55 -> 40).
        assert_eq!(
            wd.evaluate_window(26.0, 4.0, 200, 15.0, 6),
            WatchdogAction::TryLiveStepDown {
                from_qvs: 55,
                to_qvs: 40
            }
        );
        // Simulate live SetValue succeeding (`applied = true`), yet Window #2 STILL overloaded ->
        // reinit steps down once more to floor 35 and latches `at_floor = true`!
        wd.record_live_set_outcome(40, true);
        assert_eq!(
            wd.evaluate_window(30.0, 4.0, 200, 14.0, 5),
            WatchdogAction::ReinitMft {
                from_qvs: 40,
                to_qvs: QUALITY_VS_SPEED_FLOOR
            }
        );
        wd.record_reinit_completed(QUALITY_VS_SPEED_FLOOR);
        assert!(wd.at_floor);

        // Once latched at floor 35, watchdog NEVER enters an infinite MFT restart loop!
        assert_eq!(
            wd.evaluate_window(50.0, 4.0, 200, 20.0, 30),
            WatchdogAction::None
        );
    }

    #[test]
    fn high_res_timer_initializes_and_sleeps_cleanly() {
        let timer = HighResTimer::new();
        let target = Instant::now() + Duration::from_millis(2);
        timer.sleep_until(target);
        // Past target returns immediately without panicking or hanging.
        timer.sleep_until(Instant::now() - Duration::from_millis(1));
    }
}
