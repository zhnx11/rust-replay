use std::collections::{HashMap, VecDeque};
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nnnoiseless::DenoiseState;
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY, S_OK, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_ENDPOINT_CREATE_FAILED,
    AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, AudioSessionStateActive, AudioSessionStateExpired,
    DEVICE_STATE_ACTIVE, EDataFlow, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IAudioSessionControl2, IAudioSessionManager2, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    eCapture, eCommunications, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup};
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
    AAC_FRAME_SAMPLES, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioTrack, RingBuffer, RnnoiseMode,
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
    session_max_peak_bits: AtomicU32,
    volume_bits: AtomicU32,
    offset_ms: AtomicI32,
}

impl SystemAudioRuntimeControls {
    pub fn new(initial_volume: f32, initial_offset_ms: i32) -> Self {
        Self {
            peak_bits: AtomicU32::new(0.0f32.to_bits()),
            session_max_peak_bits: AtomicU32::new(0.0f32.to_bits()),
            volume_bits: AtomicU32::new(initial_volume.clamp(0.0, 1.5).to_bits()),
            offset_ms: AtomicI32::new(initial_offset_ms.clamp(-200, 200)),
        }
    }

    pub fn peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.load(Ordering::Relaxed))
    }

    pub fn session_max_peak(&self) -> f32 {
        f32::from_bits(self.session_max_peak_bits.load(Ordering::Relaxed))
    }

    pub fn reset_peak(&self) {
        self.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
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
    rnnoise_mode: AtomicU8,
}

impl MicRuntimeControls {
    pub fn new(
        initial_gain: f32,
        initial_noise_gate: f32,
        initial_noise_suppression: bool,
        initial_noise_suppression_strength: f32,
    ) -> Self {
        let initial_mode = if initial_noise_suppression && initial_noise_suppression_strength > 0.01
        {
            RnnoiseMode::IdleSkip
        } else {
            RnnoiseMode::Off
        };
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
            rnnoise_mode: AtomicU8::new(initial_mode.as_u8()),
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
            self.rnnoise_mode
                .store(RnnoiseMode::Muted.as_u8(), Ordering::Relaxed);
        }
    }

    pub fn set_rnnoise_mode(&self, mode: RnnoiseMode) {
        self.rnnoise_mode.store(mode.as_u8(), Ordering::Relaxed);
    }

    pub fn rnnoise_mode(&self) -> RnnoiseMode {
        if self.is_muted() {
            return RnnoiseMode::Muted;
        }
        if !self.noise_suppression() || self.noise_suppression_strength() <= 0.01 {
            return RnnoiseMode::Off;
        }
        RnnoiseMode::from_u8(self.rnnoise_mode.load(Ordering::Relaxed))
    }

    pub fn rnnoise_status_label(&self) -> &'static str {
        self.rnnoise_mode().as_str()
    }
}

/// Silence peak threshold (~-55 dBFS, 60 / 32768) below which RNNoise skips neural inference
/// after `RNNOISE_SILENCE_HOLD_FRAMES` (150 ms) of continuous silence so idle mics burn 0% CPU.
const RNNOISE_SILENCE_PEAK: f32 = 60.0;
const RNNOISE_SILENCE_HOLD_FRAMES: u32 = 15; // 15 * 10 ms = 150 ms tail for smooth GRU settle
/// 64-sample (~1.33 ms at 48 kHz) linear crossfade applied on the first active frame when waking
/// from silence-skip so silence -> speech transitions are completely click-free.
const RNNOISE_WAKE_XFADE_SAMPLES: usize = 64;

/// Lightweight neural RNNoise microphone denoiser (`nnnoiseless`) operating on 48 kHz mono blocks
/// of 480 samples (10 ms) with Wet/Dry mixing to suppress keyboard clicks & hum while preserving
/// natural voice timbre. Completely bypassed (0% CPU) when disabled, muted, `strength <= 0.01`,
/// or during sustained near-digital silence (< -55 dBFS).
struct MicDenoiser {
    state: Box<DenoiseState<'static>>,
    /// Contiguous mono f32 accumulation buffer (avoids per-sample `VecDeque` wraparound checks).
    mono_buf: Vec<f32>,
    mono_read_pos: usize,
    out_buf: [f32; DenoiseState::FRAME_SIZE],
    silent_frames_streak: u32,
    was_in_silence_skip: bool,
}

impl MicDenoiser {
    fn new() -> Self {
        Self {
            state: DenoiseState::new(),
            mono_buf: Vec::with_capacity(DenoiseState::FRAME_SIZE * 4),
            mono_read_pos: 0,
            out_buf: [0.0; DenoiseState::FRAME_SIZE],
            silent_frames_streak: 0,
            was_in_silence_skip: false,
        }
    }

    fn process_stereo_48k(
        &mut self,
        stereo_in: &[i16],
        enabled: bool,
        strength: f32,
        muted: bool,
        stereo_out: &mut Vec<i16>,
    ) -> RnnoiseMode {
        stereo_out.clear();
        if stereo_in.is_empty() {
            return if muted {
                RnnoiseMode::Muted
            } else if !enabled || strength <= 0.01 {
                RnnoiseMode::Off
            } else if self.was_in_silence_skip {
                RnnoiseMode::IdleSkip
            } else {
                RnnoiseMode::Active
            };
        }

        let strength = strength.clamp(0.0, 1.0);
        if muted || !enabled || strength <= 0.01 {
            // Complete zero-CPU bypass when disabled, muted, or Wet/Dry <= 1%.
            self.mono_buf.clear();
            self.mono_read_pos = 0;
            self.silent_frames_streak = 0;
            self.was_in_silence_skip = false;
            stereo_out.extend_from_slice(stereo_in);
            return if muted {
                RnnoiseMode::Muted
            } else {
                RnnoiseMode::Off
            };
        }

        // Convert 48 kHz stereo i16 frames into contiguous mono f32 in [-32768.0, 32767.0].
        let incoming_frames = stereo_in.len() / 2;
        self.mono_buf.reserve(incoming_frames);
        for pair in stereo_in.chunks_exact(2) {
            self.mono_buf.push((pair[0] as f32 + pair[1] as f32) * 0.5);
        }

        let dry_weight = 1.0 - strength;
        // Preserve current IdleSkip state when a sub-frame (< 480 samples) chunk arrives so
        // 44.1 kHz / Bluetooth mics don't flicker back to `Active` between full frames.
        let mut last_mode = if self.was_in_silence_skip {
            RnnoiseMode::IdleSkip
        } else {
            RnnoiseMode::Active
        };
        let available_frames = (self.mono_buf.len() - self.mono_read_pos) / DenoiseState::FRAME_SIZE;
        if available_frames > 0 {
            stereo_out.reserve(available_frames * DenoiseState::FRAME_SIZE * 2);
        }

        while self.mono_buf.len() - self.mono_read_pos >= DenoiseState::FRAME_SIZE {
            let start = self.mono_read_pos;
            let frame_slice = &self.mono_buf[start..start + DenoiseState::FRAME_SIZE];
            self.mono_read_pos += DenoiseState::FRAME_SIZE;

            let mut frame_peak = 0.0f32;
            for &s in frame_slice {
                let a = s.abs();
                if a > frame_peak {
                    frame_peak = a;
                }
            }

            if frame_peak < RNNOISE_SILENCE_PEAK {
                self.silent_frames_streak = self.silent_frames_streak.saturating_add(1);
                if self.silent_frames_streak > RNNOISE_SILENCE_HOLD_FRAMES {
                    // Sustained silence (< -55 dBFS for > 150 ms): skip neural network completely.
                    self.was_in_silence_skip = true;
                    last_mode = RnnoiseMode::IdleSkip;
                    for &s in frame_slice {
                        let s16 = s.clamp(-32768.0, 32767.0).round() as i16;
                        stereo_out.push(s16);
                        stereo_out.push(s16);
                    }
                    continue;
                }
            } else {
                self.silent_frames_streak = 0;
            }

            self.state.process_frame(&mut self.out_buf, frame_slice);
            let wake_xfade = self.was_in_silence_skip;
            self.was_in_silence_skip = false;
            last_mode = RnnoiseMode::Active;

            for (i, (&raw_s, &den_s)) in frame_slice.iter().zip(self.out_buf.iter()).enumerate() {
                let raw = (raw_s / 32768.0).clamp(-1.0, 1.0);
                let denoised = (den_s / 32768.0).clamp(-1.0, 1.0);
                let target_mix = raw * dry_weight + denoised * strength;
                // Click-free 1.33 ms ramp from raw -> denoised on the very first frame after
                // exiting silence-skip.
                let mixed = if wake_xfade && i < RNNOISE_WAKE_XFADE_SAMPLES {
                    let t = (i as f32) / (RNNOISE_WAKE_XFADE_SAMPLES as f32);
                    raw * (1.0 - t) + target_mix * t
                } else {
                    target_mix
                };
                let s16 = (mixed.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                stereo_out.push(s16);
                stereo_out.push(s16);
            }
        }

        // Compact consumed prefix without reallocating.
        if self.mono_read_pos == self.mono_buf.len() {
            self.mono_buf.clear();
            self.mono_read_pos = 0;
        } else if self.mono_read_pos >= DenoiseState::FRAME_SIZE * 2 {
            let remaining = self.mono_buf.len() - self.mono_read_pos;
            self.mono_buf.copy_within(self.mono_read_pos.., 0);
            self.mono_buf.truncate(remaining);
            self.mono_read_pos = 0;
        }

        last_mode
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
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.extend(stereo_48k.iter().copied());
        if q.len() > MAX_MIC_MIX_QUEUE_I16 {
            let excess = q.len() - MAX_MIC_MIX_QUEUE_I16;
            // Drop even number of samples to preserve L/R stereo alignment.
            let drop_count = excess & !1;
            q.drain(0..drop_count);
        }
    }

    /// Clears any queued microphone PCM samples (used when muted so unmuting resumes
    /// immediately with live audio instead of stale buffered samples).
    pub fn clear(&self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if !q.is_empty() {
            q.clear();
        }
    }

    /// Mixes available microphone PCM samples into `game_chunk` in-place using smooth soft clipping.
    pub fn mix_into(&self, game_chunk: &mut [i16]) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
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

/// Computes the combined peak/RMS amplitude in `[0.0, 1.0]` of an interleaved `i16` PCM buffer.
fn measure_pcm_peak(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut max_abs = 0.0f32;
    let mut sum_sq = 0.0f64;
    for &s in samples {
        let v = (s as f32 / 32768.0).clamp(-1.0, 1.0);
        let a = v.abs();
        if a > max_abs {
            max_abs = a;
        }
        sum_sq += (v as f64) * (v as f64);
    }
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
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

/// Thread-safe multi-app PCM mixer for additional applications (e.g. Discord, Spotify, Brave)
/// captured alongside the active game in `ProcessLoopback` mode.
#[derive(Clone, Default)]
pub struct ExtraAppsMixer {
    active_count: Arc<AtomicUsize>,
    channels: Arc<Mutex<Vec<(u32, String, SharedMicPcm)>>>,
}

impl ExtraAppsMixer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_channel(&self, pid: u32, exe_name: String) -> SharedMicPcm {
        let buf = SharedMicPcm::new();
        let mut guard = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(p, _, _)| *p != pid);
        guard.push((pid, exe_name, buf.clone()));
        self.active_count.store(guard.len(), Ordering::Release);
        buf
    }

    pub fn unregister_pid(&self, pid: u32) {
        let mut guard = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(p, _, _)| *p != pid);
        self.active_count.store(guard.len(), Ordering::Release);
    }

    pub fn clear(&self) {
        let mut guard = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        self.active_count.store(0, Ordering::Release);
    }

