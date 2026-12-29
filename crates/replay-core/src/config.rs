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

/// Legacy GPU output resolution scaling preset (kept for backwards compatibility with pre-0.3.4
/// `config.toml`; migrated automatically into `OutputResolution` inside `AppConfig::sanitize`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ResolutionPreset {
    #[default]
    Native,
    P1080,
    P720,
}

/// Full output resolution selection for replays and direct recordings (scaled on GPU via D3D11
/// `ID3D11VideoProcessor` at virtually 0% overhead).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum OutputResolution {
    #[default]
    Native,
    P720,
    P1080,
    P1440,
    P2160,
    Custom {
        width: u32,
        height: u32,
    },
}

impl OutputResolution {
    pub const MIN_W: u32 = 320;
    pub const MAX_W: u32 = 7680;
    pub const MIN_H: u32 = 240;
    pub const MAX_H: u32 = 4320;

    /// Clamps `width`/`height` into valid encoder bounds and rounds down to even numbers (`& !1`),
    /// required by NV12 chroma subsampling and hardware H.264 / HEVC / AV1 MFTs.
    #[inline]
    pub fn clamp_even(width: u32, height: u32) -> (u32, u32) {
        let w = width.clamp(Self::MIN_W, Self::MAX_W) & !1;
        let h = height.clamp(Self::MIN_H, Self::MAX_H) & !1;
        (w.max(Self::MIN_W), h.max(Self::MIN_H))
    }

    pub fn sanitized(self) -> Self {
        match self {
            OutputResolution::Custom { width, height } => {
                let (w, h) = Self::clamp_even(width, height);
                OutputResolution::Custom {
                    width: w,
                    height: h,
                }
            }
            other => other,
        }
    }

    pub fn label(self) -> String {
        match self {
            OutputResolution::Native => "Как на экране (Native)".to_string(),
            OutputResolution::P720 => "1280x720 (HD)".to_string(),
            OutputResolution::P1080 => "1920x1080 (Full HD)".to_string(),
            OutputResolution::P1440 => "2560x1440 (2K QHD)".to_string(),
            OutputResolution::P2160 => "3840x2160 (4K UHD)".to_string(),
            OutputResolution::Custom { width, height } => {
                let (w, h) = Self::clamp_even(width, height);
                format!("Своё ({w}x{h})")
            }
        }
    }

    pub fn resolve(self, native_w: u32, native_h: u32) -> (u32, u32) {
        match self {
            OutputResolution::Native => Self::clamp_even(native_w, native_h),
            OutputResolution::P720 => (1280, 720),
            OutputResolution::P1080 => (1920, 1080),
            OutputResolution::P1440 => (2560, 1440),
            OutputResolution::P2160 => (3840, 2160),
            OutputResolution::Custom { width, height } => Self::clamp_even(width, height),
        }
    }
}

/// GPU aspect-ratio scaling mode when input capture aspect ratio differs from `output_resolution`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ScaleMode {
    /// Fill the entire output frame (ideal for 4:3 stretched CS2 / Rust).
    #[default]
    Stretch,
    /// Preserve source aspect ratio with centered black bars (letterbox / pillarbox).
    Fit,
}

impl ScaleMode {
    pub fn label(self) -> &'static str {
        match self {
            ScaleMode::Stretch => "Растянуть",
            ScaleMode::Fit => "С полосами",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RateControlMode {
    #[default]
    Quality,
    Vbr,
    Cbr,
}

impl RateControlMode {
    pub fn label(self) -> &'static str {
        match self {
            RateControlMode::Quality => "Quality (CQP — оптим. вес)",
            RateControlMode::Vbr => "VBR (переменный)",
            RateControlMode::Cbr => "CBR (постоянный)",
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PreviewZeroCopyMode {
    /// Use zero-copy WGL interop when fast, and automatically fall back to the 3-slot CPU
    /// `staging_ring` if the driver stalls (e.g. slow WDDM sync on some NVIDIA configurations).
    #[default]
    Auto,
    /// Force zero-copy WGL_NV_DX_interop2 (still falls back if extension is unavailable).
    Enabled,
    /// Always use the 3-slot CPU `staging_ring` for built-in clip preview.
    Disabled,
}

impl PreviewZeroCopyMode {
    pub fn label(self) -> &'static str {
        match self {
            PreviewZeroCopyMode::Auto => "Авто",
            PreviewZeroCopyMode::Enabled => "Вкл",
            PreviewZeroCopyMode::Disabled => "Выкл",
        }
    }
}

impl Serialize for PreviewZeroCopyMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            PreviewZeroCopyMode::Auto => serializer.serialize_str("auto"),
            PreviewZeroCopyMode::Enabled => serializer.serialize_str("true"),
            PreviewZeroCopyMode::Disabled => serializer.serialize_str("false"),
        }
    }
}

