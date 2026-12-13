use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecChoice {
    Auto,
    Av1,
    Hevc,
    H264,
}

impl CodecChoice {
    pub fn label(self) -> &'static str {
        match self {
            CodecChoice::Auto => "Авто (AV1 → HEVC → H.264)",
            CodecChoice::Av1 => "AV1 (лучшее сжатие)",
            CodecChoice::Hevc => "HEVC (H.265)",
            CodecChoice::H264 => "H.264 (макс. совместимость)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioModeConfig {
    SystemLoopback,
    ProcessLoopback,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverlayCorner {
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

impl OverlayCorner {
    pub fn label(self) -> &'static str {
        match self {
            OverlayCorner::TopRight => "Правый верхний",
            OverlayCorner::TopLeft => "Левый верхний",
            OverlayCorner::BottomRight => "Правый нижний",
            OverlayCorner::BottomLeft => "Левый нижний",
        }
    }
}

/// GPU output resolution scaling preset (performed in VRAM by `ID3D11VideoProcessor`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolutionPreset {
    Native,
    P1080,
    P720,
}

impl ResolutionPreset {
    pub fn label(self) -> &'static str {
        match self {
            ResolutionPreset::Native => "Нативное (монитор)",
            ResolutionPreset::P1080 => "1920x1080 (Full HD)",
            ResolutionPreset::P720 => "1280x720 (HD)",
        }
    }