    /// Mixes all active extra-app PCM channels into `game_chunk` in-place, scaling by
    /// `system_volume` and using smooth soft clipping (`clamp(-1.0, 1.0)`).
    /// Fast-paths in a single atomic load with zero mutex locks and zero heap allocations when
    /// no extra applications are currently mixed.
    pub fn mix_into(&self, game_chunk: &mut [i16], system_volume: f32) {
        if self.active_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let guard = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            return;
        }
        if system_volume <= 0.0001 {
            for (_, _, ch) in guard.iter() {
                let mut q = ch.queue.lock().unwrap_or_else(|e| e.into_inner());
                let drop_n = q.len().min(game_chunk.len());
                q.drain(0..drop_n);
            }
            return;
        }
        for (_, _, ch) in guard.iter() {
            let mut q = ch.queue.lock().unwrap_or_else(|e| e.into_inner());
            let available = q.len().min(game_chunk.len());
            for dst in game_chunk.iter_mut().take(available) {
                if let Some(raw_s) = q.pop_front() {
                    let scaled = ((raw_s as f32 / 32768.0) * system_volume).clamp(-1.0, 1.0);
                    let extra_i16 = (scaled * 32767.0).round() as i16;
                    *dst = soft_clip_mix(*dst, extra_i16);
                }
            }
        }
    }
}

/// Metadata for an active WASAPI audio endpoint (input microphone or output render device).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    /// Native WASAPI mix format sample rate in Hz (e.g. `48000`, `44100`, or `16000` for Bluetooth HFP).
    pub sample_rate: u32,
}

impl AudioDeviceInfo {
    /// Returns `true` when the endpoint uses a low-quality Bluetooth Hands-Free (HFP/AG Audio)
    /// profile (sample rate <= 16 kHz or name containing Hands-Free / AG Audio).
    pub fn is_hands_free_low_quality(&self) -> bool {
        if self.sample_rate > 0 && self.sample_rate <= 16_000 {
            return true;
        }
        let lower = self.name.to_ascii_lowercase();
        lower.contains("hands-free") || lower.contains("ag audio")
    }
}

/// Metadata for a running application that owns an active/registered WASAPI audio session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSessionAppInfo {
    pub pid: u32,
    pub exe_name: String,
    pub display_name: String,
    pub is_active: bool,
}

/// Enumerates all active WASAPI microphone capture endpoints (`eCapture`, `DEVICE_STATE_ACTIVE`).
pub fn enumerate_microphones() -> Vec<AudioDeviceInfo> {
    enumerate_endpoints_with_com(eCapture, "microphones")
}

/// Enumerates all active WASAPI output render endpoints (`eRender`, `DEVICE_STATE_ACTIVE`).
pub fn enumerate_output_devices() -> Vec<AudioDeviceInfo> {
    enumerate_endpoints_with_com(eRender, "output devices")
}

/// Returns `true` if the current Windows default output (`eRender`) or microphone (`eCapture`)
/// device is running in low-quality Bluetooth Hands-Free mode (<= 16 kHz / AG Audio).
pub fn default_device_is_hands_free(is_capture: bool) -> bool {
    let com_needed = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let res = (|| -> Result<bool> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let device = if is_capture {
            unsafe {
                enumerator
                    .GetDefaultAudioEndpoint(eCapture, eConsole)
                    .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications))?
            }
        } else {
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)? }
        };
        let id = get_device_id(&device).unwrap_or_default();
        let name = get_device_friendly_name(&device).unwrap_or_default();
        let sample_rate = query_device_sample_rate(&device);
        Ok(AudioDeviceInfo {
            id,
            name,
            sample_rate,
        }
        .is_hands_free_low_quality())
    })()
    .unwrap_or(false);
    if com_needed {
        unsafe {
            CoUninitialize();
        }
    }
    res
}

/// Scans all active Windows audio render endpoints via `IAudioSessionManager2` and returns every
/// running user application that has an audio session (excluding `rust-replay.exe`, `Idle`, and
/// system sounds). For multi-process apps (e.g. `Discord.exe`, `chrome.exe`), deduplicates by
/// `.exe` name and prefers the PID with `AudioSessionStateActive`.
pub fn enumerate_audio_session_apps() -> Vec<AudioSessionAppInfo> {
    let com_needed = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let result = enumerate_audio_session_apps_inner().unwrap_or_else(|err| {
        debug!(error = %err, "Failed to enumerate WASAPI audio session apps");
        Vec::new()
    });
    if com_needed {
        unsafe {
            CoUninitialize();
        }
    }
    result
}

/// Finds the best process ID currently owning an audio session for `target_exe` (e.g. `"Discord.exe"`),
/// strictly preferring the PID whose session is `AudioSessionStateActive` so multi-process apps
/// (Discord/Chrome/Brave) always attach to the real audio process rather than a silent renderer.
pub fn find_audio_session_pid_for_exe(target_exe: &str) -> Option<u32> {
    let needle = target_exe.trim();
    if needle.is_empty() {
        return None;
    }
    enumerate_audio_session_apps()
        .into_iter()
        .find(|app| app.exe_name.eq_ignore_ascii_case(needle))
        .map(|app| app.pid)
}

/// Resolves the best PID to pass to WASAPI Process Loopback for a captured application window.
/// - If `window_pid` itself already owns a non-expired WASAPI audio session, keeps `window_pid`.
/// - If another sibling process of the same `exe_name` owns an `AudioSessionStateActive` session
///   (common in multi-process Chromium/Electron/Spotify/launcher apps), selects that active PID.
/// - Otherwise returns `window_pid` immediately (so single-process games attach before their first
///   sound plays), or falls back to any existing audio session for `exe_name` if the window is
///   temporarily hidden/minimized-to-tray.
pub fn resolve_best_audio_pid_for_window(
    window_pid: Option<u32>,
    exe_name: Option<&str>,
) -> Option<u32> {
    let exe_trimmed = exe_name.map(str::trim).filter(|s| !s.is_empty());
    if window_pid.is_none() && exe_trimmed.is_none() {
        return None;
    }

    let com_needed = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let best = resolve_best_audio_pid_inner(window_pid, exe_trimmed);
    if com_needed {
        unsafe {
            CoUninitialize();
        }
    }
    best.or(window_pid)
}

fn resolve_best_audio_pid_inner(window_pid: Option<u32>, exe_name: Option<&str>) -> Option<u32> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let collection =
        unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }.ok()?;
    let dev_count = unsafe { collection.GetCount().unwrap_or(0) };
    let self_pid = std::process::id();

    let mut window_pid_has_session = false;
    let mut active_exe_pid: Option<u32> = None;
    let mut inactive_exe_pid: Option<u32> = None;

    for dev_idx in 0..dev_count {
        let Ok(device) = (unsafe { collection.Item(dev_idx) }) else {
            continue;
        };
        let Ok(session_mgr) =
            (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
        else {
            continue;
        };
        let Ok(session_enum) = (unsafe { session_mgr.GetSessionEnumerator() }) else {
            continue;
        };
        let sess_count = unsafe { session_enum.GetCount().unwrap_or(0) };

        for s_idx in 0..sess_count {
            let Ok(ctrl) = (unsafe { session_enum.GetSession(s_idx) }) else {
                continue;
            };
            let state = unsafe { ctrl.GetState().unwrap_or(AudioSessionStateExpired) };
            if state == AudioSessionStateExpired {
                continue;
            }
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            if unsafe { ctrl2.IsSystemSoundsSession() } == S_OK {
                continue;
            }
            let pid = unsafe { ctrl2.GetProcessId().unwrap_or(0) };
            if pid == 0 || pid == self_pid {
                continue;
            }

            if window_pid == Some(pid) {
                window_pid_has_session = true;
                if state == AudioSessionStateActive {
                    return Some(pid);
                }
            }

            if let Some(target_exe) = exe_name {
                if let Some(proc_exe) = process_exe_name_for_pid(pid) {
                    if proc_exe.eq_ignore_ascii_case(target_exe) {
                        if state == AudioSessionStateActive {
                            active_exe_pid = Some(pid);
                        } else if inactive_exe_pid.is_none() {
                            inactive_exe_pid = Some(pid);
                        }
                    }
                }
            }
        }
    }

    if let Some(active) = active_exe_pid {
        return Some(active);
    }
    if window_pid_has_session {
        return window_pid;
    }
    window_pid.or(inactive_exe_pid)
}

fn enumerate_audio_session_apps_inner() -> Result<Vec<AudioSessionAppInfo>> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator) failed")?
    };
    let collection = unsafe {
        enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .context("IMMDeviceEnumerator::EnumAudioEndpoints(eRender) failed")?
    };
    let dev_count = unsafe { collection.GetCount()? };
    let self_pid = std::process::id();

    let mut by_exe: HashMap<String, AudioSessionAppInfo> = HashMap::new();

    for dev_idx in 0..dev_count {
        let Ok(device) = (unsafe { collection.Item(dev_idx) }) else {
            continue;
        };
        let Ok(session_mgr) =
            (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
        else {
            continue;
        };
        let Ok(session_enum) = (unsafe { session_mgr.GetSessionEnumerator() }) else {
            continue;
        };
        let sess_count = unsafe { session_enum.GetCount().unwrap_or(0) };

        for s_idx in 0..sess_count {
            let Ok(ctrl) = (unsafe { session_enum.GetSession(s_idx) }) else {
                continue;
            };
            let state = unsafe { ctrl.GetState().unwrap_or(AudioSessionStateExpired) };
            if state == AudioSessionStateExpired {
                continue;
            }
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            if unsafe { ctrl2.IsSystemSoundsSession() } == S_OK {
                continue;
            }
            let pid = unsafe { ctrl2.GetProcessId().unwrap_or(0) };
            if pid == 0 || pid == self_pid {
                continue;
            }
            let Some(exe_name) = process_exe_name_for_pid(pid) else {
                continue;
            };
            if is_ignored_system_process(&exe_name) {
                continue;
            }

            let is_active = state == AudioSessionStateActive;
            let raw_display = unsafe {
                ctrl.GetDisplayName().ok().and_then(|pw| {
                    let s = pw.to_string().ok();
                    CoTaskMemFree(Some(pw.0 as *const _));
                    s
                })
            };
            let display_name = clean_session_display_name(raw_display.as_deref(), &exe_name);
            let key = exe_name.to_ascii_lowercase();

            match by_exe.get(&key) {
                Some(existing) if existing.is_active && !is_active => {
                    // Keep the active audio-producing PID over an inactive helper process.
                }
                _ => {
                    by_exe.insert(
                        key,
                        AudioSessionAppInfo {
                            pid,
                            exe_name,
                            display_name,
                            is_active,
                        },
                    );
                }
            }
        }
    }

    let mut apps: Vec<AudioSessionAppInfo> = by_exe.into_values().collect();
    apps.sort_by(|a, b| {
        b.is_active
            .cmp(&a.is_active)
            .then_with(|| {
                a.display_name
                    .to_ascii_lowercase()
                    .cmp(&b.display_name.to_ascii_lowercase())
            })
    });
    Ok(apps)
}

fn clean_session_display_name(raw: Option<&str>, exe_name: &str) -> String {
    if let Some(s) = raw {
        let trimmed = s.trim();
        // Ignore Windows indirect resource paths like "@%SystemRoot%\System32\AudioSrv.Dll,-202".
        if !trimmed.is_empty() && !trimmed.starts_with('@') && !trimmed.contains('\\') {
            return trimmed.to_string();
        }
    }
    let stem = Path::new(exe_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(exe_name);
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => exe_name.to_string(),
    }
}

fn query_device_sample_rate(device: &IMMDevice) -> u32 {
    let Ok(client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }) else {
        return 0;
    };
    let Ok(fmt_ptr) = (unsafe { client.GetMixFormat() }) else {
        return 0;
    };
    let rate = if fmt_ptr.is_null() {
        0
    } else {
        unsafe { (*fmt_ptr).nSamplesPerSec }
    };
    unsafe {
        CoTaskMemFree(Some(fmt_ptr as *const _));
    }
    rate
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
        let sample_rate = query_device_sample_rate(&device);
        devices.push(AudioDeviceInfo {
            id,
            name,
            sample_rate,
        });
    }

    Ok(devices)
}

fn get_default_render_endpoint_id() -> Option<String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
    get_device_id(&device)
}

fn get_default_capture_endpoint_id() -> Option<String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let device = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications))
    }
    .ok()?;
    get_device_id(&device)
}

