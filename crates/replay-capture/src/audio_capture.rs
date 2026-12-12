use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nnnoiseless::DenoiseState;
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_ENDPOINT_CREATE_FAILED,
    AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, DEVICE_STATE_ACTIVE, EDataFlow,
    IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eCommunications, eConsole,
    eRender,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, IAgileObject, IAgileObject_Impl, STGM_READ,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::System::Variant::{VT_BLOB, VT_LPWSTR};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PWSTR, Ref, implement};

use replay_core::{
    AAC_FRAME_SAMPLES, AUDIO_BITS_PER_SAMPLE, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioTrack,
    RingBuffer,
};
use replay_media::{AacEncoder, LivePacketHub, SendMediaType};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// `PKEY_Device_FriendlyName` ({a45c254e-df1c-4efd-8020-67d146a850e0}, pid 14).
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// Maximum queued microphone PCM samples (~250 ms at 48 kHz stereo) for low-latency mixing.
const MAX_MIC_MIX_QUEUE_I16: usize = (AUDIO_SAMPLE_RATE as usize / 4) * AUDIO_CHANNELS as usize;

/// Shared lock-free system/game audio runtime controls + live VU-meter + sync offset.
pub struct SystemAudioRuntimeControls {
    peak_bits: AtomicU32,
    volume_bits: AtomicU32,
    offset_ms: AtomicI32,
}

impl SystemAudioRuntimeControls {
    pub fn new(initial_volume: f32, initial_offset_ms: i32) -> Self {
        Self {
            peak_bits: AtomicU32::new(0.0f32.to_bits()),
            volume_bits: AtomicU32::new(initial_volume.clamp(0.0, 1.5).to_bits()),
            offset_ms: AtomicI32::new(initial_offset_ms.clamp(-200, 200)),
        }
    }