    pub fn resolve(self, native_w: u32, native_h: u32) -> (u32, u32) {
        match self {
            ResolutionPreset::Native => (native_w & !1, native_h & !1),
            ResolutionPreset::P1080 => (1920, 1080),
            ResolutionPreset::P720 => (1280, 720),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RateControlMode {
    Cbr,
    Vbr,
}

impl RateControlMode {
    pub fn label(self) -> &'static str {
        match self {
            RateControlMode::Cbr => "CBR (постоянный)",
            RateControlMode::Vbr => "VBR (переменный, экономит место)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorRangeMode {
    Limited,
    Full,
}

impl ColorRangeMode {
    pub fn label(self) -> &'static str {
        match self {
            ColorRangeMode::Limited => "Limited (TV, BT.709)",
            ColorRangeMode::Full => "Full (PC, BT.709)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CaptureSource {
    #[default]
    Monitor,
    Window {
        title_or_exe: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CaptureBackendChoice {
    #[default]
    Dxgi,
    Wgc,
}

impl CaptureBackendChoice {
    pub fn label(self) -> &'static str {
        match self {
            CaptureBackendChoice::Dxgi => "DXGI (Fullscreen / 4:3)",
            CaptureBackendChoice::Wgc => "WGC (Оконный / Borderless)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SaveSoundPreset {
    #[default]
    Chime,
    Pop,
    Shutter,
    Custom,
}

impl SaveSoundPreset {
    pub fn label(self) -> &'static str {
        match self {
            SaveSoundPreset::Chime => "Мягкий колокольчик (Chime)",
            SaveSoundPreset::Pop => "Тихий поп (Pop)",
            SaveSoundPreset::Shutter => "Клик затвора (Shutter)",
            SaveSoundPreset::Custom => "Свой .wav файл",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderLatencyMode {
    LowLatency,
    Quality,
}

impl EncoderLatencyMode {
    pub fn label(self) -> &'static str {
        match self {
            EncoderLatencyMode::LowLatency => "Low Latency (мин. задержка)",
            EncoderLatencyMode::Quality => "Quality (макс. качество)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub buffer_secs: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub codec: CodecChoice,
    /// Capture source (entire primary monitor or specific application window via WGC).
    pub capture_source: CaptureSource,
    /// Pro video settings
    pub capture_backend: CaptureBackendChoice,
    pub resolution_preset: ResolutionPreset,
    pub rate_control: RateControlMode,
    pub gop_secs: u32,
    pub color_range: ColorRangeMode,
    pub latency_mode: EncoderLatencyMode,
    /// Audio settings
    pub audio_mode: AudioModeConfig,
    /// Specific WASAPI Render endpoint ID (`None` = Windows default output device).
    pub output_device_id: Option<String>,
    /// Linear game/system audio volume multiplier (`0.0..=1.5`, default `1.0`).
    pub system_volume: f32,
    /// Audio timestamp synchronization offset in milliseconds (`-200..=200`, default `0`).
    pub audio_offset_ms: i32,
    pub audio_bitrate_kbps: u32,
    /// Additional applications (by `.exe` filename, e.g. `"Discord.exe"`, `"Spotify.exe"`) whose
    /// audio is captured via WASAPI Process Loopback and mixed into the game track in
    /// `ProcessLoopback` mode. Persisted across restarts.
    pub extra_audio_apps: Vec<String>,
    pub mic_enabled: bool,
    pub mic_device_id: Option<String>,
    /// Linear microphone gain multiplier (`0.5..=2.0`, default `1.0`).
    pub mic_gain: f32,
    /// Neural RNNoise microphone noise suppression (`nnnoiseless`, default `true`).
    pub mic_noise_suppression: bool,
    /// RNNoise Wet/Dry mix strength (`0.0..=1.0`, default `0.7` = 70%).
    pub mic_noise_suppression_strength: f32,
    /// RMS Noise Gate threshold (`0.0..=0.25`, default `0.0` = disabled).
    pub mic_noise_gate: f32,
    /// When `false` (default), mic PCM is mixed into Track 1 with soft clipping.
    pub mic_separate_track: bool,
    /// Hotkeys & storage
    pub hotkey: String,
    pub record_hotkey: String,
    pub output_dir: PathBuf,
    pub sort_by_game_folder: bool,
    pub max_folder_gb: u32,
    pub play_sound_on_save: bool,
    pub save_sound_preset: SaveSoundPreset,
    pub save_sound_volume: f32,
    pub save_sound_custom_path: Option<PathBuf>,
    pub autostart: bool,
    /// When `true` (default), clicking window 'X' hides the app to the system tray (0% UI overhead).
    /// When `false`, clicking 'X' exits the application completely.
    pub minimize_to_tray_on_close: bool,
    /// Overlay settings
    pub overlay_toasts_enabled: bool,
    pub overlay_indicator_enabled: bool,
    pub overlay_corner: OverlayCorner,
    pub overlay_hotkey: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            buffer_secs: 30,
            fps: 60,
            bitrate_mbps: 22,
            codec: CodecChoice::Auto,
            capture_source: CaptureSource::Monitor,
            capture_backend: CaptureBackendChoice::Dxgi,
            resolution_preset: ResolutionPreset::Native,
            rate_control: RateControlMode::Cbr,
            gop_secs: 1,
            color_range: ColorRangeMode::Limited,
            latency_mode: EncoderLatencyMode::LowLatency,
            audio_mode: AudioModeConfig::SystemLoopback,
            output_device_id: None,
            system_volume: 1.0,
            audio_offset_ms: 0,
            audio_bitrate_kbps: 256,
            extra_audio_apps: Vec::new(),
            mic_enabled: true,
            mic_device_id: None,
            mic_gain: 1.0,
            mic_noise_suppression: true,
            mic_noise_suppression_strength: 0.7,
            mic_noise_gate: 0.0,
            mic_separate_track: false,
            hotkey: "Alt+F10".to_string(),
            record_hotkey: "Alt+F9".to_string(),
            output_dir: PathBuf::from("replays"),
            sort_by_game_folder: false,
            max_folder_gb: 0,
            play_sound_on_save: true,
            save_sound_preset: SaveSoundPreset::Chime,
            save_sound_volume: 0.5,
            save_sound_custom_path: None,
            autostart: false,
            minimize_to_tray_on_close: true,
            overlay_toasts_enabled: true,
            overlay_indicator_enabled: true,
            overlay_corner: OverlayCorner::TopRight,
            overlay_hotkey: "Alt+F8".to_string(),
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let beside_exe = dir.join("config.toml");
                if beside_exe.exists() {
                    return beside_exe;
                }
                let dir_str = dir.to_string_lossy().to_lowercase();
                if !dir_str.contains(r"\program files") {
                    return beside_exe;
                }
            }
        }

        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata)
                .join("rust-replay")
                .join("config.toml");
        }

        PathBuf::from("config.toml")
    }

    pub fn load_or_default() -> (Self, PathBuf) {
        let path = Self::config_path();
        if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(text) => match toml::from_str::<Self>(&text) {
                    Ok(mut cfg) => {
                        cfg.sanitize();
                        info!(path = %path.display(), "Loaded configuration from config.toml");
                        return (cfg, path);
                    }
                    Err(err) => {
                        warn!(
                            path = %path.display(),
                            error = %err,
                            "Failed to parse config.toml; using defaults"
                        );
                    }
                },
                Err(err) => {
                    warn!(
                        path = %path.display(),
                        error = %err,
                        "Failed to read config.toml; using defaults"
                    );
                }
            }
        }

        let cfg = Self::default();
        if let Err(err) = cfg.save_to(&path) {
            warn!(path = %path.display(), error = %err, "Could not write initial config.toml");
        }
        (cfg, path)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create config directory {}", parent.display())
                })?;
            }
        }
        let serialized =
            toml::to_string_pretty(self).context("Failed to serialize AppConfig to TOML")?;
        std::fs::write(path, serialized)
            .with_context(|| format!("Failed to write config file {}", path.display()))?;
        info!(path = %path.display(), "Saved configuration to config.toml");
        Ok(())
    }