#[inline]
fn is_device_state_active(device: &IMMDevice) -> bool {
    unsafe {
        device
            .GetState()
            .map(|state| state == DEVICE_STATE_ACTIVE)
            .unwrap_or(false)
    }
}

/// Checks whether the given active render endpoint (or any active render endpoint when `None`)
/// currently has at least one `AudioSessionStateActive` playback session. Used by the dead-stream
/// watchdog to distinguish genuine desktop silence from a hung post-boot WASAPI Loopback client.
fn has_active_render_session_on(endpoint_id: Option<&str>) -> bool {
    let Ok(enumerator) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }) else {
        return false;
    };
    let self_pid = std::process::id();

    let check_device = |device: &IMMDevice| -> bool {
        let Ok(session_mgr) =
            (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
        else {
            return false;
        };
        let Ok(session_enum) = (unsafe { session_mgr.GetSessionEnumerator() }) else {
            return false;
        };
        let sess_count = unsafe { session_enum.GetCount().unwrap_or(0) };
        for s_idx in 0..sess_count {
            let Ok(ctrl) = (unsafe { session_enum.GetSession(s_idx) }) else {
                continue;
            };
            if unsafe { ctrl.GetState().unwrap_or(AudioSessionStateExpired) }
                != AudioSessionStateActive
            {
                continue;
            }
            if let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() {
                if unsafe { ctrl2.IsSystemSoundsSession() } == S_OK {
                    continue;
                }
                let pid = unsafe { ctrl2.GetProcessId().unwrap_or(0) };
                if pid == self_pid {
                    continue;
                }
            }
            return true;
        }
        false
    };

    if let Some(id) = endpoint_id.filter(|s| !s.trim().is_empty()) {
        let wide_id = HSTRING::from(id);
        if let Ok(dev) = unsafe { enumerator.GetDevice(&wide_id) } {
            if is_device_state_active(&dev) {
                return check_device(&dev);
            }
        }
        return false;
    }

    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
    else {
        return false;
    };
    let count = unsafe { collection.GetCount().unwrap_or(0) };
    for i in 0..count {
        if let Ok(dev) = unsafe { collection.Item(i) } {
            if check_device(&dev) {
                return true;
            }
        }
    }
    false
}

/// Checks whether a configured audio endpoint (matched by WASAPI endpoint ID or friendly name)
/// is currently `DEVICE_STATE_ACTIVE` in Windows. Used to upgrade cleanly from a temporary
/// cold-boot fallback device back to the user's preferred USB/Bluetooth headset or microphone.
fn is_preferred_endpoint_active(data_flow: EDataFlow, preferred: &str) -> bool {
    let target = preferred.trim();
    if target.is_empty() {
        return false;
    }
    let Ok(enumerator) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }) else {
        return false;
    };
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE) })
    else {
        return false;
    };
    let count = unsafe { collection.GetCount().unwrap_or(0) };
    for i in 0..count {
        let Ok(dev) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        if let Some(id) = get_device_id(&dev) {
            if id.eq_ignore_ascii_case(target) {
                return true;
            }
        }
        if let Some(name) = get_device_friendly_name(&dev) {
            if name.eq_ignore_ascii_case(target) {
                return true;
            }
        }
    }
    false
}

/// Finds an active `IMMDevice` matching `preferred` either by exact WASAPI endpoint ID
/// (`GetDevice` when active) or by case-insensitive `friendly_name` (survives USB port / driver
/// GUID reassignment after Windows boot).
fn find_active_endpoint_by_id_or_name(
    enumerator: &IMMDeviceEnumerator,
    data_flow: EDataFlow,
    preferred: &str,
) -> Option<IMMDevice> {
    let target = preferred.trim();
    if target.is_empty() {
        return None;
    }
    let collection =
        unsafe { enumerator.EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE) }.ok()?;
    let count = unsafe { collection.GetCount().unwrap_or(0) };
    let mut name_match: Option<IMMDevice> = None;

    for i in 0..count {
        let Ok(dev) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        if let Some(id) = get_device_id(&dev) {
            if id.eq_ignore_ascii_case(target) {
                return Some(dev);
            }
        }
        if name_match.is_none() {
            if let Some(name) = get_device_friendly_name(&dev) {
                if name.eq_ignore_ascii_case(target) {
                    name_match = Some(dev);
                }
            }
        }
    }
    name_match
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

/// Stateful 4-point Catmull-Rom cubic Hermite stereo resampler (arbitrary sample rate -> 48 kHz
/// stereo `i16`). Eliminates high-frequency "sand" and aliasing artifacts when resampling 44.1 kHz
/// or 16 kHz Bluetooth/USB audio devices to 48 kHz.
struct StereoCubicResampler {
    src_rate: u32,
    phase: f64,
    /// Sliding 3-frame history `[f(-2), f(-1), f(0)]` bridging chunk boundaries smoothly.
    history: [[f64; 2]; 3],
    initialized: bool,
}

impl StereoCubicResampler {
    fn new(src_rate: u32) -> Self {
        Self {
            src_rate,
            phase: 0.0,
            history: [[0.0; 2]; 3],
            initialized: false,
        }
    }

    #[inline]
    fn catmull_rom(y0: f64, y1: f64, y2: f64, y3: f64, t: f64) -> f64 {
        let t2 = t * t;
        let t3 = t2 * t;
        0.5 * ((2.0 * y1)
            + (-y0 + y2) * t
            + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
            + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3)
    }

    #[inline]
    fn is_passthrough(&self) -> bool {
        self.src_rate == AUDIO_SAMPLE_RATE || self.src_rate == 0
    }

    fn push_stereo_frames(&mut self, src_interleaved: &[i16], dst_48k: &mut Vec<i16>) {
        if src_interleaved.is_empty() {
            return;
        }
        if self.src_rate == AUDIO_SAMPLE_RATE || self.src_rate == 0 {
            dst_48k.extend_from_slice(src_interleaved);
            return;
        }

        let src_frames = src_interleaved.len() / 2;
        if src_frames == 0 {
            return;
        }

        let step = self.src_rate as f64 / AUDIO_SAMPLE_RATE as f64;
        if !self.initialized {
            let first = [src_interleaved[0] as f64, src_interleaved[1] as f64];
            self.history = [first, first, first];
            self.initialized = true;
        }

        let sample_at = |virtual_idx: usize| -> [f64; 2] {
            if virtual_idx < 3 {
                self.history[virtual_idx]
            } else {
                let s = (virtual_idx - 3) * 2;
                [src_interleaved[s] as f64, src_interleaved[s + 1] as f64]
            }
        };

        // Virtual buffer layout: [hist0, hist1, hist2, src[0], ..., src[src_frames - 1]]
        // Valid cubic interpolation requires idx1 >= 1 and idx1 + 2 < total_virtual.
        let total_virtual = src_frames + 3;
        while self.phase + 2.0 < (total_virtual - 1) as f64 {
            let idx1 = (self.phase.floor() as usize) + 1;
            let frac = self.phase - self.phase.floor();

            let p0 = sample_at(idx1 - 1);
            let p1 = sample_at(idx1);
            let p2 = sample_at(idx1 + 1);
            let p3 = sample_at(idx1 + 2);

            let l = Self::catmull_rom(p0[0], p1[0], p2[0], p3[0], frac)
                .round()
                .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
            let r = Self::catmull_rom(p0[1], p1[1], p2[1], p3[1], frac)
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

        // Preserve the last 3 frames for seamless cubic continuity into the next chunk.
        let last_start = total_virtual - 3;
        let next_hist = [
            sample_at(last_start),
            sample_at(last_start + 1),
            sample_at(last_start + 2),
        ];
        self.history = next_hist;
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
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (lock, cvar) = &*self.done;
            let mut completed = lock.lock().unwrap_or_else(|e| e.into_inner());
            *completed = true;
            cvar.notify_all();
        }));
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