    pub fn peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.load(Ordering::Relaxed))
    }

    pub fn reset_peak(&self) {
        self.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    pub fn update_peak(&self, instant_peak: f32) {
        let clamped = instant_peak.clamp(0.0, 1.0);
        let prev = self.peak();
        let smoothed = if clamped >= prev {
            clamped
        } else {
            (prev * 0.80 + clamped * 0.20).max(0.0)
        };
        self.peak_bits.store(smoothed.to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume_bits
            .store(volume.clamp(0.0, 1.5).to_bits(), Ordering::Relaxed);
    }

    pub fn offset_ms(&self) -> i32 {
        self.offset_ms.load(Ordering::Relaxed)
    }

    pub fn set_offset_ms(&self, offset_ms: i32) {
        self.offset_ms
            .store(offset_ms.clamp(-200, 200), Ordering::Relaxed);
    }

    #[inline]
    pub fn offset_100ns(&self) -> i64 {
        self.offset_ms.load(Ordering::Relaxed) as i64 * 10_000
    }
}

/// Shared lock-free microphone runtime controls + live VU-meter + RNNoise + Noise Gate threshold.
pub struct MicRuntimeControls {
    peak_bits: AtomicU32,
    session_max_peak_bits: AtomicU32,
    gain_bits: AtomicU32,
    noise_gate_bits: AtomicU32,
    noise_suppression: AtomicBool,
    noise_suppression_strength_bits: AtomicU32,
    muted: AtomicBool,
}

impl MicRuntimeControls {
    pub fn new(
        initial_gain: f32,
        initial_noise_gate: f32,
        initial_noise_suppression: bool,
        initial_noise_suppression_strength: f32,
    ) -> Self {
        Self {
            peak_bits: AtomicU32::new(0.0f32.to_bits()),
            session_max_peak_bits: AtomicU32::new(0.0f32.to_bits()),
            gain_bits: AtomicU32::new(initial_gain.clamp(0.5, 2.0).to_bits()),
            noise_gate_bits: AtomicU32::new(initial_noise_gate.clamp(0.0, 0.25).to_bits()),
            noise_suppression: AtomicBool::new(initial_noise_suppression),
            noise_suppression_strength_bits: AtomicU32::new(
                initial_noise_suppression_strength.clamp(0.0, 1.0).to_bits(),
            ),
            muted: AtomicBool::new(false),
        }
    }

    pub fn peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.load(Ordering::Relaxed))
    }

    pub fn session_max_peak(&self) -> f32 {
        f32::from_bits(self.session_max_peak_bits.load(Ordering::Relaxed))
    }

    pub fn reset_session_peaks(&self) {
        self.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.session_max_peak_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    pub fn update_peak(&self, instant_peak: f32) {
        let clamped = instant_peak.clamp(0.0, 1.0);
        let prev = self.peak();
        let smoothed = if clamped >= prev {
            clamped
        } else {
            (prev * 0.80 + clamped * 0.20).max(0.0)
        };
        self.peak_bits.store(smoothed.to_bits(), Ordering::Relaxed);

        let prev_max = self.session_max_peak();
        if clamped > prev_max {
            self.session_max_peak_bits
                .store(clamped.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Relaxed))
    }

    pub fn set_gain(&self, gain: f32) {
        self.gain_bits
            .store(gain.clamp(0.5, 2.0).to_bits(), Ordering::Relaxed);
    }

    pub fn noise_gate(&self) -> f32 {
        f32::from_bits(self.noise_gate_bits.load(Ordering::Relaxed))
    }

    pub fn set_noise_gate(&self, threshold: f32) {
        self.noise_gate_bits
            .store(threshold.clamp(0.0, 0.25).to_bits(), Ordering::Relaxed);
    }

    pub fn noise_suppression(&self) -> bool {
        self.noise_suppression.load(Ordering::Relaxed)
    }

    pub fn set_noise_suppression(&self, enabled: bool) {
        self.noise_suppression.store(enabled, Ordering::Relaxed);
    }

    pub fn noise_suppression_strength(&self) -> f32 {
        f32::from_bits(self.noise_suppression_strength_bits.load(Ordering::Relaxed))
    }

    pub fn set_noise_suppression_strength(&self, strength: f32) {
        self.noise_suppression_strength_bits
            .store(strength.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
        if muted {
            self.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        }
    }
}

/// Lightweight neural RNNoise microphone denoiser (`nnnoiseless`) operating on 48 kHz mono blocks
/// of 480 samples (10 ms) with Wet/Dry mixing to suppress keyboard clicks & hum while preserving
/// natural voice timbre. Completely bypassed (0% CPU) when disabled, muted, or `strength <= 0.01`.
struct MicDenoiser {
    state: Box<DenoiseState<'static>>,
    mono_fifo: VecDeque<f32>,
    in_buf: [f32; DenoiseState::FRAME_SIZE],
    out_buf: [f32; DenoiseState::FRAME_SIZE],
}

impl MicDenoiser {
    fn new() -> Self {
        Self {
            state: DenoiseState::new(),
            mono_fifo: VecDeque::with_capacity(DenoiseState::FRAME_SIZE * 4),
            in_buf: [0.0; DenoiseState::FRAME_SIZE],
            out_buf: [0.0; DenoiseState::FRAME_SIZE],
        }
    }

    fn process_stereo_48k(
        &mut self,
        stereo_in: &[i16],
        enabled: bool,
        strength: f32,
        muted: bool,
        stereo_out: &mut Vec<i16>,
    ) {
        stereo_out.clear();
        if stereo_in.is_empty() {
            return;
        }

        let strength = strength.clamp(0.0, 1.0);
        if !enabled || muted || strength <= 0.01 {
            // Complete zero-CPU bypass when disabled, muted, or Wet/Dry <= 1%.
            self.mono_fifo.clear();
            stereo_out.extend_from_slice(stereo_in);
            return;
        }

        // Convert 48 kHz stereo i16 frames into mono f32 in [-32768.0, 32767.0] for RNNoise.
        for pair in stereo_in.chunks_exact(2) {
            let mono = (pair[0] as f32 + pair[1] as f32) * 0.5;
            self.mono_fifo.push_back(mono);
        }

        let dry_weight = 1.0 - strength;
        while self.mono_fifo.len() >= DenoiseState::FRAME_SIZE {
            for dst in &mut self.in_buf {
                *dst = self.mono_fifo.pop_front().unwrap_or(0.0);
            }
            self.state.process_frame(&mut self.out_buf, &self.in_buf);

            stereo_out.reserve(DenoiseState::FRAME_SIZE * 2);
            for i in 0..DenoiseState::FRAME_SIZE {
                let raw = (self.in_buf[i] / 32768.0).clamp(-1.0, 1.0);
                let denoised = (self.out_buf[i] / 32768.0).clamp(-1.0, 1.0);
                let mixed = (raw * dry_weight + denoised * strength).clamp(-1.0, 1.0);
                let s16 = (mixed * 32767.0).round() as i16;
                stereo_out.push(s16);
                stereo_out.push(s16);
            }
        }
    }
}

/// Smooth RMS Noise Gate with 150 ms hold/release + soft attack/decay envelope so word endings
/// are never clipped and background keyboard/fan hum fades silently to zero.
struct NoiseGateState {
    hold_frames_left: usize,
    env_gain: f32,
}

impl NoiseGateState {
    fn new() -> Self {
        Self {
            hold_frames_left: 0,
            env_gain: 1.0,
        }
    }
}

/// Shared stereo 48 kHz `i16` PCM buffer used to mix microphone voice cleanly into Track 1.
#[derive(Clone, Default)]
pub struct SharedMicPcm {
    queue: Arc<Mutex<VecDeque<i16>>>,
}

impl SharedMicPcm {
    pub fn new() -> Self {
        Self {
            queue: Arc::new(Mutex::new(VecDeque::with_capacity(8192))),
        }
    }

    pub fn push(&self, stereo_48k: &[i16]) {
        if stereo_48k.is_empty() {
            return;
        }
        let mut q = self.queue.lock().unwrap();
        q.extend(stereo_48k.iter().copied());
        if q.len() > MAX_MIC_MIX_QUEUE_I16 {
            let excess = q.len() - MAX_MIC_MIX_QUEUE_I16;
            // Drop even number of samples to preserve L/R stereo alignment.
            let drop_count = excess & !1;
            q.drain(0..drop_count);
        }
    }

    /// Mixes available microphone PCM samples into `game_chunk` in-place using smooth soft clipping.
    pub fn mix_into(&self, game_chunk: &mut [i16]) {
        let mut q = self.queue.lock().unwrap();
        let available = q.len().min(game_chunk.len());
        for dst in game_chunk.iter_mut().take(available) {
            if let Some(mic_s) = q.pop_front() {
                *dst = soft_clip_mix(*dst, mic_s);
            }
        }
    }
}

/// Smooth soft-clipping mixer: transparent below 0.85 full scale, gentle tanh saturation above 0.85
/// so loud explosions + voice never cause harsh digital clipping.
#[inline]
fn soft_clip_mix(game: i16, mic: i16) -> i16 {
    let g = game as f32 / 32768.0;
    let m = mic as f32 / 32768.0;
    let sum = g + m;
    let limited = if sum.abs() <= 0.85 {
        sum
    } else {
        let sign = sum.signum();
        let excess = sum.abs() - 0.85;
        sign * (0.85 + 0.15 * (excess / 0.15).tanh())
    };
    (limited.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// Applies microphone gain (with smooth soft-limiting), evaluates the RMS Noise Gate
/// (150 ms release + smooth fade), or zeroes samples when muted.
/// Returns the pre-gate post-gain level in `[0.0, 1.0]` so the UI VU-meter lets the user tune
/// the Noise Gate threshold visually.
fn apply_gain_gate_and_measure(
    samples: &mut [i16],
    gain: f32,
    muted: bool,
    noise_gate_threshold: f32,
    gate: &mut NoiseGateState,
) -> f32 {
    if muted {
        samples.fill(0);
        gate.hold_frames_left = 0;
        gate.env_gain = 0.0;
        return 0.0;
    }

    if samples.is_empty() {
        return 0.0;
    }

    // 1. Apply gain + soft-limiter and measure pre-gate peak & RMS.
    let mut max_abs = 0.0f32;
    let mut sum_sq = 0.0f64;
    for s in samples.iter_mut() {
        let mut v = (*s as f32 / 32768.0) * gain;
        if v.abs() > 0.90 {
            let sign = v.signum();
            let excess = v.abs() - 0.90;
            v = sign * (0.90 + 0.10 * (excess / 0.10).tanh());
        }
        let clamped = v.clamp(-1.0, 1.0);
        let a = clamped.abs();
        if a > max_abs {
            max_abs = a;
        }
        sum_sq += (clamped as f64) * (clamped as f64);
        *s = (clamped * 32767.0).round() as i16;
    }

    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;

    // 2. Apply smooth RMS Noise Gate if enabled (`threshold > 0`).
    if noise_gate_threshold > 0.0001 {
        const RELEASE_HOLD_FRAMES: usize = (AUDIO_SAMPLE_RATE as usize * 150) / 1000; // 150 ms
        const ATTACK_STEP: f32 = 1.0 / 192.0; // ~4 ms fade-in at 48 kHz
        const DECAY_STEP: f32 = 1.0 / 1440.0; // ~30 ms fade-out after hold expires

        if rms >= noise_gate_threshold {
            gate.hold_frames_left = RELEASE_HOLD_FRAMES;
        }

        for pair in samples.chunks_exact_mut(2) {
            let target = if gate.hold_frames_left > 0 {
                gate.hold_frames_left -= 1;
                1.0
            } else {
                0.0
            };

            if gate.env_gain < target {
                gate.env_gain = (gate.env_gain + ATTACK_STEP).min(1.0);
            } else if gate.env_gain > target {
                gate.env_gain = (gate.env_gain - DECAY_STEP).max(0.0);
            }

            if gate.env_gain < 0.9999 {
                pair[0] = (pair[0] as f32 * gate.env_gain).round() as i16;
                pair[1] = (pair[1] as f32 * gate.env_gain).round() as i16;
            }
        }
    } else {
        gate.env_gain = 1.0;
    }

    // Return max(peak, rms) for responsive VU-meter display.
    max_abs.max(rms)
}

/// Applies system/game audio volume (`0.0..=1.5`) with smooth soft-clipping (`clamp(-1.0, 1.0)`)
/// and returns the post-volume peak/RMS level in `[0.0, 1.0]` for the UI VU-meter.
fn apply_system_volume_and_measure(samples: &mut [i16], volume: f32) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    if volume <= 0.0001 {
        samples.fill(0);
        return 0.0;
    }

    let mut max_abs = 0.0f32;
    let mut sum_sq = 0.0f64;
    for s in samples.iter_mut() {
        let mut v = (*s as f32 / 32768.0) * volume;
        if v.abs() > 0.90 {
            let sign = v.signum();
            let excess = v.abs() - 0.90;
            v = sign * (0.90 + 0.10 * (excess / 0.10).tanh());
        }
        let clamped = v.clamp(-1.0, 1.0);
        let a = clamped.abs();
        if a > max_abs {
            max_abs = a;
        }
        sum_sq += (clamped as f64) * (clamped as f64);
        *s = (clamped * 32767.0).round() as i16;
    }

    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    max_abs.max(rms)
}

/// Metadata for an active WASAPI audio endpoint (input microphone or output render device).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
}

/// Enumerates all active WASAPI microphone capture endpoints (`eCapture`, `DEVICE_STATE_ACTIVE`).
pub fn enumerate_microphones() -> Vec<AudioDeviceInfo> {
    enumerate_endpoints_with_com(eCapture, "microphones")
}

/// Enumerates all active WASAPI output render endpoints (`eRender`, `DEVICE_STATE_ACTIVE`).
pub fn enumerate_output_devices() -> Vec<AudioDeviceInfo> {
    enumerate_endpoints_with_com(eRender, "output devices")
}

fn enumerate_endpoints_with_com(data_flow: EDataFlow, kind_label: &str) -> Vec<AudioDeviceInfo> {
    let com_needed = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let result = enumerate_endpoints_inner(data_flow).unwrap_or_else(|err| {
        warn!(kind = kind_label, error = %err, "Failed to enumerate WASAPI endpoints");
        Vec::new()
    });
    if com_needed {
        unsafe {
            CoUninitialize();
        }
    }
    result
}

fn enumerate_endpoints_inner(data_flow: EDataFlow) -> Result<Vec<AudioDeviceInfo>> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator) failed")?
    };
    let collection = unsafe {
        enumerator
            .EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE)
            .context("IMMDeviceEnumerator::EnumAudioEndpoints failed")?
    };
    let count = unsafe { collection.GetCount()? };
    let mut devices = Vec::with_capacity(count as usize);

    for i in 0..count {
        let Ok(device) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Some(id) = get_device_id(&device) else {
            continue;
        };
        let name = get_device_friendly_name(&device).unwrap_or_else(|| id.clone());
        devices.push(AudioDeviceInfo { id, name });
    }

    Ok(devices)
}