    pub fn sanitize(&mut self) {
        self.buffer_secs = self.buffer_secs.clamp(5, 1200);
        if !matches!(self.fps, 30 | 60 | 90 | 120) {
            self.fps = 60;
        }
        self.bitrate_mbps = self.bitrate_mbps.clamp(4, 50);
        if !matches!(self.gop_secs, 1 | 2 | 3) {
            self.gop_secs = 1;
        }
        if !matches!(self.audio_bitrate_kbps, 128 | 192 | 256 | 320) {
            self.audio_bitrate_kbps = 256;
        }
        // Normalize extra_audio_apps: trim, drop empty, deduplicate case-insensitively.
        let mut deduped: Vec<String> = Vec::with_capacity(self.extra_audio_apps.len());
        for exe in &self.extra_audio_apps {
            let trimmed = exe.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !deduped.iter().any(|e| e.eq_ignore_ascii_case(trimmed)) {
                deduped.push(trimmed.to_string());
            }
        }
        self.extra_audio_apps = deduped;
        if !self.system_volume.is_finite() {
            self.system_volume = 1.0;
        }
        self.system_volume = self.system_volume.clamp(0.0, 1.5);
        self.audio_offset_ms = self.audio_offset_ms.clamp(-200, 200);
        if !self.mic_gain.is_finite() {
            self.mic_gain = 1.0;
        }
        self.mic_gain = self.mic_gain.clamp(0.5, 2.0);
        if !self.mic_noise_suppression_strength.is_finite() {
            self.mic_noise_suppression_strength = 0.7;
        }
        self.mic_noise_suppression_strength = self.mic_noise_suppression_strength.clamp(0.0, 1.0);
        if !self.mic_noise_gate.is_finite() {
            self.mic_noise_gate = 0.0;
        }
        self.mic_noise_gate = self.mic_noise_gate.clamp(0.0, 0.25);
        if !self.save_sound_volume.is_finite() {
            self.save_sound_volume = 0.5;
        }
        self.save_sound_volume = self.save_sound_volume.clamp(0.1, 1.0);
        self.max_folder_gb = self.max_folder_gb.min(10_000);
        if self.hotkey.trim().is_empty() {
            self.hotkey = "Alt+F10".to_string();
        }
        if self.record_hotkey.trim().is_empty() {
            self.record_hotkey = "Alt+F9".to_string();
        }
        if self.overlay_hotkey.trim().is_empty() {
            self.overlay_hotkey = "Alt+F8".to_string();
        }
        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = PathBuf::from("replays");
        }
    }

    pub fn resolved_output_dir(&self) -> PathBuf {
        if self.output_dir.is_absolute() {
            self.output_dir.clone()
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(&self.output_dir)
        } else {
            self.output_dir.clone()
        }
    }

    /// Estimates replay file size and RAM footprint in megabytes for the current video + audio settings.
    pub fn estimated_size_mb(&self) -> f64 {
        let mut video_bps = self.bitrate_mbps as f64 * 1_000_000.0;
        if self.rate_control == RateControlMode::Vbr {
            video_bps *= 0.85;
        }
        let audio_tracks = match (self.audio_mode, self.mic_enabled, self.mic_separate_track) {
            (AudioModeConfig::Off, false, _) => 0,
            (AudioModeConfig::Off, true, _) => 1,
            (_, true, true) => 2,
            _ => 1,
        };
        let audio_bps = audio_tracks as f64 * (self.audio_bitrate_kbps as f64 * 1000.0);
        let total_bytes = ((video_bps + audio_bps) / 8.0) * self.buffer_secs as f64;
        total_bytes / (1024.0 * 1024.0)
    }
}