/// Lightweight WASAPI Process Loopback capture worker for an additional selected application
/// (e.g. Discord, Spotify, browser) that mixes cleanly into Track 1 alongside the active game.
pub struct ExtraAppLoopbackWorker {
    pub pid: u32,
    pub exe_name: String,
    stop_flag: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl ExtraAppLoopbackWorker {
    /// Returns `true` while the background WASAPI capture loop is still running.
    pub fn is_alive(&self) -> bool {
        !self.exited.load(Ordering::Acquire)
    }

    pub fn stop_and_join(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ExtraAppLoopbackWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

struct AtomicExitFlag(Arc<AtomicBool>);

impl Drop for AtomicExitFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Spawns a lightweight Process Loopback worker for an extra app (Discord, Spotify, etc.) feeding
/// its dedicated `SharedMicPcm` channel in `ExtraAppsMixer`.
pub fn spawn_extra_app_loopback_worker(
    pid: u32,
    exe_name: String,
    pcm_buf: SharedMicPcm,
) -> Result<ExtraAppLoopbackWorker> {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let exited = Arc::new(AtomicBool::new(false));
    let stop_for_worker = Arc::clone(&stop_flag);
    let exited_for_worker = Arc::clone(&exited);
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
    let exe_log = exe_name.clone();

    let handle = thread::Builder::new()
        .name(format!("audio-extra-{pid}"))
        .spawn(move || {
            let _exit_guard = AtomicExitFlag(exited_for_worker);
            if let Err(err) =
                run_extra_app_loopback_thread(pid, &exe_log, pcm_buf, stop_for_worker, init_tx)
            {
                debug!(pid, exe = %exe_log, error = %err, "Extra app loopback worker exited");
            }
        })
        .context("Failed to spawn extra app loopback worker")?;

    match init_rx.recv() {
        Ok(Ok(())) => Ok(ExtraAppLoopbackWorker {
            pid,
            exe_name,
            stop_flag,
            exited,
            join_handle: Some(handle),
        }),
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => {
            let _ = handle.join();
            bail!("Extra app loopback worker exited before completing initialization");
        }
    }
}

fn run_extra_app_loopback_thread(
    pid: u32,
    exe_name: &str,
    pcm_buf: SharedMicPcm,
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

    let (audio_client, capture_client, src_fmt) = match init_process_loopback(pid) {
        Ok(v) => v,
        Err(err) => {
            let _ = init_tx.send(Err(anyhow::anyhow!("{err:#}")));
            return Err(err);
        }
    };

    if let Err(err) = unsafe { audio_client.Start().context("Extra app IAudioClient::Start failed") }
    {
        let _ = init_tx.send(Err(anyhow::anyhow!("{err:#}")));
        return Err(err);
    }

    info!(
        pid,
        app = %exe_name,
        src_rate = src_fmt.sample_rate,
        src_channels = src_fmt.channels,
        src_encoding = ?src_fmt.encoding,
        "Started WASAPI Process Loopback for extra audio application"
    );
    let _ = init_tx.send(Ok(()));

    let mut resampler = StereoCubicResampler::new(src_fmt.sample_rate);
    let mut temp_stereo_src: Vec<i16> = Vec::with_capacity(4096);
    let mut temp_48k: Vec<i16> = Vec::with_capacity(4096);
    let mut logged_first_audio = false;
    let mut non_silent_packets: u64 = 0;
    let mut silent_packets: u64 = 0;
    let mut peak_max: f32 = 0.0;

    while !stop_flag.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(10));

        loop {
            let next_frames = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(err) if is_wasapi_device_lost(err.code()) => {
                    warn!(pid, app = %exe_name, error = ?err, "Extra app Process Loopback invalidated");
                    return Ok(());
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
            if get_res.is_err() {
                break;
            }

            temp_stereo_src.clear();
            temp_48k.clear();

            if num_frames > 0 {
                let is_silent =
                    (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
                if is_silent {
                    silent_packets += 1;
                    temp_stereo_src.resize(num_frames as usize * 2, 0);
                } else {
                    let byte_len = num_frames as usize * src_fmt.block_align as usize;
                    let raw = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                    decode_to_stereo_i16(raw, num_frames as usize, src_fmt, &mut temp_stereo_src);
                    let pkt_peak = measure_pcm_peak(&temp_stereo_src);
                    if pkt_peak > peak_max {
                        peak_max = pkt_peak;
                    }
                    if pkt_peak > 0.0005 {
                        non_silent_packets += 1;
                        if !logged_first_audio {
                            logged_first_audio = true;
                            info!(
                                pid,
                                app = %exe_name,
                                peak = format_args!("{:.4}", pkt_peak),
                                "Process Loopback first non-silent audio packet received"
                            );
                        }
                    } else {
                        silent_packets += 1;
                    }
                }
                resampler.push_stereo_frames(&temp_stereo_src, &mut temp_48k);
                pcm_buf.push(&temp_48k);
            }

            unsafe {
                let _ = capture_client.ReleaseBuffer(num_frames);
            }
        }
    }

    unsafe {
        let _ = audio_client.Stop();
    }
    info!(
        pid,
        app = %exe_name,
        non_silent_packets,
        silent_packets,
        peak_max = format_args!("{:.4}", peak_max),
        "Stopped extra audio application loopback worker"
    );
    Ok(())
}

/// Spawns Audio Track 1 (System Loopback or Process Loopback) on a dedicated capture + AAC thread.
/// When `mic_mixer` / `extra_apps_mixer` are `Some`, their 48 kHz PCM streams are mixed cleanly
/// with soft clipping prior to AAC encoding.
#[allow(clippy::too_many_arguments)]
pub fn spawn_game_audio_worker(
    mode: AudioMode,
    audio_bitrate_kbps: u32,
    session_start: Instant,
    ring_buffer: Arc<RingBuffer>,
    live_hub: LivePacketHub,
    mic_mixer: Option<SharedMicPcm>,
    extra_apps_mixer: Option<ExtraAppsMixer>,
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
            None,
            Some(system_controls),
            stop_flag,
        )
        .map(|w| Some((w, None))),
        AudioMode::ProcessLoopback { target_pid } => {
            let Some(pid) = target_pid else {
                info!(
                    "WASAPI Process Loopback waiting for an active game/application window — running idle Track 1 AAC mixer for extra apps & mic"
                );
                let worker = spawn_process_loopback_idle_worker(
                    audio_bitrate_kbps,
                    session_start,
                    ring_buffer,
                    live_hub,
                    mic_mixer,
                    extra_apps_mixer,
                    system_controls,
                    stop_flag,
                )?;
                return Ok(Some((worker, None)));
            };
            let worker = spawn_process_loopback_worker(
                pid,
                audio_bitrate_kbps,
                session_start,
                ring_buffer,
                live_hub,
                mic_mixer,
                extra_apps_mixer,
                system_controls,
                stop_flag,
            )?;
            Ok(Some((worker, Some(pid))))
        }
    }
}

/// Spawns an idle Track 1 AAC encoder for `ProcessLoopback` mode while waiting for a game window
/// to open/focus, so selected `extra_audio_apps` (Spotify, Discord, etc.) and the microphone keep
/// recording continuously and `RingBuffer` saves always have a valid Track 1 media type.
#[allow(clippy::too_many_arguments)]
pub fn spawn_process_loopback_idle_worker(
    audio_bitrate_kbps: u32,
    session_start: Instant,
    ring_buffer: Arc<RingBuffer>,
    live_hub: LivePacketHub,
    mic_mixer: Option<SharedMicPcm>,
    extra_apps_mixer: Option<ExtraAppsMixer>,
    system_controls: Arc<SystemAudioRuntimeControls>,
    stop_flag: Arc<AtomicBool>,
) -> Result<AudioCaptureWorker> {
    spawn_worker_common(
        AudioTrack::GameSystem,
        "audio-process-idle".to_string(),
        WorkerSource::ProcessLoopbackIdle,
        audio_bitrate_kbps,
        session_start,
        ring_buffer,
        live_hub,
        mic_mixer,
        extra_apps_mixer,
        None,
        Some(system_controls),
        stop_flag,
    )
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
    extra_apps_mixer: Option<ExtraAppsMixer>,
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
        extra_apps_mixer,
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
    /// Active Track 1 AAC encoder with no game PID yet; mixes `extra_audio_apps` + `mic_mixer`
    /// onto a continuous silent timeline until a game attaches.
    ProcessLoopbackIdle,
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
    extra_apps_mixer: Option<ExtraAppsMixer>,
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
                extra_apps_mixer,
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

/// RAII guard for COM MTA + Media Foundation lifetime on dedicated audio worker threads so
/// `AacEncoder` and WASAPI never depend on another thread's `MFStartup` state.
struct ThreadComGuard {
    mf_initialized: bool,
}

impl ThreadComGuard {
    fn init() -> Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() {
                return Err(windows::core::Error::from(hr))
                    .context("Audio thread CoInitializeEx(COINIT_MULTITHREADED) failed");
            }
        }
        let mf_initialized = match unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            Ok(()) => true,
            Err(err) => {
                warn!(?err, "Audio thread MFStartup failed; continuing with COM MTA");
                false
            }
        };
        Ok(Self { mf_initialized })
    }
}

impl Drop for ThreadComGuard {
    fn drop(&mut self) {
        if self.mf_initialized {
            unsafe {
                let _ = MFShutdown();
            }
        }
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
    quiet_log: bool,
) -> Result<(
    IAudioClient,
    IAudioCaptureClient,
    SourceFormat,
    String,
    Option<String>,
    bool,
)> {
    let (audio_client, capture_client, src_fmt, dev_name, endpoint_id, matched_preferred) =
        match source {
            WorkerSource::SystemLoopback(device_id) => {
                init_system_loopback(device_id.as_deref(), quiet_log)?
            }
            WorkerSource::ProcessLoopback(pid) => {
                let (c, cap, fmt) = init_process_loopback(*pid)?;
                (c, cap, fmt, format!("Process PID {pid}"), None, true)
            }
            WorkerSource::ProcessLoopbackIdle => {
                bail!("ProcessLoopbackIdle has no primary WASAPI stream");
            }
            WorkerSource::Microphone(device_id) => {
                let (c, cap, fmt, name, ep_id, matched) =
                    init_microphone(device_id.as_deref(), quiet_log)?;
                (c, cap, fmt, name, ep_id, matched)
            }
        };
    unsafe {
        audio_client
            .Start()
            .context("IAudioClient::Start failed")?;
    }
    Ok((
        audio_client,
        capture_client,
        src_fmt,
        dev_name,
        endpoint_id,
        matched_preferred,
    ))
}

fn describe_device_target(device_id: Option<&str>, default_label: &str) -> String {
    match device_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => id.to_string(),
        None => default_label.to_string(),
    }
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

    let target_label = describe_device_target(device_id, "Default Microphone");
    let track_default_mic = device_id.map(str::trim).is_none_or(|s| s.is_empty());
    let mut waiting_logged = false;

    let (
        mut active_stream,
        mut src_fmt,
        mut dev_name,
        mut active_endpoint_id,
        mut matched_preferred,
    ) = match init_microphone(device_id, false) {
        Ok((client, cap, fmt, name, ep_id, matched)) => match unsafe { client.Start() } {
            Ok(()) => {
                info!(
                    device = %name,
                    src_rate = fmt.sample_rate,
                    src_channels = fmt.channels,
                    src_encoding = ?fmt.encoding,
                    mode = "mixed-into-track-1",
                    matched_preferred = matched,
                    "WASAPI microphone capture started"
                );
                if !matched {
                    waiting_logged = true;
                    info!(
                        target = %target_label,
                        fallback_device = %name,
                        "Waiting for audio device \"{}\" after boot (temporarily using fallback; will switch automatically)...",
                        target_label
                    );
                }
                (Some((client, cap)), fmt, name, ep_id, matched)
            }
            Err(err) => {
                waiting_logged = true;
                warn!(
                    device = %name,
                    error = ?err,
                    "Waiting for audio device \"{}\" after boot (IAudioClient::Start failed; retrying every 1.5s)...",
                    target_label
                );
                (None, fmt, name, None, false)
            }
        },
        Err(err) => {
            waiting_logged = true;
            info!(
                error = %err,
                "Waiting for audio device \"{}\" after boot...",
                target_label
            );
            (
                None,
                SourceFormat {
                    sample_rate: AUDIO_SAMPLE_RATE,
                    channels: AUDIO_CHANNELS as u16,
                    block_align: (AUDIO_CHANNELS * 2) as u16,
                    encoding: SampleEncoding::Int16,
                },
                "Waiting for microphone".to_string(),
                None,
                false,
            )
        }
    };
    let _ = init_tx.send(Ok(()));

    const RECONNECT_INTERVAL: Duration = Duration::from_millis(1500);
    let mut last_reconnect_attempt = Instant::now();
    let mut last_default_check = Instant::now();
    let mut last_wasapi_packet_at = Instant::now();
    let mut mic_watchdog = StallWatchdogState::new();
    let mut resampler = StereoCubicResampler::new(src_fmt.sample_rate);
    let mut denoiser = MicDenoiser::new();
    let mut gate_state = NoiseGateState::new();
    let mut temp_stereo_src: Vec<i16> = Vec::with_capacity(4096);
    let mut temp_48k: Vec<i16> = Vec::with_capacity(4096);
    let mut denoised_48k: Vec<i16> = Vec::with_capacity(4096);
    let mut total_frames_captured: u64 = 0;