fn get_device_id(device: &IMMDevice) -> Option<String> {
    let pwstr = unsafe { device.GetId().ok()? };
    let text = unsafe { pwstr.to_string().ok() };
    unsafe {
        CoTaskMemFree(Some(pwstr.0 as *const _));
    }
    text
}

fn get_device_friendly_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ).ok()? };
    let mut prop = unsafe { store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()? };
    let name = unsafe {
        if prop.Anonymous.Anonymous.vt == VT_LPWSTR {
            let pwstr = prop.Anonymous.Anonymous.Anonymous.pwszVal;
            if !pwstr.is_null() {
                pwstr.to_string().ok()
            } else {
                None
            }
        } else {
            None
        }
    };
    unsafe {
        let _ = PropVariantClear(&mut prop);
    }
    name
}

/// Returns the process ID owning the current foreground window, if valid (> 0).
pub fn current_foreground_pid() -> Option<u32> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    (pid != 0).then_some(pid)
}

/// Resolves the executable filename (e.g. `"cs2.exe"`) for `pid`, if accessible.
pub fn process_exe_name_for_pid(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if !ok || len == 0 {
        return None;
    }
    let full_path = String::from_utf16_lossy(&buf[..len as usize]);
    Path::new(&full_path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Returns `true` for Windows shell/system processes and `rust-replay.exe` itself so Alt-Tab,
/// Start Menu, Task Manager, or opening the overlay never steals Process Loopback from a game.
pub fn is_ignored_system_process(exe_name: &str) -> bool {
    matches!(
        exe_name.to_ascii_lowercase().as_str(),
        "explorer.exe"
            | "shellexperiencehost.exe"
            | "searchhost.exe"
            | "searchapp.exe"
            | "startmenuexperiencehost.exe"
            | "taskmgr.exe"
            | "applicationframehost.exe"
            | "lockapp.exe"
            | "dwm.exe"
            | "textinputhost.exe"
            | "rust-replay.exe"
    )
}

/// Returns `Some((pid, exe_name))` for the currently focused non-system application/game window,
/// or `None` when focus is on the desktop, shell UI, Task Manager, or `rust-replay.exe`.
pub fn current_foreground_game_process() -> Option<(u32, String)> {
    let pid = current_foreground_pid()?;
    if pid == std::process::id() {
        return None;
    }
    let exe_name = process_exe_name_for_pid(pid)?;
    if is_ignored_system_process(&exe_name) {
        return None;
    }
    Some((pid, exe_name))
}

/// Returns `true` if the process `pid` is still running (or cannot be queried due to elevation).
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
        // Elevated / anti-cheat protected processes (e.g. Vanguard/EAC) deny SYNCHRONIZE — assume alive.
        return true;
    };
    let alive = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
    unsafe {
        let _ = CloseHandle(handle);
    }
    alive
}

/// Capture mode for Audio Track 1 (Game / System).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioMode {
    SystemLoopback { device_id: Option<String> },
    ProcessLoopback { target_pid: Option<u32> },
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleEncoding {
    Float32,
    Int16,
    Int24,
    Int32,
}

#[derive(Debug, Clone, Copy)]
struct SourceFormat {
    sample_rate: u32,
    channels: u16,
    block_align: u16,
    encoding: SampleEncoding,
}

/// Stateful stereo linear resampler from arbitrary device sample rate -> 48000 Hz stereo `i16`.
struct StereoLinearResampler {
    src_rate: u32,
    phase: f64,
    prev_frame: [i16; 2],
    has_prev: bool,
}

impl StereoLinearResampler {
    fn new(src_rate: u32) -> Self {
        Self {
            src_rate,
            phase: 0.0,
            prev_frame: [0, 0],
            has_prev: false,
        }
    }

