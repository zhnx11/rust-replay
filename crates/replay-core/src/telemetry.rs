use std::path::PathBuf;

/// Typed runtime operating mode for the RNNoise microphone denoiser, shared lock-free across
/// `replay-capture` and `replay-app` telemetry without stringly-typed flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RnnoiseMode {
    #[default]
    Off = 0,
    Muted = 1,
    IdleSkip = 2,
    Active = 3,
}

impl RnnoiseMode {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Off,
            1 => Self::Muted,
            2 => Self::IdleSkip,
            _ => Self::Active,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Muted => "muted",
            Self::IdleSkip => "idle-skip",
            Self::Active => "active",
        }
    }
}

/// Details of a freshly saved replay or direct-recording MP4 (passed to Toast notifications and UI).
#[derive(Debug, Clone)]
pub struct SavedReplayInfo {
    pub path: PathBuf,
    pub duration_secs: f64,
    pub size_mb: f64,
    pub is_direct_recording: bool,
}

/// Live, thread-safe telemetry exposed by `ReplayEngine` to the UI, tray, and overlay.
#[derive(Debug, Clone, Default)]
pub struct EngineStatus {
    pub is_recording: bool,
    pub is_direct_recording: bool,
    pub direct_recording_secs: f64,
    pub active_codec: String,
    pub capture_backend: String,
    pub resolution: (u32, u32),
    pub fps: u32,
    pub buffer_ram_mb: f64,
    pub buffered_secs: f64,
    pub last_saved_path: Option<PathBuf>,
    pub last_error: Option<String>,
    pub audio_track1_active: bool,
    pub mic_active: bool,
    pub mic_mixed_into_track1: bool,
    pub process_loopback_pid: Option<u32>,
    pub process_loopback_name: Option<String>,
    pub process_loopback_error: Option<String>,
    pub window_capture_waiting: bool,
    pub encoded_video_bytes: u64,
    pub capture_warning: Option<String>,
    pub active_extra_audio_apps: Vec<String>,
}

/// Aggregated pipeline telemetry snapshot logged periodically to `rust-replay.log`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PipelineTelemetrySnapshot {
    pub window_secs: f64,
    pub new_dxgi_frames: u64,
    pub static_timeout_frames: u64,
    pub cursor_only_frames: u64,
    pub cached_nv12_reuses: u64,
    pub dropped_frames: u64,
    pub reinit_ticks: u64,
    pub dxgi_access_lost: u64,
    pub encoded_packets: u64,
    pub avg_capture_ms: f64,
    pub max_capture_ms: f64,
    pub avg_convert_ms: f64,
    pub max_convert_ms: f64,
    pub avg_encode_ms: f64,
    pub max_encode_ms: f64,
}