    while !stop_flag.load(Ordering::SeqCst) {
        if active_stream.is_none() {
            thread::sleep(Duration::from_millis(25));
            mic_controls.update_peak(0.0);
            if last_reconnect_attempt.elapsed() >= RECONNECT_INTERVAL {
                last_reconnect_attempt = Instant::now();
                if let Ok((new_client, new_cap, new_fmt, new_name, new_ep_id, new_matched)) =
                    init_microphone(device_id, true)
                {
                    if unsafe { new_client.Start() }.is_ok() {
                        src_fmt = new_fmt;
                        dev_name = new_name;
                        active_endpoint_id = new_ep_id;
                        matched_preferred = new_matched;
                        resampler = StereoCubicResampler::new(src_fmt.sample_rate);
                        active_stream = Some((new_client, new_cap));
                        last_wasapi_packet_at = Instant::now();
                        if new_matched {
                            waiting_logged = false;
                            info!(
                                device = %dev_name,
                                src_rate = src_fmt.sample_rate,
                                "Audio device reconnected automatically!"
                            );
                        } else {
                            info!(
                                device = %dev_name,
                                target = %target_label,
                                src_rate = src_fmt.sample_rate,
                                "Microphone fallback active while waiting for preferred device..."
                            );
                        }
                    }
                }
            }
            continue;
        }

        // WASAPI shared-mode mic capture delivers ~10 ms packets into a 100 ms buffer;
        // polling at 10 ms cuts thread wakeups by ~40% vs 6 ms with 10x buffer headroom.
        thread::sleep(Duration::from_millis(10));

        // 1. If a specific microphone was configured in config.toml but we started on a temporary
        //    fallback device during cold boot, automatically upgrade once the preferred mic is ready!
        if !track_default_mic
            && !matched_preferred
            && last_reconnect_attempt.elapsed() >= RECONNECT_INTERVAL
        {
            last_reconnect_attempt = Instant::now();
            if let Some(target_id) = device_id.filter(|s| !s.trim().is_empty()) {
                if is_preferred_endpoint_active(eCapture, target_id) {
                    if let Ok((new_client, new_cap, new_fmt, new_name, new_ep_id, true)) =
                        init_microphone(Some(target_id), true)
                    {
                        if unsafe { new_client.Start() }.is_ok() {
                            if let Some((old_client, _)) = active_stream.take() {
                                unsafe {
                                    let _ = old_client.Stop();
                                }
                            }
                            src_fmt = new_fmt;
                            dev_name = new_name;
                            active_endpoint_id = new_ep_id;
                            matched_preferred = true;
                            waiting_logged = false;
                            resampler = StereoCubicResampler::new(src_fmt.sample_rate);
                            active_stream = Some((new_client, new_cap));
                            last_wasapi_packet_at = Instant::now();
                            mic_watchdog.reset_hard();
                            info!(
                                device = %dev_name,
                                src_rate = src_fmt.sample_rate,
                                "Audio device reconnected automatically!"
                            );
                        }
                    }
                }
            }
        }

        // 2. When set to "По умолчанию (Windows)", track changes to the default capture endpoint
        //    (e.g. USB/Bluetooth mic finishes initializing 3–15 seconds after Windows boot).
        if track_default_mic && last_default_check.elapsed() >= RECONNECT_INTERVAL {
            last_default_check = Instant::now();
            if let Some(current_default_id) = get_default_capture_endpoint_id() {
                if active_endpoint_id.as_deref() != Some(current_default_id.as_str()) {
                    if let Ok((new_client, new_cap, new_fmt, new_name, new_ep_id, _)) =
                        init_microphone(None, true)
                    {
                        if unsafe { new_client.Start() }.is_ok() {
                            if let Some((old_client, _)) = active_stream.take() {
                                unsafe {
                                    let _ = old_client.Stop();
                                }
                            }
                            src_fmt = new_fmt;
                            dev_name = new_name;
                            active_endpoint_id = new_ep_id;
                            matched_preferred = true;
                            waiting_logged = false;
                            resampler = StereoCubicResampler::new(src_fmt.sample_rate);
                            active_stream = Some((new_client, new_cap));
                            last_wasapi_packet_at = Instant::now();
                            mic_watchdog.reset_hard();
                            info!(
                                device = %dev_name,
                                src_rate = src_fmt.sample_rate,
                                "Audio device reconnected automatically! (default Windows microphone changed)"
                            );
                        }
                    }
                }
            }
        }

        let mut device_lost = false;
        let mut mic_packets_this_tick: u32 = 0;
        let mut mic_non_silent_this_tick = false;
        if let Some((_, ref capture_client)) = active_stream {
            loop {
                let next_frames = match unsafe { capture_client.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(err) if is_wasapi_device_lost(err.code()) => {
                        if !waiting_logged {
                            waiting_logged = true;
                            warn!(
                                device = %dev_name,
                                error = ?err,
                                "Waiting for audio device \"{}\" after disconnect...",
                                target_label
                            );
                        }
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
                        if !waiting_logged {
                            waiting_logged = true;
                            warn!(
                                device = %dev_name,
                                error = ?err,
                                "Waiting for audio device \"{}\" after disconnect...",
                                target_label
                            );
                        }
                        device_lost = true;
                    } else {
                        warn!(error = ?err, "Mic IAudioCaptureClient::GetBuffer failed");
                    }
                    break;
                }

                temp_stereo_src.clear();
                temp_48k.clear();

                if num_frames > 0 {
                    mic_packets_this_tick = mic_packets_this_tick.saturating_add(1);

                    // Early skip when microphone is muted: bypass decode, resampler, RNNoise,
                    // gain/gate, and queue push entirely. `SharedMicPcm::mix_into` is an additive
                    // no-op when empty, so system audio timing stays 100% intact.
                    if mic_controls.is_muted() {
                        mic_controls.update_peak(0.0);
                        mic_controls.set_rnnoise_mode(RnnoiseMode::Muted);
                        mic_pcm.clear();
                        gate_state = NoiseGateState::new();
                        unsafe {
                            let _ = capture_client.ReleaseBuffer(num_frames);
                        }
                        continue;
                    }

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
                        if measure_pcm_peak(&temp_stereo_src) > 0.0005 {
                            mic_non_silent_this_tick = true;
                        }
                    }

                    // Pipeline order: WASAPI 48 kHz -> RNNoise (Wet/Dry) -> mic_gain -> Noise Gate -> VU & mix.
                    // Avoid extra buffer copy when the microphone is already native 48 kHz.
                    let mic_in_48k: &[i16] = if resampler.is_passthrough() {
                        &temp_stereo_src
                    } else {
                        resampler.push_stereo_frames(&temp_stereo_src, &mut temp_48k);
                        &temp_48k
                    };
                    let rnnoise_mode = denoiser.process_stereo_48k(
                        mic_in_48k,
                        mic_controls.noise_suppression(),
                        mic_controls.noise_suppression_strength(),
                        mic_controls.is_muted(),
                        &mut denoised_48k,
                    );
                    mic_controls.set_rnnoise_mode(rnnoise_mode);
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

        if mic_packets_this_tick > 0 {
            last_wasapi_packet_at = Instant::now();
            mic_watchdog.on_packets(mic_packets_this_tick, mic_non_silent_this_tick);
        } else if !device_lost && active_stream.is_some() {
            let stall_window = wasapi_stall_backoff(mic_watchdog.consecutive_stalls);
            if last_wasapi_packet_at.elapsed() >= stall_window {
                let next_attempt = mic_watchdog.on_stall_reconnect();
                let next_backoff = wasapi_stall_backoff(next_attempt);
                warn!(
                    device = %dev_name,
                    virtual_device = is_virtual_audio_device_name(&dev_name),
                    stall_secs = stall_window.as_secs(),
                    attempt = next_attempt,
                    next_backoff_secs = next_backoff.as_secs(),
                    "WASAPI microphone stream stalled (0 packets); reconnecting with backoff"
                );
                device_lost = true;
            }
        }

        if device_lost {
            if let Some((old_client, _)) = active_stream.take() {
                unsafe {
                    let _ = old_client.Stop();
                }
            }
            active_endpoint_id = None;
            matched_preferred = false;
            mic_controls.update_peak(0.0);
            mic_watchdog.on_stream_reopened();
            last_reconnect_attempt = Instant::now();
            last_wasapi_packet_at = Instant::now();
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
    extra_apps_mixer: Option<ExtraAppsMixer>,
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

    let source_target_label = match &source {
        WorkerSource::SystemLoopback(id) => {
            describe_device_target(id.as_deref(), "Default Windows Output")
        }
        WorkerSource::Microphone(id) => describe_device_target(id.as_deref(), "Default Microphone"),
        WorkerSource::ProcessLoopback(pid) => format!("Process PID {pid}"),
        WorkerSource::ProcessLoopbackIdle => "Process Loopback (Idle)".to_string(),
    };

    let init_res = (|| -> Result<(
        Option<(IAudioClient, IAudioCaptureClient)>,
        SourceFormat,
        AacEncoder,
        SendMediaType,
        String,
        Option<String>,
        bool,
    )> {
        let encoder = AacEncoder::new(label, audio_bitrate_kbps)?;
        let out_media_type = encoder.clone_output_media_type()?;

        if matches!(source, WorkerSource::ProcessLoopbackIdle) {
            info!(
                track = label,
                mic_mixed_in = mic_mixer.is_some(),
                "Track 1 AAC idle mixer started (encoding extra audio apps + mic while awaiting game window)"
            );
            return Ok((
                None,
                SourceFormat {
                    sample_rate: AUDIO_SAMPLE_RATE,
                    channels: AUDIO_CHANNELS as u16,
                    block_align: (AUDIO_CHANNELS * 2) as u16,
                    encoding: SampleEncoding::Int16,
                },
                encoder,
                out_media_type,
                "Process Loopback (Idle)".to_string(),
                None,
                true,
            ));
        }

        match open_worker_source(&source, false) {
            Ok((audio_client, capture_client, src_fmt, dev_name, endpoint_id, matched)) => {
                info!(
                    track = label,
                    device = %dev_name,
                    src_rate = src_fmt.sample_rate,
                    src_channels = src_fmt.channels,
                    src_encoding = ?src_fmt.encoding,
                    mic_mixed_in = mic_mixer.is_some(),
                    matched_preferred = matched,
                    "WASAPI audio stream started"
                );
                if !matched {
                    info!(
                        track = label,
                        target = %source_target_label,
                        fallback_device = %dev_name,
                        "Waiting for audio device \"{}\" after boot (temporarily using fallback; will switch automatically)...",
                        source_target_label
                    );
                }
                Ok((
                    Some((audio_client, capture_client)),
                    src_fmt,
                    encoder,
                    out_media_type,
                    dev_name,
                    endpoint_id,
                    matched,
                ))
            }
            Err(err) => {
                // For SystemLoopback / Microphone, never terminate permanently on boot (e.g.
                // 0x88890004 before Bluetooth headset / Windows Audio service is ready): start in
                // silence-fill + 1.5s auto-reconnect mode so audio comes online automatically!
                if matches!(source, WorkerSource::ProcessLoopback(_)) {
                    return Err(err);
                }
                info!(
                    track = label,
                    error = %err,
                    "Waiting for audio device \"{}\" after boot...",
                    source_target_label
                );
                Ok((
                    None,
                    SourceFormat {
                        sample_rate: AUDIO_SAMPLE_RATE,
                        channels: AUDIO_CHANNELS as u16,
                        block_align: (AUDIO_CHANNELS * 2) as u16,
                        encoding: SampleEncoding::Int16,
                    },
                    encoder,
                    out_media_type,
                    "Waiting for audio device".to_string(),
                    None,
                    false,
                ))
            }
        }
    })();

    let (
        mut active_stream,
        mut src_fmt,
        mut encoder,
        mut dev_name,
        mut active_endpoint_id,
        mut matched_preferred,
    ) = match init_res {
        Ok(v) => {
            let _ = init_tx.send(Ok(v.3));
            (v.0, v.1, v.2, v.4, v.5, v.6)
        }
        Err(err) => {
            let _ = init_tx.send(Err(anyhow::anyhow!("{err:#}")));
            return Err(err);
        }
    };

    let mut waiting_logged = active_stream.is_none() || !matched_preferred;
    let track_default_output = matches!(source, WorkerSource::SystemLoopback(None));
    let track_default_mic = matches!(source, WorkerSource::Microphone(None));
    let preferred_endpoint_query: Option<(EDataFlow, &str)> = match &source {
        WorkerSource::SystemLoopback(Some(id)) if !id.trim().is_empty() => {
            Some((eRender, id.as_str()))
        }
        WorkerSource::Microphone(Some(id)) if !id.trim().is_empty() => {
            Some((eCapture, id.as_str()))
        }
        _ => None,
    };
    let is_idle_mixer = matches!(source, WorkerSource::ProcessLoopbackIdle);
    let process_loopback_pid = match source {
        WorkerSource::ProcessLoopback(pid) => Some(pid),
        _ => None,
    };
    const RECONNECT_INTERVAL: Duration = Duration::from_millis(1500);
    const MAX_VIRTUAL_STALL_RECONNECTS: u32 = 3;
    let is_system_loopback = matches!(source, WorkerSource::SystemLoopback(_));
    let is_standalone_mic = matches!(source, WorkerSource::Microphone(_));
    let mut last_reconnect_attempt = Instant::now();
    let mut last_default_dev_check = Instant::now();
    let mut last_wasapi_packet_at = Instant::now();
    let mut last_watchdog_check = Instant::now();
    let mut stall_watchdog = StallWatchdogState::new();
    let mut last_aac_err_log: Option<Instant> = None;
    let mut resampler = StereoCubicResampler::new(src_fmt.sample_rate);
    let mut mic_denoiser = mic_controls.as_ref().map(|_| MicDenoiser::new());
    let mut gate_state = NoiseGateState::new();
    let mut temp_stereo_src: Vec<i16> = Vec::with_capacity(4096);
    let mut temp_mic_48k: Vec<i16> = Vec::with_capacity(4096);
    let mut denoised_mic_48k: Vec<i16> = Vec::with_capacity(4096);
    let mut pcm_48k_fifo: Vec<i16> = Vec::with_capacity(8192);
    let mut pcm_48k_read_pos: usize = 0;
    let mut aac_pkt_buf: Vec<replay_core::EncodedAudioPacket> = Vec::with_capacity(4);

    let initial_elapsed_ns = session_start.elapsed().as_nanos();
    let mut samples_emitted_48k: u64 =
        ((initial_elapsed_ns * AUDIO_SAMPLE_RATE as u128) / 1_000_000_000) as u64;

    let mut packets_encoded: u64 = 0;
    let mut silent_fill_frames: u64 = 0;
    let mut non_silent_packets: u64 = 0;
    let mut silent_packets: u64 = 0;
    let mut logged_first_audio = false;
    let mut stream_peak_max: f32 = 0.0;

    while !stop_flag.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(10));

        let mut wasapi_packets_this_tick: u32 = 0;
        let mut wasapi_non_silent_this_tick = false;

        // 1. When a specific output/mic device was configured in config.toml but we started on a
        //    temporary fallback after Windows boot, automatically upgrade once the preferred
        //    endpoint becomes DEVICE_STATE_ACTIVE!
        if let Some((flow, target_id)) = preferred_endpoint_query {
            if active_stream.is_some()
                && !matched_preferred
                && last_reconnect_attempt.elapsed() >= RECONNECT_INTERVAL
            {
                last_reconnect_attempt = Instant::now();
                if is_preferred_endpoint_active(flow, target_id) {
                    if let Ok((new_client, new_cap, new_fmt, new_name, new_ep_id, true)) =
                        open_worker_source(&source, true)
                    {
                        if let Some((old_client, _)) = active_stream.take() {
                            unsafe {
                                let _ = old_client.Stop();
                            }
                        }
                        src_fmt = new_fmt;
                        dev_name = new_name;
                        active_endpoint_id = new_ep_id;
                        matched_preferred = true;
                        waiting_logged = false;
                        resampler = StereoCubicResampler::new(src_fmt.sample_rate);
                        active_stream = Some((new_client, new_cap));
                        last_wasapi_packet_at = Instant::now();
                        stall_watchdog.reset_hard();
                        info!(
                            track = label,
                            device = %dev_name,
                            src_rate = src_fmt.sample_rate,
                            "Audio device reconnected automatically!"
                        );
                    }
                }
            }
        }

        // 2. When set to "По умолчанию (Windows)", track changes to the default render/capture
        //    endpoint every ~1.5 s (e.g. USB/Bluetooth device finishing initialization after boot).
        if (track_default_output || track_default_mic)
            && active_stream.is_some()
            && last_default_dev_check.elapsed() >= RECONNECT_INTERVAL
        {
            last_default_dev_check = Instant::now();
            let current_default_id = if track_default_output {
                get_default_render_endpoint_id()
            } else {
                get_default_capture_endpoint_id()
            };
            if let Some(current_default_id) = current_default_id {
                if active_endpoint_id.as_deref() != Some(current_default_id.as_str()) {
                    info!(
                        track = label,
                        old_device = %dev_name,
                        "Windows default audio endpoint changed; re-attaching automatically"
                    );
                    if let Some((old_client, _)) = active_stream.take() {
                        unsafe {
                            let _ = old_client.Stop();
                        }
                    }
                    if let Ok((new_client, new_cap, new_fmt, new_name, new_ep_id, _)) =
                        open_worker_source(&source, true)
                    {
                        src_fmt = new_fmt;
                        dev_name = new_name;
                        active_endpoint_id = new_ep_id;
                        matched_preferred = true;
                        waiting_logged = false;
                        resampler = StereoCubicResampler::new(src_fmt.sample_rate);
                        active_stream = Some((new_client, new_cap));
                        last_wasapi_packet_at = Instant::now();
                        stall_watchdog.reset_hard();
                        info!(
                            track = label,
                            device = %dev_name,
                            src_rate = src_fmt.sample_rate,
                            "Audio device reconnected automatically!"
                        );
                    } else {
                        active_endpoint_id = None;
                        matched_preferred = false;
                        last_reconnect_attempt = Instant::now();
                    }
                }
            }
        }

        // 3. If the audio endpoint was unavailable at boot or unplugged, keep filling silence on
        //    timeline below and try reconnecting cleanly every 1.5 s (skipped in ProcessLoopbackIdle).
        if active_stream.is_none() && !is_idle_mixer {
            if last_reconnect_attempt.elapsed() >= RECONNECT_INTERVAL {
                last_reconnect_attempt = Instant::now();
                if let Ok((new_client, new_cap, new_fmt, new_name, new_ep_id, new_matched)) =
                    open_worker_source(&source, true)
                {
                    src_fmt = new_fmt;
                    dev_name = new_name;
                    active_endpoint_id = new_ep_id;
                    matched_preferred = new_matched;
                    resampler = StereoCubicResampler::new(src_fmt.sample_rate);
                    active_stream = Some((new_client, new_cap));
                    last_wasapi_packet_at = Instant::now();
                    if new_matched {
                        waiting_logged = false;
                        info!(
                            track = label,
                            device = %dev_name,
                            src_rate = src_fmt.sample_rate,
                            "Audio device reconnected automatically!"
                        );
                    } else {
                        info!(
                            track = label,
                            device = %dev_name,
                            target = %source_target_label,
                            src_rate = src_fmt.sample_rate,
                            "Audio fallback stream active while waiting for preferred device..."
                        );
                    }
                }
            }
        }

        let mut device_lost = false;
        if let Some((_, ref capture_client)) = active_stream {
            loop {
                let next_packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(e) if is_wasapi_device_lost(e.code()) => {
                        if !waiting_logged {
                            waiting_logged = true;
                            warn!(
                                track = label,
                                device = %dev_name,
                                error = ?e,
                                "Waiting for audio device \"{}\" after disconnect...",
                                source_target_label
                            );
                        }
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
                        if !waiting_logged {
                            waiting_logged = true;
                            warn!(
                                track = label,
                                device = %dev_name,
                                error = ?err,
                                "Waiting for audio device \"{}\" after disconnect...",
                                source_target_label
                            );
                        }
                        device_lost = true;
                    } else {
                        warn!(track = label, error = ?err, "IAudioCaptureClient::GetBuffer failed");
                    }
                    break;
                }

                wasapi_packets_this_tick = wasapi_packets_this_tick.saturating_add(1);
                temp_stereo_src.clear();

                if num_frames > 0 {
                    // Early skip for standalone microphone track when muted: skip decode,
                    // resampler, RNNoise, and gain/gate while emitting matching 48 kHz silence
                    // so Track 2's AAC timeline stays strictly locked to Video + Track 1.
                    if let Some(ref ctrl) = mic_controls {
                        if ctrl.is_muted() {
                            ctrl.update_peak(0.0);
                            ctrl.set_rnnoise_mode(RnnoiseMode::Muted);
                            gate_state = NoiseGateState::new();
                            silent_packets += 1;
                            let out_frames_48k = if src_fmt.sample_rate == AUDIO_SAMPLE_RATE {
                                num_frames as usize
                            } else {
                                ((num_frames as u64 * AUDIO_SAMPLE_RATE as u64)
                                    / src_fmt.sample_rate.max(1) as u64)
                                    .max(1) as usize
                            };
                            pcm_48k_fifo.resize(pcm_48k_fifo.len() + out_frames_48k * 2, 0);
                            unsafe {
                                let _ = capture_client.ReleaseBuffer(num_frames);
                            }
                            continue;
                        }
                    }

                    let is_silent =
                        (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
                    if is_silent {
                        silent_packets += 1;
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
                        let raw_peak = measure_pcm_peak(&temp_stereo_src);
                        if raw_peak > stream_peak_max {
                            stream_peak_max = raw_peak;
                        }
                        if raw_peak > 0.0005 {
                            wasapi_non_silent_this_tick = true;
                            non_silent_packets += 1;
                            if !logged_first_audio {
                                logged_first_audio = true;
                                if let Some(pid) = process_loopback_pid {
                                    info!(
                                        pid,
                                        track = label,
                                        peak = format_args!("{:.4}", raw_peak),
                                        "Process Loopback first non-silent audio packet received"
                                    );
                                }
                            }
                        } else {
                            silent_packets += 1;
                        }
                    }

                    // If this thread IS a standalone microphone track:
                    // WASAPI 48 kHz -> RNNoise (Wet/Dry) -> mic_gain -> Noise Gate -> VU-meter & AAC.
                    if let Some(ref ctrl) = mic_controls {
                        let mic_in_48k: &[i16] = if resampler.is_passthrough() {
                            &temp_stereo_src
                        } else {
                            temp_mic_48k.clear();
                            resampler.push_stereo_frames(&temp_stereo_src, &mut temp_mic_48k);
                            &temp_mic_48k
                        };
                        if let Some(ref mut denoiser) = mic_denoiser {
                            let rnnoise_mode = denoiser.process_stereo_48k(
                                mic_in_48k,
                                ctrl.noise_suppression(),
                                ctrl.noise_suppression_strength(),
                                ctrl.is_muted(),
                                &mut denoised_mic_48k,
                            );
                            ctrl.set_rnnoise_mode(rnnoise_mode);
                        } else {
                            denoised_mic_48k.clear();
                            denoised_mic_48k.extend_from_slice(mic_in_48k);
                            ctrl.set_rnnoise_mode(RnnoiseMode::Off);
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
                            // Scale game/system audio volume with soft clipping BEFORE mixing
                            // extra apps and microphone (VU-meter is measured right after extra-app
                            // mixing below so both game and Spotify/Discord move the meter!).
                            let _ = apply_system_volume_and_measure(
                                &mut pcm_48k_fifo[start_idx..],
                                sys_ctrl.volume(),
                            );
                        }
                    }
                }

                unsafe {
                    let _ = capture_client.ReleaseBuffer(num_frames);
                }
            }
        }

        if wasapi_packets_this_tick > 0 {
            last_wasapi_packet_at = Instant::now();
            // Only reset the stall-reconnect backoff counter when real non-silent audio arrives OR
            // sustained continuous delivery is established — prevents virtual audio enhancers
            // (e.g. FxSound Speakers) that emit a single dummy silent buffer on Start() from
            // resetting backoff to 5s and looping forever.
            stall_watchdog.on_packets(wasapi_packets_this_tick, wasapi_non_silent_this_tick);
        } else if !device_lost && active_stream.is_some() && !is_idle_mixer {
            let stall_window = wasapi_stall_backoff(stall_watchdog.consecutive_stalls);
            let check_interval = if is_system_loopback {
                Duration::from_secs(5)
            } else {
                stall_window
            };
            if last_watchdog_check.elapsed() >= check_interval {
                last_watchdog_check = Instant::now();
                let is_virtual = is_virtual_audio_device_name(&dev_name);
                if is_standalone_mic {
                    if last_wasapi_packet_at.elapsed() >= stall_window {
                        let next_attempt = stall_watchdog.on_stall_reconnect();
                        let next_backoff = wasapi_stall_backoff(next_attempt);
                        warn!(
                            track = label,
                            device = %dev_name,
                            virtual_device = is_virtual,
                            stall_secs = stall_window.as_secs(),
                            attempt = next_attempt,
                            next_backoff_secs = next_backoff.as_secs(),
                            "WASAPI standalone microphone stalled (0 packets); reconnecting with exponential backoff"
                        );
                        device_lost = true;
                    }
                } else if is_system_loopback {
                    // Always reconnect promptly if the render endpoint actually left DEVICE_STATE_ACTIVE.
                    let ep_inactive = active_endpoint_id
                        .as_deref()
                        .is_some_and(|id| !is_preferred_endpoint_active(eRender, id));
                    if ep_inactive {
                        warn!(
                            track = label,
                            device = %dev_name,
                            ep_inactive = true,
                            "WASAPI System Loopback endpoint left DEVICE_STATE_ACTIVE; reconnecting automatically"
                        );
                        stall_watchdog.reset_hard();
                        device_lost = true;
                    } else if stall_watchdog.consecutive_stalls >= MAX_VIRTUAL_STALL_RECONNECTS {
                        // Virtual audio enhancers (FxSound Speakers, Voicemeeter, VB-Cable, etc.)
                        // commonly keep an active render session while delivering 0 loopback
                        // packets in silence — stay on silence-fill and stop reconnecting until
                        // real audio resumes or the endpoint changes/leaves DEVICE_STATE_ACTIVE.
                        if !stall_watchdog.suppressed_logged {
                            stall_watchdog.suppressed_logged = true;
                            info!(
                                track = label,
                                device = %dev_name,
                                virtual_device = is_virtual,
                                reconnect_attempts = stall_watchdog.consecutive_stalls,
                                "Virtual/silent render device remained ACTIVE with 0 loopback packets after repeated reconnects; staying on silence-fill until audio resumes or endpoint changes"
                            );
                        }
                    } else if last_wasapi_packet_at.elapsed() >= stall_window
                        && has_active_render_session_on(active_endpoint_id.as_deref())
                    {
                        let next_attempt = stall_watchdog.on_stall_reconnect();
                        let next_backoff = wasapi_stall_backoff(next_attempt);
                        warn!(
                            track = label,
                            device = %dev_name,
                            virtual_device = is_virtual,
                            ep_inactive = false,
                            stall_secs = stall_window.as_secs(),
                            attempt = next_attempt,
                            next_backoff_secs = next_backoff.as_secs(),
                            "WASAPI System Loopback stalled while playback is active (0 packets); reconnecting with backoff"
                        );
                        device_lost = true;
                    }
                }
            }
        }

        if device_lost {
            if let Some((old_client, _)) = active_stream.take() {
                unsafe {
                    let _ = old_client.Stop();
                }
            }
            active_endpoint_id = None;
            matched_preferred = false;
            if let Some(ref ctrl) = mic_controls {
                ctrl.update_peak(0.0);
            } else if let Some(ref sys_ctrl) = system_controls {
                sys_ctrl.update_peak(0.0);
            }
            stall_watchdog.on_stream_reopened();
            last_reconnect_attempt = Instant::now();
            last_wasapi_packet_at = Instant::now();
        }

        // Maintain strict timeline continuity during loopback silence (only appends trailing
        // silence when wall-clock lags behind emitted samples; never overwrites captured PCM).
        // Also cap runaway FIFO bursts (e.g. after Windows Sleep/Resume) to keep long 180s+ buffers
        // strictly A/V synchronized.
        let max_fifo_i16 = AUDIO_SAMPLE_RATE as usize * AUDIO_CHANNELS as usize; // 1.0 s cap
        let unread_i16 = pcm_48k_fifo.len().saturating_sub(pcm_48k_read_pos);
        if unread_i16 > max_fifo_i16 {
            let excess = (unread_i16 - max_fifo_i16) & !1;
            pcm_48k_read_pos += excess;
            samples_emitted_48k += (excess / 2) as u64;
        }

        let elapsed_ns = session_start.elapsed().as_nanos();
        let target_samples_48k =
            ((elapsed_ns * AUDIO_SAMPLE_RATE as u128) / 1_000_000_000) as u64;
        let unread_after_cap = pcm_48k_fifo.len().saturating_sub(pcm_48k_read_pos);
        let produced_so_far = samples_emitted_48k + (unread_after_cap / 2) as u64;

        let lag = target_samples_48k.saturating_sub(produced_so_far);
        let silence_threshold = if wasapi_packets_this_tick > 0 { 1920 } else { 720 };
        if lag >= silence_threshold {
            // Cap single fill chunk to 1 second so resume-from-sleep doesn't allocate huge buffers.
            let fill = (lag as usize).min(AUDIO_SAMPLE_RATE as usize);
            pcm_48k_fifo.resize(pcm_48k_fifo.len() + fill * 2, 0);
            silent_fill_frames += fill as u64;
            if lag > AUDIO_SAMPLE_RATE as u64 {
                let unread_now = pcm_48k_fifo.len().saturating_sub(pcm_48k_read_pos);
                samples_emitted_48k = target_samples_48k.saturating_sub((unread_now / 2) as u64);
            }
        }

        // Feed exact 1024-sample AAC frames into the Media Foundation AAC MFT.
        let chunk_i16_len = AAC_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
        let offset_hns = system_controls
            .as_ref()
            .map(|c| c.offset_100ns())
            .unwrap_or(0);
        let sys_vol = system_controls.as_ref().map(|c| c.volume()).unwrap_or(1.0);
        while pcm_48k_fifo.len().saturating_sub(pcm_48k_read_pos) >= chunk_i16_len {
            let chunk = &mut pcm_48k_fifo[pcm_48k_read_pos..pcm_48k_read_pos + chunk_i16_len];
            let base_pts_hns = ((samples_emitted_48k as i128 * 10_000_000)
                / AUDIO_SAMPLE_RATE as i128) as i64;
            let pts_hns = base_pts_hns.saturating_add(offset_hns).max(0);

            // Mix selected extra applications (Discord, Spotify, etc.) into the game audio track
            // with soft clipping before updating the system VU-meter and mixing the microphone.
            if let Some(ref extra) = extra_apps_mixer {
                extra.mix_into(chunk, sys_vol);
            }

            // Update the system/game VU-meter on the combined (game + extra_audio_apps) chunk
            // BEFORE mixing microphone voice, so both active game AND Spotify/Discord move the bar!
            if mic_controls.is_none() {
                if let Some(ref sys_ctrl) = system_controls {
                    let combined_peak = measure_pcm_peak(chunk);
                    sys_ctrl.update_peak(combined_peak);
                }
            }

            // Mix microphone PCM into Track 1 right before AAC encoding when single-track mix is enabled!
            if let Some(ref mixer) = mic_mixer {
                mixer.mix_into(chunk);
            }

            // Never abort the entire Track 1 / microphone audio thread on a transient AAC MFT
            // error: recreate the AAC encoder cleanly so game + mic keep recording seamlessly.
            match encoder.encode_pcm_into(chunk, pts_hns, &mut aac_pkt_buf) {
                Ok(()) => {
                    for pkt in aac_pkt_buf.drain(..) {
                        packets_encoded += 1;
                        let pkt = Arc::new(pkt);
                        live_hub.send_audio(track, &pkt);
                        ring_buffer.push_audio(track, pkt);
                    }
                }
                Err(err) => {
                    if last_aac_err_log
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
                    {
                        last_aac_err_log = Some(Instant::now());
                        warn!(
                            track = label,
                            error = %err,
                            "AAC MFT encode_pcm error; recreating AAC encoder without killing audio track"
                        );
                    }
                    if let Ok(fresh_enc) = AacEncoder::new(label, audio_bitrate_kbps) {
                        encoder = fresh_enc;
                    }
                }
            }
            pcm_48k_read_pos += chunk_i16_len;
            samples_emitted_48k += AAC_FRAME_SAMPLES as u64;
        }

        // Compact consumed FIFO prefix lazily (amortized zero memmove on most ticks).
        if pcm_48k_read_pos >= pcm_48k_fifo.len() {
            pcm_48k_fifo.clear();
            pcm_48k_read_pos = 0;
        } else if pcm_48k_read_pos >= chunk_i16_len * 4 {
            let rem = pcm_48k_fifo.len() - pcm_48k_read_pos;
            pcm_48k_fifo.copy_within(pcm_48k_read_pos.., 0);
            pcm_48k_fifo.truncate(rem);
            pcm_48k_read_pos = 0;
        }
    }

    if pcm_48k_read_pos < pcm_48k_fifo.len() {
        let chunk_i16_len = AAC_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
        if pcm_48k_read_pos > 0 {
            let rem = pcm_48k_fifo.len() - pcm_48k_read_pos;
            pcm_48k_fifo.copy_within(pcm_48k_read_pos.., 0);
            pcm_48k_fifo.truncate(rem);
        }
        if pcm_48k_fifo.len() < chunk_i16_len {
            pcm_48k_fifo.resize(chunk_i16_len, 0);
        }
        let sys_vol = system_controls.as_ref().map(|c| c.volume()).unwrap_or(1.0);
        if let Some(ref extra) = extra_apps_mixer {
            extra.mix_into(&mut pcm_48k_fifo[..chunk_i16_len], sys_vol);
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
        if encoder
            .encode_pcm_into(&pcm_48k_fifo[..chunk_i16_len], pts_hns, &mut aac_pkt_buf)
            .is_ok()
        {
            for pkt in aac_pkt_buf.drain(..) {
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
        let sys_max = system_controls
            .as_ref()
            .map(|c| c.session_max_peak())
            .unwrap_or(0.0);
        info!(
            track = label,
            aac_packets = packets_encoded,
            non_silent_packets,
            silent_packets,
            stream_peak_max = format_args!("{:.4}", stream_peak_max),
            system_audio_peak_max = format_args!("{:.4}", sys_max),
            silent_fill_ms = format_args!(
                "{:.1}",
                silent_fill_frames as f64 * 1000.0 / AUDIO_SAMPLE_RATE as f64
            ),
            "WASAPI audio worker stopped cleanly"
        );
    }
    Ok(())
}

fn activate_render_loopback_device(
    device: &IMMDevice,
) -> Result<(
    IAudioClient,
    IAudioCaptureClient,
    SourceFormat,
    String,
    Option<String>,
)> {
    let audio_client: IAudioClient = unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) for SystemLoopback failed")?
    };
    let dev_name =
        get_device_friendly_name(device).unwrap_or_else(|| "Default Render Loopback".to_string());
    let endpoint_id = get_device_id(device);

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
    Ok((audio_client, capture_client, src_fmt?, dev_name, endpoint_id))
}

fn init_system_loopback(
    device_id: Option<&str>,
    quiet_log: bool,
) -> Result<(
    IAudioClient,
    IAudioCaptureClient,
    SourceFormat,
    String,
    Option<String>,
    bool,
)> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator) failed")?
    };