    fn push_stereo_frames(&mut self, src_interleaved: &[i16], dst_48k: &mut Vec<i16>) {
        if src_interleaved.is_empty() {
            return;
        }
        if self.src_rate == AUDIO_SAMPLE_RATE {
            dst_48k.extend_from_slice(src_interleaved);
            return;
        }

        let src_frames = src_interleaved.len() / 2;
        if src_frames == 0 {
            return;
        }

        let step = self.src_rate as f64 / AUDIO_SAMPLE_RATE as f64;

        if !self.has_prev {
            self.prev_frame = [src_interleaved[0], src_interleaved[1]];
            self.has_prev = true;
        }

        let total_virtual = src_frames + 1;
        while self.phase + 1.0 < total_virtual as f64 {
            let idx0 = self.phase.floor() as usize;
            let frac = self.phase - idx0 as f64;

            let f0 = if idx0 == 0 {
                self.prev_frame
            } else {
                let s = (idx0 - 1) * 2;
                [src_interleaved[s], src_interleaved[s + 1]]
            };
            let idx1 = idx0 + 1;
            let s1 = (idx1 - 1) * 2;
            let f1 = [src_interleaved[s1], src_interleaved[s1 + 1]];

            let l = (f0[0] as f64 + (f1[0] as f64 - f0[0] as f64) * frac)
                .round()
                .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
            let r = (f0[1] as f64 + (f1[1] as f64 - f0[1] as f64) * frac)
                .round()
                .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
            dst_48k.push(l);
            dst_48k.push(r);

            self.phase += step;
        }

        self.phase -= src_frames as f64;
        if self.phase < 0.0 {
            self.phase = 0.0;
        }
        let last = (src_frames - 1) * 2;
        self.prev_frame = [src_interleaved[last], src_interleaved[last + 1]];
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ProcessLoopbackHandler {
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl IAgileObject_Impl for ProcessLoopbackHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackHandler_Impl {
    fn ActivateCompleted(
        &self,
        _activateoperation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let (lock, cvar) = &*self.done;
        let mut completed = lock.lock().unwrap();
        *completed = true;
        cvar.notify_all();
        Ok(())
    }
}

/// Running background audio capture + AAC encoding worker for a single track.
pub struct AudioCaptureWorker {
    media_type: SendMediaType,
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl AudioCaptureWorker {
    pub fn clone_media_type(&self) -> Result<SendMediaType> {
        SendMediaType::from_media_type(self.media_type.as_inner())
    }

    pub fn stop_and_join(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioCaptureWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Lightweight microphone capture worker that feeds 48 kHz stereo PCM directly into `SharedMicPcm`
/// for single-track mixing into Track 1 (no separate AAC encoder needed!).
pub struct MicMixerWorker {
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl MicMixerWorker {
    pub fn stop_and_join(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MicMixerWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Spawns Audio Track 1 (System Loopback or Process Loopback) on a dedicated capture + AAC thread.
/// When `mic_mixer` is `Some`, microphone PCM is mixed into Track 1 with soft clipping prior to AAC encoding.
#[allow(clippy::too_many_arguments)]
pub fn spawn_game_audio_worker(
    mode: AudioMode,
    audio_bitrate_kbps: u32,
    session_start: Instant,
    ring_buffer: Arc<RingBuffer>,
    live_hub: LivePacketHub,
    mic_mixer: Option<SharedMicPcm>,
    system_controls: Arc<SystemAudioRuntimeControls>,
    stop_flag: Arc<AtomicBool>,
) -> Result<Option<(AudioCaptureWorker, Option<u32>)>> {
    match mode {
        AudioMode::Off => {
            info!("Audio Track 1 (Game/System) disabled");
            Ok(None)
        }
        AudioMode::SystemLoopback { device_id } => spawn_worker_common(
            AudioTrack::GameSystem,
            "audio-system".to_string(),
            WorkerSource::SystemLoopback(device_id),
            audio_bitrate_kbps,
            session_start,
            ring_buffer,
            live_hub,
            mic_mixer,
            None,
            Some(system_controls),
            stop_flag,
        )
        .map(|w| Some((w, None))),
        AudioMode::ProcessLoopback { target_pid } => {
            let Some(pid) = target_pid else {
                info!(
                    "WASAPI Process Loopback waiting for an active game/application window (ignoring shell & rust-replay)"
                );
                return Ok(None);
            };
            let worker = spawn_process_loopback_worker(
                pid,
                audio_bitrate_kbps,
                session_start,
                ring_buffer,
                live_hub,
                mic_mixer,
                system_controls,
                stop_flag,
            )?;
            Ok(Some((worker, Some(pid))))
        }
    }
}

/// Spawns a Process Loopback worker targeting a specific PID.
#[allow(clippy::too_many_arguments)]
pub fn spawn_process_loopback_worker(
    target_pid: u32,
    audio_bitrate_kbps: u32,
    session_start: Instant,
    ring_buffer: Arc<RingBuffer>,
    live_hub: LivePacketHub,
    mic_mixer: Option<SharedMicPcm>,
    system_controls: Arc<SystemAudioRuntimeControls>,
    stop_flag: Arc<AtomicBool>,
) -> Result<AudioCaptureWorker> {
    info!(
        target_pid,
        "Initializing WASAPI Process Loopback (INCLUDE_TARGET_PROCESS_TREE)"
    );
    spawn_worker_common(
        AudioTrack::GameSystem,
        format!("audio-pid-{target_pid}"),
        WorkerSource::ProcessLoopback(target_pid),
        audio_bitrate_kbps,
        session_start,
        ring_buffer,
        live_hub,
        mic_mixer,
        None,
        Some(system_controls),
        stop_flag,
    )
}

/// Spawns a separate-track AAC Microphone worker (Track 2 when game audio is active, or Track 1
/// when game audio is Off).
#[allow(clippy::too_many_arguments)]
pub fn spawn_mic_separate_worker(
    target_track: AudioTrack,
    mic_device_id: Option<String>,
    audio_bitrate_kbps: u32,
    mic_controls: Arc<MicRuntimeControls>,
    system_controls: Arc<SystemAudioRuntimeControls>,
    session_start: Instant,
    ring_buffer: Arc<RingBuffer>,
    live_hub: LivePacketHub,
    stop_flag: Arc<AtomicBool>,
) -> Option<AudioCaptureWorker> {
    match spawn_worker_common(
        target_track,
        "audio-mic".to_string(),
        WorkerSource::Microphone(mic_device_id),
        audio_bitrate_kbps,
        session_start,
        ring_buffer,
        live_hub,
        None,
        Some(mic_controls),
        Some(system_controls),
        stop_flag,
    ) {
        Ok(worker) => Some(worker),
        Err(err) => {
            warn!(
                error = %err,
                "Microphone unavailable or not connected; skipping microphone capture without error"
            );
            None
        }
    }
}

/// Spawns a PCM-only Microphone capture worker that feeds `SharedMicPcm` for real-time mixing
/// into Track 1 (default mode so Windows Media Player / Discord / browsers hear both game and voice).
pub fn spawn_mic_mixer_worker(
    mic_device_id: Option<String>,
    mic_controls: Arc<MicRuntimeControls>,
    mic_pcm: SharedMicPcm,
    stop_flag: Arc<AtomicBool>,
) -> Option<MicMixerWorker> {
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
    let stop_for_worker = Arc::clone(&stop_flag);

    let handle = match thread::Builder::new()
        .name("audio-mic-mix".to_string())
        .spawn(move || {
            if let Err(err) = run_mic_mixer_thread(
                mic_device_id.as_deref(),
                mic_controls,
                mic_pcm,
                stop_for_worker,
                init_tx,
            ) {
                error!(error = %err, "Microphone mixer worker terminated with error");
            }
        }) {
        Ok(h) => h,
        Err(err) => {
            warn!(?err, "Failed to spawn microphone mixer thread");
            return None;
        }
    };

    match init_rx.recv() {
        Ok(Ok(())) => Some(MicMixerWorker {
            stop_flag,
            join_handle: Some(handle),
        }),
        Ok(Err(err)) => {
            let _ = handle.join();
            warn!(
                error = %err,
                "Microphone unavailable or not connected; continuing with game audio only"
            );
            None
        }
        Err(_) => {
            let _ = handle.join();
            warn!("Microphone mixer thread exited before initialization completed");
            None
        }
    }
}

#[derive(Clone)]
enum WorkerSource {
    SystemLoopback(Option<String>),
    ProcessLoopback(u32),
    Microphone(Option<String>),
}

#[allow(clippy::too_many_arguments)]
fn spawn_worker_common(
    track: AudioTrack,
    thread_name: String,
    source: WorkerSource,
    audio_bitrate_kbps: u32,
    session_start: Instant,
    ring_buffer: Arc<RingBuffer>,
    live_hub: LivePacketHub,
    mic_mixer: Option<SharedMicPcm>,
    mic_controls: Option<Arc<MicRuntimeControls>>,
    system_controls: Option<Arc<SystemAudioRuntimeControls>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<AudioCaptureWorker> {
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<SendMediaType>>(1);
    let stop_for_worker = Arc::clone(&stop_flag);

    let name_for_log = thread_name.clone();
    let handle = thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            if let Err(err) = run_audio_thread(
                track,
                &name_for_log,
                source,
                audio_bitrate_kbps,
                session_start,
                ring_buffer,
                live_hub,
                mic_mixer,
                mic_controls,
                system_controls,
                stop_for_worker,
                init_tx,
            ) {
                error!(track = %name_for_log, error = %err, "Audio capture worker terminated with error");
            }
        })
        .context("Failed to spawn audio capture thread")?;

    match init_rx.recv() {
        Ok(Ok(media_type)) => Ok(AudioCaptureWorker {
            media_type,
            stop_flag,
            join_handle: Some(handle),
        }),
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => {
            let _ = handle.join();
            bail!("Audio capture thread exited before completing initialization");
        }
    }
}

struct ThreadComGuard;

impl ThreadComGuard {
    fn init() -> Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() {
                return Err(windows::core::Error::from(hr))
                    .context("Audio thread CoInitializeEx(COINIT_MULTITHREADED) failed");
            }
        }
        Ok(Self)
    }
}

impl Drop for ThreadComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

/// Returns `true` for WASAPI errors indicating an audio device was unplugged, disabled,
/// switched by Windows, or the Windows Audio service restarted.
#[inline]
fn is_wasapi_device_lost(hr: HRESULT) -> bool {
    hr == AUDCLNT_E_DEVICE_INVALIDATED
        || hr == AUDCLNT_E_SERVICE_NOT_RUNNING
        || hr == AUDCLNT_E_ENDPOINT_CREATE_FAILED
        || hr == AUDCLNT_E_RESOURCES_INVALIDATED
}

fn open_worker_source(
    source: &WorkerSource,
) -> Result<(IAudioClient, IAudioCaptureClient, SourceFormat, String)> {
    let (audio_client, capture_client, src_fmt, dev_name) = match source {
        WorkerSource::SystemLoopback(device_id) => init_system_loopback(device_id.as_deref())?,
        WorkerSource::ProcessLoopback(pid) => {
            let (c, cap, fmt) = init_process_loopback(*pid)?;
            (c, cap, fmt, format!("Process PID {pid}"))
        }
        WorkerSource::Microphone(device_id) => init_microphone(device_id.as_deref())?,
    };
    unsafe {
        audio_client
            .Start()
            .context("IAudioClient::Start failed")?;
    }
    Ok((audio_client, capture_client, src_fmt, dev_name))
}

fn run_mic_mixer_thread(
    device_id: Option<&str>,
    mic_controls: Arc<MicRuntimeControls>,
    mic_pcm: SharedMicPcm,
    stop_flag: Arc<AtomicBool>,
    init_tx: std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    let _com = match ThreadComGuard::init() {
        Ok(g) => g,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow::anyhow!("{e:#}")));
            return Err(e);
        }
    };

    let (init_client, init_cap, mut src_fmt, mut dev_name) = match init_microphone(device_id) {
        Ok(v) => v,
        Err(err) => {
            let _ = init_tx.send(Err(anyhow::anyhow!("{err:#}")));
            return Err(err);
        }
    };

    if let Err(err) = unsafe { init_client.Start().context("Mic IAudioClient::Start failed") } {
        let _ = init_tx.send(Err(anyhow::anyhow!("{err:#}")));
        return Err(err);
    }

    info!(
        device = %dev_name,
        src_rate = src_fmt.sample_rate,
        src_channels = src_fmt.channels,
        src_encoding = ?src_fmt.encoding,
        mode = "mixed-into-track-1",
        "WASAPI microphone capture started"
    );
    let _ = init_tx.send(Ok(()));

    let mut active_stream: Option<(IAudioClient, IAudioCaptureClient)> = Some((init_client, init_cap));
    let mut last_reconnect_attempt = Instant::now();
    let mut resampler = StereoLinearResampler::new(src_fmt.sample_rate);
    let mut denoiser = MicDenoiser::new();
    let mut gate_state = NoiseGateState::new();
    let mut temp_stereo_src: Vec<i16> = Vec::with_capacity(4096);
    let mut temp_48k: Vec<i16> = Vec::with_capacity(4096);
    let mut denoised_48k: Vec<i16> = Vec::with_capacity(4096);
    let mut total_frames_captured: u64 = 0;

    while !stop_flag.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(6));

        // Attempt automatic hot-plug reconnect every 500 ms if the microphone was unplugged.
        if active_stream.is_none() {
            mic_controls.update_peak(0.0);
            if last_reconnect_attempt.elapsed() >= Duration::from_millis(500) {
                last_reconnect_attempt = Instant::now();
                if let Ok((new_client, new_cap, new_fmt, new_name)) = init_microphone(device_id) {
                    if unsafe { new_client.Start() }.is_ok() {
                        src_fmt = new_fmt;
                        dev_name = new_name;
                        resampler = StereoLinearResampler::new(src_fmt.sample_rate);
                        active_stream = Some((new_client, new_cap));
                        info!(
                            device = %dev_name,
                            src_rate = src_fmt.sample_rate,
                            "WASAPI microphone reconnected after hot-plug / device change"
                        );
                    }
                }
            }
            continue;
        }

        let mut device_lost = false;
        if let Some((_, ref capture_client)) = active_stream {
            loop {
                let next_frames = match unsafe { capture_client.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(err) if is_wasapi_device_lost(err.code()) => {
                        warn!(
                            device = %dev_name,
                            error = ?err,
                            "WASAPI microphone invalidated/unplugged; waiting to reconnect automatically"
                        );
                        device_lost = true;
                        break;
                    }
                    Err(_) => break,
                };
                if next_frames == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;

                let get_res = unsafe {
                    capture_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                };
                if let Err(err) = get_res {
                    if is_wasapi_device_lost(err.code()) {
                        warn!(
                            device = %dev_name,
                            error = ?err,
                            "WASAPI microphone invalidated during GetBuffer; waiting to reconnect automatically"
                        );
                        device_lost = true;
                    } else {
                        warn!(error = ?err, "Mic IAudioCaptureClient::GetBuffer failed");
                    }
                    break;
                }

                temp_stereo_src.clear();
                temp_48k.clear();

                if num_frames > 0 {
                    let is_silent =
                        (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
                    if is_silent {
                        temp_stereo_src.resize(num_frames as usize * 2, 0);
                    } else {
                        let byte_len = num_frames as usize * src_fmt.block_align as usize;
                        let raw = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                        decode_to_stereo_i16(
                            raw,
                            num_frames as usize,
                            src_fmt,
                            &mut temp_stereo_src,
                        );
                    }

                    // Pipeline order: WASAPI 48 kHz -> RNNoise (Wet/Dry) -> mic_gain -> Noise Gate -> VU & mix.
                    resampler.push_stereo_frames(&temp_stereo_src, &mut temp_48k);
                    denoiser.process_stereo_48k(
                        &temp_48k,
                        mic_controls.noise_suppression(),
                        mic_controls.noise_suppression_strength(),
                        mic_controls.is_muted(),
                        &mut denoised_48k,
                    );
                    if !denoised_48k.is_empty() {
                        let peak = apply_gain_gate_and_measure(
                            &mut denoised_48k,
                            mic_controls.gain(),
                            mic_controls.is_muted(),
                            mic_controls.noise_gate(),
                            &mut gate_state,
                        );
                        mic_controls.update_peak(peak);
                        mic_pcm.push(&denoised_48k);
                        total_frames_captured += (denoised_48k.len() / 2) as u64;
                    }
                }

                unsafe {
                    let _ = capture_client.ReleaseBuffer(num_frames);
                }
            }
        }

        if device_lost {
            if let Some((old_client, _)) = active_stream.take() {
                unsafe {
                    let _ = old_client.Stop();
                }
            }
            mic_controls.update_peak(0.0);
            last_reconnect_attempt = Instant::now();
        }
    }

    if let Some((audio_client, _)) = active_stream {
        unsafe {
            let _ = audio_client.Stop();
        }
    }

    let max_peak = mic_controls.session_max_peak();
    info!(
        device = %dev_name,
        captured_frames_48k = total_frames_captured,
        mic_peak_max = format_args!("{:.4}", max_peak),
        mic_signal_detected = max_peak > 0.0005,
        "WASAPI microphone mixer worker stopped cleanly"
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_audio_thread(
    track: AudioTrack,
    label: &str,
    source: WorkerSource,
    audio_bitrate_kbps: u32,
    session_start: Instant,
    ring_buffer: Arc<RingBuffer>,
    live_hub: LivePacketHub,
    mic_mixer: Option<SharedMicPcm>,
    mic_controls: Option<Arc<MicRuntimeControls>>,
    system_controls: Option<Arc<SystemAudioRuntimeControls>>,
    stop_flag: Arc<AtomicBool>,
    init_tx: std::sync::mpsc::SyncSender<Result<SendMediaType>>,
) -> Result<()> {
    let _com = match ThreadComGuard::init() {
        Ok(g) => g,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow::anyhow!("{e:#}")));
            return Err(e);
        }
    };

    let init_res = (|| -> Result<(
        IAudioClient,
        IAudioCaptureClient,
        SourceFormat,
        AacEncoder,
        SendMediaType,
        String,
    )> {
        let (audio_client, capture_client, src_fmt, dev_name) = open_worker_source(&source)?;
        let encoder = AacEncoder::new(label, audio_bitrate_kbps)?;
        let out_media_type = encoder.clone_output_media_type()?;

        info!(
            track = label,
            device = %dev_name,
            src_rate = src_fmt.sample_rate,
            src_channels = src_fmt.channels,
            src_encoding = ?src_fmt.encoding,
            mic_mixed_in = mic_mixer.is_some(),
            "WASAPI audio stream started"
        );

        Ok((
            audio_client,
            capture_client,
            src_fmt,
            encoder,
            out_media_type,
            dev_name,
        ))
    })();

    let (init_client, init_cap, mut src_fmt, mut encoder, mut dev_name) = match init_res {
        Ok(v) => {
            let _ = init_tx.send(Ok(v.4));
            (v.0, v.1, v.2, v.3, v.5)
        }
        Err(err) => {
            let _ = init_tx.send(Err(anyhow::anyhow!("{err:#}")));
            return Err(err);
        }
    };

    let mut active_stream: Option<(IAudioClient, IAudioCaptureClient)> = Some((init_client, init_cap));
    let mut last_reconnect_attempt = Instant::now();
    let mut resampler = StereoLinearResampler::new(src_fmt.sample_rate);
    let mut mic_denoiser = mic_controls.as_ref().map(|_| MicDenoiser::new());
    let mut gate_state = NoiseGateState::new();
    let mut temp_stereo_src: Vec<i16> = Vec::with_capacity(4096);
    let mut temp_mic_48k: Vec<i16> = Vec::with_capacity(4096);
    let mut denoised_mic_48k: Vec<i16> = Vec::with_capacity(4096);
    let mut pcm_48k_fifo: Vec<i16> = Vec::with_capacity(8192);

    let initial_elapsed_ns = session_start.elapsed().as_nanos();
    let mut samples_emitted_48k: u64 =
        ((initial_elapsed_ns * AUDIO_SAMPLE_RATE as u128) / 1_000_000_000) as u64;

    let mut packets_encoded: u64 = 0;
    let mut silent_fill_frames: u64 = 0;

    while !stop_flag.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(8));