impl<'de> Deserialize<'de> for PreviewZeroCopyMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = PreviewZeroCopyMode;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("one of \"auto\", \"true\", \"false\", true, or false")
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<Self::Value, E> {
                Ok(if v {
                    PreviewZeroCopyMode::Enabled
                } else {
                    PreviewZeroCopyMode::Disabled
                })
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                match v.trim().to_ascii_lowercase().as_str() {
                    "auto" => Ok(PreviewZeroCopyMode::Auto),
                    "true" | "enabled" | "on" | "1" => Ok(PreviewZeroCopyMode::Enabled),
                    "false" | "disabled" | "off" | "0" => Ok(PreviewZeroCopyMode::Disabled),
                    _ => Ok(PreviewZeroCopyMode::Auto),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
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

/// UI localization preference persisted in `config.toml`.
/// `Auto` detects the Windows UI language via `GetUserDefaultUILanguage()` with English fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppLanguage {
    #[default]
    Auto,
    Ru,
    En,
    Uk,
    Pl,
}

/// Current schema version for `config.toml` one-time migrations.
/// - `0`: legacy configs before v0.5.2 (where `overlay_indicator_enabled` defaulted to `true`)
/// - `1`: v0.5.2+ (always-on corner REC indicator migrated off once to protect fullscreen DWM FPS)
pub const CURRENT_CONFIG_VERSION: u32 = 1;

fn legacy_config_version() -> u32 {
    0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Schema version used for one-time config migrations (missing in old configs -> 0).
    #[serde(default = "legacy_config_version")]
    pub config_version: u32,
    /// UI language (`auto` detects Windows UI language with English fallback).
    pub language: AppLanguage,
    pub buffer_secs: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub codec: CodecChoice,
    /// Capture source (entire primary monitor or specific application window via WGC).
    pub capture_source: CaptureSource,
    /// Full output resolution (`Native`, `720p`, `1080p`, `1440p`, `2160p`, `Custom`).
    pub output_resolution: OutputResolution,
    /// GPU aspect-ratio scaling mode (`Stretch` vs `Fit` with black bars).
    pub scale_mode: ScaleMode,
    /// Pro video settings
    pub capture_backend: CaptureBackendChoice,
    /// Include the mouse cursor in WGC screen/window captures (default `true`).
    pub capture_cursor: bool,
    /// Built-in clip preview zero-copy WGL interop mode (`auto` / `true` / `false`).
    pub preview_zero_copy: PreviewZeroCopyMode,
    /// Legacy field migrated automatically into `output_resolution` on load.
    pub resolution_preset: ResolutionPreset,
    pub rate_control: RateControlMode,
    /// Visual quality target QP (`16..=35`, default `25`): lower = higher quality/size,
    /// `25` = balanced recommended, `29` = Discord-friendly compact.
    pub quality_qp: u32,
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
    /// Optional global hotkey to toggle microphone mute (empty string = disabled).
    pub mic_mute_hotkey: String,
    pub output_dir: PathBuf,
    pub sort_by_game_folder: bool,
    pub max_folder_gb: u32,
    pub play_sound_on_save: bool,
    pub save_sound_preset: SaveSoundPreset,
    pub save_sound_volume: f32,
    pub save_sound_custom_path: Option<PathBuf>,
    pub autostart: bool,
    /// When `true` (default), silently checks GitHub Releases on startup for newer versions.
    pub auto_check_updates: bool,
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
            config_version: CURRENT_CONFIG_VERSION,
            language: AppLanguage::Auto,
            buffer_secs: 30,
            fps: 60,
            bitrate_mbps: 18,
            codec: CodecChoice::Auto,
            capture_source: CaptureSource::Monitor,
            output_resolution: OutputResolution::Native,
            scale_mode: ScaleMode::Stretch,
            capture_backend: CaptureBackendChoice::Dxgi,
            capture_cursor: true,
            preview_zero_copy: PreviewZeroCopyMode::Auto,
            resolution_preset: ResolutionPreset::Native,
            rate_control: RateControlMode::Quality,
            quality_qp: 23,
            gop_secs: 2,
            color_range: ColorRangeMode::Full,
            latency_mode: EncoderLatencyMode::LowLatency,
            audio_mode: AudioModeConfig::SystemLoopback,
            output_device_id: None,
            system_volume: 1.0,
            audio_offset_ms: 0,
            audio_bitrate_kbps: 192,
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
            mic_mute_hotkey: String::new(),
            output_dir: PathBuf::from("replays"),
            sort_by_game_folder: false,
            max_folder_gb: 0,
            play_sound_on_save: true,
            save_sound_preset: SaveSoundPreset::Chime,
            save_sound_volume: 0.5,
            save_sound_custom_path: None,
            autostart: false,
            auto_check_updates: true,
            minimize_to_tray_on_close: true,
            overlay_toasts_enabled: true,
            // Off by default: a permanent WS_EX_TOPMOST | WS_EX_LAYERED indicator over fullscreen
            // games forces Windows DWM compositing instead of Direct Flip / Independent Flip (MPO),
            // which can cut FPS in competitive titles like CS2.
            overlay_indicator_enabled: false,
            overlay_corner: OverlayCorner::TopRight,
            overlay_hotkey: "Alt+F8".to_string(),
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let beside_exe = dir.join("config.toml");
            if beside_exe.exists() {
                return beside_exe;
            }
            if !is_protected_system_dir(dir) {
                return beside_exe;
            }
        }

        Self::appdata_config_path()
    }

    fn appdata_config_path() -> PathBuf {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata)
                .join("rust-replay")
                .join("config.toml");
        }
        PathBuf::from("config.toml")
    }

    pub fn load_or_default() -> (Self, PathBuf) {
        let primary = Self::config_path();
        if primary.exists() {
            return Self::load_or_default_at(primary);
        }

        // If `config.toml` does not exist beside the exe yet, verify that location is writable;
        // if read-only (e.g. locked folder or non-standard Program Files), fall back cleanly to %APPDATA%.
        let cfg = Self::default();
        if cfg.save_to(&primary).is_ok() {
            return (cfg, primary);
        }

        let fallback = Self::appdata_config_path();
        if fallback != primary {
            warn!(
                primary = %primary.display(),
                fallback = %fallback.display(),
                "Exe directory is read-only; storing config.toml in AppData"
            );
            return Self::load_or_default_at(fallback);
        }

        (cfg, primary)
    }

    pub fn load_or_default_at(path: PathBuf) -> (Self, PathBuf) {
        if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(text) => match toml::from_str::<Self>(&text) {
                    Ok(mut cfg) => {
                        let migrated = cfg.apply_migrations();
                        cfg.sanitize();
                        if migrated {
                            if let Err(err) = cfg.save_to(&path) {
                                warn!(
                                    path = %path.display(),
                                    error = %err,
                                    "Could not persist migrated config.toml"
                                );
                            }
                        }
                        info!(
                            path = %path.display(),
                            config_version = cfg.config_version,
                            migrated,
                            "Loaded configuration from config.toml"
                        );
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
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create config directory {}", parent.display())
            })?;
        }
        let serialized =
            toml::to_string_pretty(self).context("Failed to serialize AppConfig to TOML")?;
        std::fs::write(path, serialized)
            .with_context(|| format!("Failed to write config file {}", path.display()))?;
        info!(path = %path.display(), "Saved configuration to config.toml");
        Ok(())
    }

    /// Runs one-time migrations for older `config.toml` files without overwriting future manual
    /// user choices. Returns `true` if any field or `config_version` was updated.
    pub fn apply_migrations(&mut self) -> bool {
        if self.config_version >= CURRENT_CONFIG_VERSION {
            return false;
        }
        if self.config_version < 1 && self.overlay_indicator_enabled {
            info!(
                old_version = self.config_version,
                new_version = CURRENT_CONFIG_VERSION,
                "Migrating legacy config.toml: disabling always-on overlay REC indicator to preserve DWM Direct Flip FPS in fullscreen games"
            );
            self.overlay_indicator_enabled = false;
        }
        self.config_version = CURRENT_CONFIG_VERSION;
        true
    }

    pub fn sanitize(&mut self) {
        // Migrate legacy `resolution_preset` into `output_resolution` transparently for old configs.
        if self.output_resolution == OutputResolution::Native
            && self.resolution_preset != ResolutionPreset::Native
        {
            self.output_resolution = match self.resolution_preset {
                ResolutionPreset::Native => OutputResolution::Native,
                ResolutionPreset::P1080 => OutputResolution::P1080,
                ResolutionPreset::P720 => OutputResolution::P720,
            };
            self.resolution_preset = ResolutionPreset::Native;
        }
        self.output_resolution = self.output_resolution.sanitized();

        self.buffer_secs = self.buffer_secs.clamp(5, 1200);
        if !matches!(self.fps, 30 | 60 | 90 | 120) {
            self.fps = 60;
        }
        self.bitrate_mbps = self.bitrate_mbps.clamp(4, 50);
        self.quality_qp = self.quality_qp.clamp(16, 35);
        if !matches!(self.gop_secs, 1..=3) {
            self.gop_secs = 2;
        }
        if !matches!(self.audio_bitrate_kbps, 128 | 192 | 256 | 320) {
            self.audio_bitrate_kbps = 192;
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
        self.mic_mute_hotkey = self.mic_mute_hotkey.trim().to_string();
        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = PathBuf::from("replays");
        }
    }

    pub fn resolved_output_dir(&self) -> PathBuf {
        if self.output_dir.is_absolute() {
            return self.output_dir.clone();
        }
        // Prefer the folder beside `rust-replay.exe` when not installed in a protected OS folder
        // (avoids `C:\Windows\System32\replays` when launched via Windows Autostart!).
        if let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
            && !is_protected_system_dir(exe_dir)
        {
            return exe_dir.join(&self.output_dir);
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            return PathBuf::from(profile)
                .join("Videos")
                .join("rust-replay");
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("rust-replay").join(&self.output_dir);
        }
        if let Ok(cwd) = std::env::current_dir()
            && !is_protected_system_dir(&cwd)
        {
            return cwd.join(&self.output_dir);
        }
        self.output_dir.clone()
    }

    /// Estimates typical replay file size and RAM footprint in megabytes for the current video + audio settings.
    pub fn estimated_size_mb(&self) -> f64 {
        let codec_efficiency = match self.codec {
            CodecChoice::Av1 => 0.68,
            CodecChoice::Auto => 0.72,
            CodecChoice::Hevc => 0.82,
            CodecChoice::H264 => 1.0,
        };
        let mut video_bps = self.bitrate_mbps as f64 * 1_000_000.0;
        match self.rate_control {
            RateControlMode::Quality => {
                // Quality-based VBR (CQP) drops bitrate sharply in static/moderate scenes while
                // keeping full sharpness in motion; lower QP scales closer to bitrate ceiling.
                let qp_scale = ((38.0 - self.quality_qp.clamp(16, 35) as f64) / 20.0).clamp(0.32, 1.0);
                video_bps *= codec_efficiency * (0.48 + 0.34 * qp_scale);
            }
            RateControlMode::Vbr => {
                video_bps *= codec_efficiency * 0.80;
            }
            RateControlMode::Cbr => {}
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

fn is_protected_system_dir(dir: &Path) -> bool {
    let lower = dir.to_string_lossy().to_ascii_lowercase();
    lower.contains(r"\program files")
        || lower.contains(r"\windows\system32")
        || lower.contains(r"\windows\syswow64")
        || lower.ends_with(r"\windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_start_creates_config_and_handles_cyrillic_spaces_paths() {
        let base = std::env::temp_dir().join(format!(
            "rust_replay_audit_{}_Тест Пробелы",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);

        let cfg_path = base.join("Конфиг Папка").join("config.toml");
        let (mut cfg, saved_path) = AppConfig::load_or_default_at(cfg_path.clone());
        assert_eq!(saved_path, cfg_path);
        assert!(cfg_path.exists(), "Clean start must create config.toml");

        let clips_dir = base.join("Мои откаты CS2");
        cfg.output_dir = clips_dir.clone();
        cfg.save_to(&cfg_path).expect("save_to must succeed");
        std::fs::create_dir_all(cfg.resolved_output_dir())
            .expect("resolved_output_dir must be creatable");
        assert!(clips_dir.exists());

        let (reloaded, _) = AppConfig::load_or_default_at(cfg_path);
        assert_eq!(reloaded.output_dir, clips_dir);
        assert_eq!(reloaded.codec, CodecChoice::Auto);
        assert_eq!(reloaded.output_resolution, OutputResolution::Native);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn protected_system_dirs_are_detected() {
        assert!(is_protected_system_dir(Path::new(r"C:\Windows\System32")));
        assert!(is_protected_system_dir(Path::new(
            r"C:\Program Files\rust-replay"
        )));
        assert!(is_protected_system_dir(Path::new(
            r"C:\Program Files (x86)\rust-replay"
        )));
        assert!(!is_protected_system_dir(Path::new(
            r"D:\Игры и программы\rust-replay"
        )));
    }

    #[test]
    fn preview_zero_copy_toml_roundtrip_and_bool_compat() {
        let cfg_default: AppConfig = toml::from_str("").expect("empty config should use defaults");
        assert_eq!(cfg_default.preview_zero_copy, PreviewZeroCopyMode::Auto);

        let cfg_auto: AppConfig =
            toml::from_str(r#"preview_zero_copy = "auto""#).expect("auto string");
        assert_eq!(cfg_auto.preview_zero_copy, PreviewZeroCopyMode::Auto);

        let cfg_str_true: AppConfig =
            toml::from_str(r#"preview_zero_copy = "true""#).expect("true string");
        assert_eq!(cfg_str_true.preview_zero_copy, PreviewZeroCopyMode::Enabled);

        let cfg_str_false: AppConfig =
            toml::from_str(r#"preview_zero_copy = "false""#).expect("false string");
        assert_eq!(
            cfg_str_false.preview_zero_copy,
            PreviewZeroCopyMode::Disabled
        );

        let cfg_bool_true: AppConfig =
            toml::from_str("preview_zero_copy = true").expect("bool true");
        assert_eq!(
            cfg_bool_true.preview_zero_copy,
            PreviewZeroCopyMode::Enabled
        );

        let cfg_bool_false: AppConfig =
            toml::from_str("preview_zero_copy = false").expect("bool false");
        assert_eq!(
            cfg_bool_false.preview_zero_copy,
            PreviewZeroCopyMode::Disabled
        );
    }

    #[test]
    fn legacy_config_migration_disables_indicator_once_and_preserves_manual_reenable() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("rust-replay-mig-{unique}"));
        let cfg_path = base.join("config.toml");
        std::fs::create_dir_all(&base).expect("create temp dir");

        // Legacy v0.5.0/v0.5.1 config without `config_version` and with indicator enabled.
        std::fs::write(&cfg_path, "overlay_indicator_enabled = true\n")
            .expect("write legacy config");

        let (mut migrated, _) = AppConfig::load_or_default_at(cfg_path.clone());
        assert_eq!(migrated.config_version, CURRENT_CONFIG_VERSION);
        assert!(
            !migrated.overlay_indicator_enabled,
            "legacy config must disable always-on REC indicator once"
        );

        // User manually turns the indicator back on after migration: must stay enabled on reload.
        migrated.overlay_indicator_enabled = true;
        migrated.save_to(&cfg_path).expect("save re-enabled config");

        let (reloaded, _) = AppConfig::load_or_default_at(cfg_path);
        assert_eq!(reloaded.config_version, CURRENT_CONFIG_VERSION);
        assert!(
            reloaded.overlay_indicator_enabled,
            "manual re-enable after migration must be preserved"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn language_toml_roundtrip_and_auto_default() {
        let default_cfg: AppConfig = toml::from_str("").expect("empty config");
        assert_eq!(default_cfg.language, AppLanguage::Auto);

        for (raw, expected) in [
            ("auto", AppLanguage::Auto),
            ("ru", AppLanguage::Ru),
            ("en", AppLanguage::En),
            ("uk", AppLanguage::Uk),
            ("pl", AppLanguage::Pl),
        ] {
            let parsed: AppConfig =
                toml::from_str(&format!("language = \"{raw}\"\n")).expect("parse language");
            assert_eq!(parsed.language, expected);
        }
    }
}