    let open_default = || -> Result<IMMDevice> {
        unsafe {
            enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("GetDefaultAudioEndpoint(eRender, eConsole) failed")
        }
    };

    let requested = device_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(id) = requested {
        let wide_id = HSTRING::from(id);
        // CRITICAL: IMMDeviceEnumerator::GetDevice() succeeds even for UNPLUGGED / NOTPRESENT
        // devices! Verify DEVICE_STATE_ACTIVE before attempting activation, and wrap the entire
        // Activate -> GetMixFormat -> Initialize -> GetService chain in the fallback path.
        let direct = unsafe { enumerator.GetDevice(&wide_id) }
            .ok()
            .filter(is_device_state_active);
        if let Some(dev) =
            direct.or_else(|| find_active_endpoint_by_id_or_name(&enumerator, eRender, id))
        {
            match activate_render_loopback_device(&dev) {
                Ok((client, cap, fmt, name, ep_id)) => {
                    return Ok((client, cap, fmt, name, ep_id, true));
                }
                Err(err) => {
                    if !quiet_log {
                        warn!(
                            device_id = id,
                            error = %err,
                            "Configured output device failed full WASAPI init; temporarily falling back to default Windows output"
                        );
                    }
                }
            }
        } else if !quiet_log {
            warn!(
                device_id = id,
                "Configured output device not DEVICE_STATE_ACTIVE; temporarily falling back to default render endpoint"
            );
        }

        let fallback_dev = open_default()?;
        let (client, cap, fmt, name, ep_id) = activate_render_loopback_device(&fallback_dev)?;
        return Ok((client, cap, fmt, name, ep_id, false));
    }