        let mut received_any_wasapi = false;

        // If the audio endpoint was unplugged/invalidated, keep filling silence on timeline below
        // and try reconnecting cleanly every 500 ms.
        if active_stream.is_none() {
            if last_reconnect_attempt.elapsed() >= Duration::from_millis(500) {
                last_reconnect_attempt = Instant::now();
                if let Ok((new_client, new_cap, new_fmt, new_name)) = open_worker_source(&source) {
                    src_fmt = new_fmt;
                    dev_name = new_name;
                    resampler = StereoLinearResampler::new(src_fmt.sample_rate);
                    active_stream = Some((new_client, new_cap));
                    info!(
                        track = label,
                        device = %dev_name,
                        src_rate = src_fmt.sample_rate,
                        "WASAPI audio stream reconnected cleanly after device change"
                    );
                }
            }
        }

        let mut device_lost = false;
        if let Some((_, ref capture_client)) = active_stream {
            loop {
                let next_packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(e) if is_wasapi_device_lost(e.code()) => {
                        warn!(
                            track = label,
                            device = %dev_name,
                            error = ?e,
                            "WASAPI audio device invalidated/disconnected; switching to silence-fill and auto-reconnecting"
                        );
                        device_lost = true;
                        break;
                    }
                    Err(e) => {
                        warn!(track = label, error = ?e, "IAudioCaptureClient::GetNextPacketSize error");
                        break;
                    }
                };
                if next_packet_frames == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;

                let get_res = unsafe {
                    capture_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                };
                if let Err(err) = get_res {
                    if is_wasapi_device_lost(err.code()) {
                        warn!(
                            track = label,
                            device = %dev_name,
                            error = ?err,
                            "WASAPI audio device invalidated during GetBuffer; switching to silence-fill and auto-reconnecting"
                        );
                        device_lost = true;
                    } else {
                        warn!(track = label, error = ?err, "IAudioCaptureClient::GetBuffer failed");
                    }
                    break;
                }

                received_any_wasapi = true;
                temp_stereo_src.clear();

                if num_frames > 0 {
                    let is_silent =
                        (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
                    if is_silent {
                        temp_stereo_src.resize(num_frames as usize * 2, 0);
                    } else {
                        let byte_len = num_frames as usize * src_fmt.block_align as usize;
                        let raw = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                        decode_to_stereo_i16(
                            raw,
                            num_frames as usize,
                            src_fmt,
                            &mut temp_stereo_src,
                        );
                    }

                    // If this thread IS a standalone microphone track:
                    // WASAPI 48 kHz -> RNNoise (Wet/Dry) -> mic_gain -> Noise Gate -> VU-meter & AAC.
                    if let Some(ref ctrl) = mic_controls {
                        temp_mic_48k.clear();
                        resampler.push_stereo_frames(&temp_stereo_src, &mut temp_mic_48k);
                        if let Some(ref mut denoiser) = mic_denoiser {
                            denoiser.process_stereo_48k(
                                &temp_mic_48k,
                                ctrl.noise_suppression(),
                                ctrl.noise_suppression_strength(),
                                ctrl.is_muted(),
                                &mut denoised_mic_48k,
                            );
                        } else {
                            denoised_mic_48k.clear();
                            denoised_mic_48k.extend_from_slice(&temp_mic_48k);
                        }
                        if !denoised_mic_48k.is_empty() {
                            let peak = apply_gain_gate_and_measure(
                                &mut denoised_mic_48k,
                                ctrl.gain(),
                                ctrl.is_muted(),
                                ctrl.noise_gate(),
                                &mut gate_state,
                            );
                            ctrl.update_peak(peak);
                            pcm_48k_fifo.extend_from_slice(&denoised_mic_48k);
                        }
                    } else {
                        let start_idx = pcm_48k_fifo.len();
                        resampler.push_stereo_frames(&temp_stereo_src, &mut pcm_48k_fifo);
                        if let Some(ref sys_ctrl) = system_controls {
                            // Apply game/system volume with soft clipping and update system audio VU-meter
                            // BEFORE mixing microphone voice in, so system_volume only scales game/system audio.
                            let peak = apply_system_volume_and_measure(
                                &mut pcm_48k_fifo[start_idx..],
                                sys_ctrl.volume(),
                            );
                            sys_ctrl.update_peak(peak);
                        }
                    }
                }

                unsafe {
                    let _ = capture_client.ReleaseBuffer(num_frames);
                }
            }
        }

        if device_lost {
            if let Some((old_client, _)) = active_stream.take() {
                unsafe {
                    let _ = old_client.Stop();
                }
            }
            if let Some(ref ctrl) = mic_controls {
                ctrl.update_peak(0.0);
            } else if let Some(ref sys_ctrl) = system_controls {
                sys_ctrl.update_peak(0.0);
            }
            last_reconnect_attempt = Instant::now();
        }

        // Smoothly decay system VU-meter toward 0 when no WASAPI loopback packets arrive (silence).
        if !received_any_wasapi && mic_controls.is_none() {
            if let Some(ref sys_ctrl) = system_controls {
                sys_ctrl.update_peak(0.0);
            }
        }

        // Maintain strict timeline continuity during loopback silence.
        let elapsed_ns = session_start.elapsed().as_nanos();
        let target_samples_48k =
            ((elapsed_ns * AUDIO_SAMPLE_RATE as u128) / 1_000_000_000) as u64;
        let produced_so_far = samples_emitted_48k + (pcm_48k_fifo.len() / 2) as u64;

        let lag = target_samples_48k.saturating_sub(produced_so_far);
        let silence_threshold = if received_any_wasapi { 1920 } else { 720 };
        if lag >= silence_threshold {
            let fill = lag as usize;
            pcm_48k_fifo.resize(pcm_48k_fifo.len() + fill * 2, 0);
            silent_fill_frames += lag;
        }