    let default_dev = open_default()?;
    let (client, cap, fmt, name, ep_id) = activate_render_loopback_device(&default_dev)?;
    Ok((client, cap, fmt, name, ep_id, true))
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
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, timeout) = cvar
            .wait_timeout_while(guard, Duration::from_secs(5), |completed| !*completed)
            .unwrap_or_else(|e| e.into_inner());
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

    // In VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK mode, GetMixFormat() is unsupported (E_NOTIMPL).
    // Initialize with standard 32-bit IEEE float stereo 48 kHz first (native Windows Audio Engine
    // format), falling back to 44.1 kHz float32 and 48 kHz 16-bit PCM if needed.
    let candidates: [(u16, u32, u16, SampleEncoding); 3] = [
        (WAVE_FORMAT_IEEE_FLOAT, 48_000, 32, SampleEncoding::Float32),
        (WAVE_FORMAT_IEEE_FLOAT, 44_100, 32, SampleEncoding::Float32),
        (WAVE_FORMAT_PCM as u16, 48_000, 16, SampleEncoding::Int16),
    ];

    let mut chosen_fmt: Option<SourceFormat> = None;
    let mut last_init_err: Option<windows::core::Error> = None;

    for (tag, rate, bits, encoding) in candidates {
        let block_align = (AUDIO_CHANNELS as u16) * (bits / 8);
        let avg_bytes_per_sec = rate * block_align as u32;
        let wfx = WAVEFORMATEX {
            wFormatTag: tag,
            nChannels: AUDIO_CHANNELS as u16,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: avg_bytes_per_sec,
            nBlockAlign: block_align,
            wBitsPerSample: bits,
            cbSize: 0,
        };

        let init_res = unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                1_000_000,
                0,
                &wfx,
                None,
            )
        };
        match init_res {
            Ok(()) => {
                chosen_fmt = Some(SourceFormat {
                    sample_rate: rate,
                    channels: AUDIO_CHANNELS as u16,
                    block_align,
                    encoding,
                });
                break;
            }
            Err(err) => {
                warn!(
                    target_pid,
                    format_tag = tag,
                    sample_rate = rate,
                    bits_per_sample = bits,
                    hresult = format_args!("0x{:08x}", err.code().0 as u32),
                    error = %err,
                    "IAudioClient::Initialize(ProcessLoopback) candidate format rejected; trying fallback"
                );
                last_init_err = Some(err);
            }
        }
    }

    let src_fmt = match chosen_fmt {
        Some(fmt) => fmt,
        None => {
            if let Some(err) = last_init_err {
                return Err(err).context("IAudioClient::Initialize(ProcessLoopback) failed for all candidate formats");
            }
            bail!("IAudioClient::Initialize(ProcessLoopback) failed");
        }
    };

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .context("IAudioClient::GetService(IAudioCaptureClient) for ProcessLoopback failed")?
    };

    info!(
        target_pid,
        sample_rate = src_fmt.sample_rate,
        channels = src_fmt.channels,
        encoding = ?src_fmt.encoding,
        block_align = src_fmt.block_align,
        "Process Loopback IAudioClient initialized (SHARED + LOOPBACK)"
    );
    Ok((audio_client, capture_client, src_fmt))
}