        // Feed exact 1024-sample AAC frames into the Media Foundation AAC MFT.
        let chunk_i16_len = AAC_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
        let offset_hns = system_controls
            .as_ref()
            .map(|c| c.offset_100ns())
            .unwrap_or(0);
        while pcm_48k_fifo.len() >= chunk_i16_len {
            let base_pts_hns = ((samples_emitted_48k as i128 * 10_000_000)
                / AUDIO_SAMPLE_RATE as i128) as i64;
            let pts_hns = base_pts_hns.saturating_add(offset_hns).max(0);

            // Mix microphone PCM into Track 1 right before AAC encoding when single-track mix is enabled!
            if let Some(ref mixer) = mic_mixer {
                mixer.mix_into(&mut pcm_48k_fifo[..chunk_i16_len]);
            }

            let encoded = encoder.encode_pcm(&pcm_48k_fifo[..chunk_i16_len], pts_hns)?;
            for pkt in encoded {
                packets_encoded += 1;
                let pkt = Arc::new(pkt);
                live_hub.send_audio(track, &pkt);
                ring_buffer.push_audio(track, pkt);
            }
            pcm_48k_fifo.drain(0..chunk_i16_len);
            samples_emitted_48k += AAC_FRAME_SAMPLES as u64;
        }
    }

    if !pcm_48k_fifo.is_empty() {
        let chunk_i16_len = AAC_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
        if pcm_48k_fifo.len() < chunk_i16_len {
            pcm_48k_fifo.resize(chunk_i16_len, 0);
        }
        if let Some(ref mixer) = mic_mixer {
            mixer.mix_into(&mut pcm_48k_fifo[..chunk_i16_len]);
        }
        let offset_hns = system_controls
            .as_ref()
            .map(|c| c.offset_100ns())
            .unwrap_or(0);
        let base_pts_hns =
            ((samples_emitted_48k as i128 * 10_000_000) / AUDIO_SAMPLE_RATE as i128) as i64;
        let pts_hns = base_pts_hns.saturating_add(offset_hns).max(0);
        if let Ok(encoded) = encoder.encode_pcm(&pcm_48k_fifo[..chunk_i16_len], pts_hns) {
            for pkt in encoded {
                packets_encoded += 1;
                let pkt = Arc::new(pkt);
                live_hub.send_audio(track, &pkt);
                ring_buffer.push_audio(track, pkt);
            }
        }
    }

    if let Ok(drained) = encoder.drain() {
        for pkt in drained {
            packets_encoded += 1;
            let pkt = Arc::new(pkt);
            live_hub.send_audio(track, &pkt);
            ring_buffer.push_audio(track, pkt);
        }
    }

    if let Some((audio_client, _)) = active_stream {
        unsafe {
            let _ = audio_client.Stop();
        }
    }

    if let Some(ref ctrl) = mic_controls {
        let max_peak = ctrl.session_max_peak();
        info!(
            track = label,
            device = %dev_name,
            aac_packets = packets_encoded,
            mic_peak_max = format_args!("{:.4}", max_peak),
            mic_signal_detected = max_peak > 0.0005,
            "WASAPI standalone microphone worker stopped cleanly"
        );
    } else {
        info!(
            track = label,
            aac_packets = packets_encoded,
            silent_fill_ms = format_args!(
                "{:.1}",
                silent_fill_frames as f64 * 1000.0 / AUDIO_SAMPLE_RATE as f64
            ),
            "WASAPI audio worker stopped cleanly"
        );
    }
    Ok(())
}

fn init_system_loopback(
    device_id: Option<&str>,
) -> Result<(IAudioClient, IAudioCaptureClient, SourceFormat, String)> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator) failed")?
    };
    let device = if let Some(id) = device_id.filter(|s| !s.trim().is_empty()) {
        let wide_id = HSTRING::from(id);
        match unsafe { enumerator.GetDevice(&wide_id) } {
            Ok(dev) => dev,
            Err(err) => {
                warn!(
                    device_id = id,
                    error = ?err,
                    "Configured output device unavailable; falling back to default render endpoint"
                );
                unsafe {
                    enumerator
                        .GetDefaultAudioEndpoint(eRender, eConsole)
                        .context("GetDefaultAudioEndpoint(eRender, eConsole) failed")?
                }
            }
        }
    } else {
        unsafe {
            enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("GetDefaultAudioEndpoint(eRender, eConsole) failed")?
        }
    };

    let dev_name =
        get_device_friendly_name(&device).unwrap_or_else(|| "Default Render Loopback".to_string());

    let audio_client: IAudioClient = unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) for SystemLoopback failed")?
    };

    let mix_fmt_ptr = unsafe {
        audio_client
            .GetMixFormat()
            .context("IAudioClient::GetMixFormat failed")?
    };
    let src_fmt = parse_wave_format(mix_fmt_ptr);

    let init_res = unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            1_000_000,
            0,
            mix_fmt_ptr,
            None,
        )
    };
    unsafe {
        CoTaskMemFree(Some(mix_fmt_ptr as *const _));
    }
    init_res.context("IAudioClient::Initialize(AUDCLNT_STREAMFLAGS_LOOPBACK) failed")?;

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .context("IAudioClient::GetService(IAudioCaptureClient) failed")?
    };
    Ok((audio_client, capture_client, src_fmt?, dev_name))
}

fn init_process_loopback(target_pid: u32) -> Result<(IAudioClient, IAudioCaptureClient, SourceFormat)> {
    let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: target_pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    let prop_variant = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS)
                            as *mut u8,
                    },
                },
            }),
        },
    });

    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackHandler {
        done: Arc::clone(&done),
    }
    .into();

    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop_variant),
            &handler,
        )
        .context("ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK) failed")?
    };

    {
        let (lock, cvar) = &*done;
        let guard = lock.lock().unwrap();
        let (guard, timeout) = cvar
            .wait_timeout_while(guard, Duration::from_secs(5), |completed| !*completed)
            .unwrap();
        if timeout.timed_out() && !*guard {
            bail!("Timed out waiting for ActivateAudioInterfaceAsync(ProcessLoopback)");
        }
    }

    let mut activate_hr = HRESULT(0);
    let mut activated_iface: Option<IUnknown> = None;
    unsafe {
        operation
            .GetActivateResult(&mut activate_hr, &mut activated_iface)
            .context("IActivateAudioInterfaceAsyncOperation::GetActivateResult failed")?;
    }
    activate_hr
        .ok()
        .context("Process Loopback activation HRESULT failed")?;

    let audio_client: IAudioClient = activated_iface
        .context("Process Loopback returned null IUnknown")?
        .cast()
        .context("Failed to cast Process Loopback interface to IAudioClient")?;

    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: AUDIO_CHANNELS as u16,
        nSamplesPerSec: AUDIO_SAMPLE_RATE,
        nAvgBytesPerSec: AUDIO_SAMPLE_RATE * AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8),
        nBlockAlign: (AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8)) as u16,
        wBitsPerSample: AUDIO_BITS_PER_SAMPLE as u16,
        cbSize: 0,
    };

    unsafe {
        audio_client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                1_000_000,
                0,
                &wfx,
                None,
            )
            .context("IAudioClient::Initialize(ProcessLoopback) failed")?;
    }

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .context("IAudioClient::GetService(IAudioCaptureClient) for ProcessLoopback failed")?
    };

    let src_fmt = SourceFormat {
        sample_rate: AUDIO_SAMPLE_RATE,
        channels: AUDIO_CHANNELS as u16,
        block_align: wfx.nBlockAlign,
        encoding: SampleEncoding::Int16,
    };

    debug!(target_pid, "Process Loopback IAudioClient initialized");
    Ok((audio_client, capture_client, src_fmt))
}

/// Initializes a WASAPI microphone endpoint (`eCapture`).
/// When `device_id` is `None`, prefers `eCommunications` (headset/voice mic) first and falls back to `eConsole`.
fn init_microphone(
    device_id: Option<&str>,
) -> Result<(IAudioClient, IAudioCaptureClient, SourceFormat, String)> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator) failed")?
    };

    let open_default = || -> Result<IMMDevice> {
        unsafe {
            enumerator
                .GetDefaultAudioEndpoint(eCapture, eCommunications)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                .context("No default microphone endpoint found (eCommunications / eConsole)")
        }
    };

    let device = if let Some(id) = device_id.filter(|s| !s.is_empty()) {
        let wide_id = HSTRING::from(id);
        match unsafe { enumerator.GetDevice(&wide_id) } {
            Ok(dev) => dev,
            Err(err) => {
                warn!(
                    device_id = id,
                    ?err,
                    "Selected microphone not found; falling back to default communications/console microphone"
                );
                open_default()?
            }
        }
    } else {
        open_default()?
    };

    let friendly_name =
        get_device_friendly_name(&device).unwrap_or_else(|| "Default Microphone".to_string());

    let audio_client: IAudioClient = unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) for Microphone failed")?
    };

    let mix_fmt_ptr = unsafe {
        audio_client
            .GetMixFormat()
            .context("Microphone IAudioClient::GetMixFormat failed")?
    };
    let src_fmt = parse_wave_format(mix_fmt_ptr);

    let init_res = unsafe {
        audio_client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix_fmt_ptr, None)
    };
    unsafe {
        CoTaskMemFree(Some(mix_fmt_ptr as *const _));
    }
    init_res.context("Microphone IAudioClient::Initialize failed")?;

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .context("Microphone IAudioClient::GetService(IAudioCaptureClient) failed")?
    };
    Ok((audio_client, capture_client, src_fmt?, friendly_name))
}

fn parse_wave_format(wfx_ptr: *const WAVEFORMATEX) -> Result<SourceFormat> {
    if wfx_ptr.is_null() {
        bail!("WASAPI GetMixFormat returned null WAVEFORMATEX");
    }
    let wfx = unsafe { *wfx_ptr };
    let tag = wfx.wFormatTag;
    let bits = wfx.wBitsPerSample;

    let encoding = if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        SampleEncoding::Float32
    } else if tag == WAVE_FORMAT_PCM as u16 {
        match bits {
            16 => SampleEncoding::Int16,
            24 => SampleEncoding::Int24,
            32 => SampleEncoding::Int32,
            other => bail!("Unsupported PCM bit depth: {other}"),
        }
    } else if tag == WAVE_FORMAT_EXTENSIBLE && wfx.cbSize >= 22 {
        let ext = unsafe { *(wfx_ptr as *const WAVEFORMATEXTENSIBLE) };
        let subformat = ext.SubFormat;
        if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            SampleEncoding::Float32
        } else if subformat == KSDATAFORMAT_SUBTYPE_PCM {
            match bits {
                16 => SampleEncoding::Int16,
                24 => SampleEncoding::Int24,
                32 => SampleEncoding::Int32,
                other => bail!("Unsupported extensible PCM bit depth: {other}"),
            }
        } else {
            bail!("Unsupported WAVEFORMATEXTENSIBLE SubFormat: {subformat:?} ({bits}-bit)");
        }
    } else {
        bail!("Unsupported WAVEFORMATEX wFormatTag={tag}, bits={bits}");
    };

    Ok(SourceFormat {
        sample_rate: wfx.nSamplesPerSec,
        channels: wfx.nChannels,
        block_align: wfx.nBlockAlign,
        encoding,
    })
}

fn decode_to_stereo_i16(raw: &[u8], num_frames: usize, fmt: SourceFormat, out: &mut Vec<i16>) {
    let ch = fmt.channels as usize;
    let frame_stride = fmt.block_align as usize;
    if ch == 0 || frame_stride == 0 {
        return;
    }

    let bytes_per_sample = frame_stride / ch;
    out.reserve(num_frames * 2);

    for f in 0..num_frames {
        let base = f * frame_stride;
        if base + frame_stride > raw.len() {
            break;
        }

        let sample_at = |c: usize| -> i16 {
            let off = base + c * bytes_per_sample;
            match fmt.encoding {
                SampleEncoding::Float32 => {
                    let v = f32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
                    (v.clamp(-1.0, 1.0) * 32767.0).round() as i16
                }
                SampleEncoding::Int16 => i16::from_le_bytes([raw[off], raw[off + 1]]),
                SampleEncoding::Int24 => i16::from_le_bytes([raw[off + 1], raw[off + 2]]),
                SampleEncoding::Int32 => {
                    let v = i32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
                    (v >> 16) as i16
                }
            }
        };

        if ch == 1 {
            // Mono microphone -> duplicate cleanly into both stereo channels.
            let s = sample_at(0);
            out.push(s);
            out.push(s);
        } else {
            out.push(sample_at(0));
            out.push(sample_at(1));
        }
    }
}