fn activate_mic_capture_device(
    device: &IMMDevice,
) -> Result<(
    IAudioClient,
    IAudioCaptureClient,
    SourceFormat,
    String,
    Option<String>,
)> {
    let audio_client: IAudioClient = unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) for Microphone failed")?
    };
    let friendly_name =
        get_device_friendly_name(device).unwrap_or_else(|| "Default Microphone".to_string());
    let endpoint_id = get_device_id(device);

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
    Ok((
        audio_client,
        capture_client,
        src_fmt?,
        friendly_name,
        endpoint_id,
    ))
}

/// Initializes a WASAPI microphone endpoint (`eCapture`).
/// When `device_id` is `None`, prefers `eConsole` (Windows primary default microphone) first and
/// falls back to `eCommunications`, avoiding inactive webcam / Hands-Free communications inputs.
/// Returns `(client, capture_client, format, friendly_name, endpoint_id, matched_preferred)`.
fn init_microphone(
    device_id: Option<&str>,
    quiet_log: bool,
) -> Result<(
    IAudioClient,
    IAudioCaptureClient,
    SourceFormat,
    String,
    Option<String>,
    bool,
)> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator) failed")?
    };

    let open_default = || -> Result<IMMDevice> {
        unsafe {
            enumerator
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications))
                .context("No default microphone endpoint found (eConsole / eCommunications)")
        }
    };

    let requested = device_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(id) = requested {
        let wide_id = HSTRING::from(id);
        let direct = unsafe { enumerator.GetDevice(&wide_id) }
            .ok()
            .filter(is_device_state_active);
        if let Some(dev) =
            direct.or_else(|| find_active_endpoint_by_id_or_name(&enumerator, eCapture, id))
        {
            match activate_mic_capture_device(&dev) {
                Ok((client, cap, fmt, name, ep_id)) => {
                    return Ok((client, cap, fmt, name, ep_id, true));
                }
                Err(err) => {
                    if !quiet_log {
                        warn!(
                            device_id = id,
                            error = %err,
                            "Selected microphone failed full WASAPI init; temporarily falling back to default microphone"
                        );
                    }
                }
            }
        } else if !quiet_log {
            warn!(
                device_id = id,
                "Selected microphone not DEVICE_STATE_ACTIVE; temporarily falling back to default microphone"
            );
        }

        let fallback_dev = open_default()?;
        let (client, cap, fmt, name, ep_id) = activate_mic_capture_device(&fallback_dev)?;
        return Ok((client, cap, fmt, name, ep_id, false));
    }

    let default_dev = open_default()?;
    let (client, cap, fmt, name, ep_id) = activate_mic_capture_device(&default_dev)?;
    Ok((client, cap, fmt, name, ep_id, true))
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

/// Exponential backoff schedule (`5s -> 10s -> 20s -> 60s`) for WASAPI stall watchdog reconnects
/// so virtual audio devices (e.g. `FxSound Speakers`, `Voicemeeter`, `VB-Cable`) never loop every 5 seconds.
fn wasapi_stall_backoff(consecutive_stalls: u32) -> Duration {
    match consecutive_stalls {
        0 => Duration::from_secs(5),
        1 => Duration::from_secs(10),
        2 => Duration::from_secs(20),
        _ => Duration::from_secs(60),
    }
}

/// Detects common virtual audio enhancers / software loopback drivers whose WASAPI endpoints
/// frequently remain `DEVICE_STATE_ACTIVE` with an open render session while delivering 0 or
/// brief silent loopback packets during silence.
fn is_virtual_audio_device_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "fxsound",
        "voicemeeter",
        "vb-audio",
        "cable input",
        "cable output",
        "virtual",
        "steelseries sonar",
        "nahimic",
        "elgato wave",
        "steam streaming",
        "nvidia broadcast",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// State machine for the WASAPI dead-stream stall watchdog.
/// Requires either real non-silent audio OR sustained continuous delivery (`>= 80` WASAPI packets,
/// ~0.8 s) before resetting `consecutive_stalls`, so virtual audio devices that emit a single
/// dummy silent buffer right after `IAudioClient::Start()` cannot reset backoff back to 5 seconds.
#[derive(Debug, Default)]
struct StallWatchdogState {
    consecutive_stalls: u32,
    packets_since_reopen: u32,
    suppressed_logged: bool,
}

impl StallWatchdogState {
    const SUSTAINED_PACKETS_TO_RESET: u32 = 80;

    fn new() -> Self {
        Self::default()
    }

    fn on_packets(&mut self, packet_count: u32, any_non_silent: bool) {
        if packet_count == 0 {
            return;
        }
        self.packets_since_reopen = self.packets_since_reopen.saturating_add(packet_count);
        if any_non_silent || self.packets_since_reopen >= Self::SUSTAINED_PACKETS_TO_RESET {
            self.consecutive_stalls = 0;
            self.suppressed_logged = false;
        }
    }

    fn on_stall_reconnect(&mut self) -> u32 {
        self.consecutive_stalls = self.consecutive_stalls.saturating_add(1);
        self.packets_since_reopen = 0;
        self.consecutive_stalls
    }

    fn on_stream_reopened(&mut self) {
        self.packets_since_reopen = 0;
    }

    fn reset_hard(&mut self) {
        self.consecutive_stalls = 0;
        self.packets_since_reopen = 0;
        self.suppressed_logged = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasapi_stall_backoff_escalates_exponentially() {
        assert_eq!(wasapi_stall_backoff(0), Duration::from_secs(5));
        assert_eq!(wasapi_stall_backoff(1), Duration::from_secs(10));
        assert_eq!(wasapi_stall_backoff(2), Duration::from_secs(20));
        assert_eq!(wasapi_stall_backoff(3), Duration::from_secs(60));
        assert_eq!(wasapi_stall_backoff(10), Duration::from_secs(60));
    }

    #[test]
    fn stall_watchdog_ignores_brief_silent_packets_after_reconnect() {
        let mut wd = StallWatchdogState::new();
        assert_eq!(wd.on_stall_reconnect(), 1);
        // Simulate FxSound Speakers emitting 1-5 dummy silent packets immediately after reconnect:
        // must NOT reset backoff counter back to 0.
        for _ in 0..5 {
            wd.on_packets(1, false);
        }
        assert_eq!(wd.consecutive_stalls, 1);
        assert_eq!(wd.on_stall_reconnect(), 2);
        assert_eq!(wasapi_stall_backoff(wd.consecutive_stalls), Duration::from_secs(20));

        // Actual non-silent audio immediately resets backoff.
        wd.on_packets(1, true);
        assert_eq!(wd.consecutive_stalls, 0);

        // Sustained continuous silent delivery (>= 80 packets) also resets backoff.
        assert_eq!(wd.on_stall_reconnect(), 1);
        wd.on_packets(StallWatchdogState::SUSTAINED_PACKETS_TO_RESET, false);
        assert_eq!(wd.consecutive_stalls, 0);
    }

    #[test]
    fn virtual_audio_device_name_detection() {
        assert!(is_virtual_audio_device_name("FxSound Speakers (FxSound Audio Enhancer)"));
        assert!(is_virtual_audio_device_name("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"));
        assert!(is_virtual_audio_device_name("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(!is_virtual_audio_device_name("Speakers (Realtek(R) Audio)"));
        assert!(!is_virtual_audio_device_name("Headphones (HyperX Cloud II)"));
    }

    #[test]
    fn mic_denoiser_bypasses_when_muted_or_sustained_silence() {
        let mut denoiser = MicDenoiser::new();
        let mut out = Vec::new();
        let frame_stereo = vec![20i16; DenoiseState::FRAME_SIZE * 2];

        // Disabled -> OFF mode and direct pass-through.
        let mode_off = denoiser.process_stereo_48k(&frame_stereo, false, 0.7, false, &mut out);
        assert_eq!(mode_off, RnnoiseMode::Off);
        assert_eq!(out, frame_stereo);

        // Muted -> immediate pass-through (zero RNNoise work, streak reset).
        let mode_muted = denoiser.process_stereo_48k(&frame_stereo, true, 0.7, true, &mut out);
        assert_eq!(mode_muted, RnnoiseMode::Muted);
        assert_eq!(out.len(), frame_stereo.len());
        assert_eq!(denoiser.silent_frames_streak, 0);

        // Sustained silence (< RNNOISE_SILENCE_PEAK) enters silence-skip after holdover frames.
        let mut last_mode = RnnoiseMode::Active;
        for _ in 0..=RNNOISE_SILENCE_HOLD_FRAMES + 2 {
            last_mode = denoiser.process_stereo_48k(&frame_stereo, true, 0.7, false, &mut out);
        }
        assert_eq!(last_mode, RnnoiseMode::IdleSkip);
        assert!(denoiser.silent_frames_streak > RNNOISE_SILENCE_HOLD_FRAMES);
        assert!(denoiser.was_in_silence_skip);
        assert_eq!(out, frame_stereo);

        // Active voice frame immediately resets silence streak, applies smooth wake crossfade on
        // sample 0 (starting cleanly at raw level instead of jumping), and engages RNNoise.
        let loud = vec![4000i16; DenoiseState::FRAME_SIZE * 2];
        let mode_active = denoiser.process_stereo_48k(&loud, true, 0.7, false, &mut out);
        assert_eq!(mode_active, RnnoiseMode::Active);
        assert_eq!(denoiser.silent_frames_streak, 0);
        assert!(!denoiser.was_in_silence_skip);
        assert_eq!(out.len(), loud.len());
        // Sample 0 of wake crossfade starts smoothly at raw input (t = 0.0 -> no click).
        assert!((out[0] as i32 - 4000).abs() <= 2);
    }

    #[test]
    fn mic_denoiser_preserves_idle_skip_on_subframe_chunks() {
        let mut denoiser = MicDenoiser::new();
        let mut out = Vec::new();
        let silent_full = vec![10i16; DenoiseState::FRAME_SIZE * 2];
        for _ in 0..=RNNOISE_SILENCE_HOLD_FRAMES + 2 {
            let _ = denoiser.process_stereo_48k(&silent_full, true, 0.7, false, &mut out);
        }
        assert!(denoiser.was_in_silence_skip);

        // Feed a sub-frame (< 480 stereo frames) chunk: must stay in IdleSkip (not flicker to Active).
        let sub_frame = vec![10i16; 200 * 2];
        let mode = denoiser.process_stereo_48k(&sub_frame, true, 0.7, false, &mut out);
        assert_eq!(mode, RnnoiseMode::IdleSkip);
        assert!(out.is_empty());
    }
}
