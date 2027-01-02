use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Event, FontData, FontDefinitions, FontFamily,
    FontId, Frame, Key, Layout, Margin, Pos2, Rect, RichText, Sense, Shape, Stroke, StrokeKind,
    Vec2, ViewportBuilder, ViewportCommand,
};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tracing::{debug, error, info, warn};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, GetSystemMetrics, MSG, PostThreadMessageW, SM_CXSCREEN,
    SM_CYSCREEN, TranslateMessage, WM_QUIT,
};

use replay_capture::{
    AudioDeviceInfo, AudioSessionAppInfo, WindowInfo, default_device_is_hands_free,
    enumerate_audio_session_apps, enumerate_microphones, enumerate_output_devices,
    enumerate_windows,
};
use replay_core::{
    AppConfig, AppLanguage, AudioModeConfig, CaptureBackendChoice, CaptureSource, ClipNotesStore,
    CodecChoice, ColorRangeMode, EncoderLatencyMode, OutputResolution, OverlayCorner,
    PreviewZeroCopyMode, RateControlMode, ReplayProfile, SaveSoundPreset, SavedReplayInfo,
    ScaleMode, profile_names_eq, validate_clip_rename,
};
use replay_media::{
    AudioMixSettings, AvailableHwCodecs, ClipOpResult, CompressBackend, CompressMode,
    CompressRequest, Mp4ClipMeta, PreviewFramePayload, ThumbnailService, TrimRequest,
    VideoPreviewPlayer, codec_fallback_notice, collect_mp4_files, compress_clip,
    compute_compress_plan, detect_ffmpeg_svtav1_path, extract_clip_waveform, peek_mp4_metadata,
    probe_available_hw_codecs, save_clip_frame_png, trim_clip_lossless, unique_sibling_path,
};

use crate::engine::{ReplayEngine, SaveSoundSettings};
use crate::i18n::{
    Language, app_language_option_label, capture_backend_label, color_range_label, corner_label,
    format_bytes_human_lang, format_duration_short_lang, latency_mode_label,
    preview_zero_copy_label, resolution_label, resolve_language, scale_mode_label,
    sound_preset_label, tr,
};
use crate::overlay::{OverlayAction, OverlayManager, ToastKind};
use crate::platform::{
    apply_autostart, copy_file_to_clipboard, delete_file_to_recycle_bin, get_disk_space_bytes,
    open_url_in_browser, parse_hotkey, play_save_sound, trim_process_working_set,
};
use crate::updater::{
    AvailableUpdate, DownloadProgress, UpdateCheckOutcome, apply_staged_update_and_relaunch,
    check_latest_release, download_update_binary,
};
use crate::wgl_interop::WglDxInteropPresenter;
use crate::ui_widgets::{
    ACCENT_AMBER, ACCENT_BRAND, ACCENT_BRAND_SOFT, ACCENT_GREEN, ACCENT_RED, BG_BASE, BG_CARD,
    BG_ELEVATED, BG_RAIL, BG_SUBBAR, BG_TOPBAR, BORDER_HOVER, BORDER_SUBTLE, BORDER_TOPBAR,
    MiniIcon, NavTab, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, card, card_section_title,
    draw_folder_icon, draw_game_pill, draw_mini_icon, draw_search_icon, draw_vu_meter,
    format_bytes_human, format_clip_duration, format_clip_duration_tenths, format_mm_ss, game_accent_color, hotkey_keycap_bind_button, mini_icon_button, mini_toggle,
    mode_card, page_header, preset_chip, rail_nav_button, render_empty_library_steps, segment_pill,
    segmented_container, semibold_family, setting_divider, setting_row, toggle_switch,
    topbar_hotkey_action,
};

const HOTKEY_DEBOUNCE: Duration = Duration::from_millis(450);
const SAVE_HOTKEY_DEBOUNCE: Duration = Duration::from_secs(1);
const WINDOW_W: f32 = 1100.0;
const WINDOW_H: f32 = 690.0;
const RAIL_W: f32 = 48.0;
const TOPBAR_H: f32 = 42.0;
const LIBRARY_SUBBAR_W: f32 = 180.0;
const MAX_LIBRARY_CLIPS: usize = 200;
const MAX_CACHED_THUMB_TEXTURES: usize = 64;

// ── Embedded Brand Assets & Inter Typography (zero external files needed) ────────────────
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icon_256.png");
const INTER_REGULAR_TTF: &[u8] = include_bytes!("../../../assets/fonts/Inter-Regular.ttf");
const INTER_SEMIBOLD_TTF: &[u8] = include_bytes!("../../../assets/fonts/Inter-SemiBold.ttf");

/// Persistent on-disk MP4 metadata cache (`%LOCALAPPDATA%\rust-replay\clip_meta_cache.json`)
/// keyed by `(path, size, mtime_secs)` so cold restarts skip re-opening/parsing MP4 `moov` atoms
/// for unchanged clips. Written atomically ONLY when entries are added, updated, or pruned.
struct ClipMetaCache {
    path: PathBuf,
    entries: HashMap<(PathBuf, u64, u64), Option<Mp4ClipMeta>>,
}

impl ClipMetaCache {
    fn default_path() -> PathBuf {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local_app_data)
                .join("rust-replay")
                .join("clip_meta_cache.json");
        }
        PathBuf::from("clip_meta_cache.json")
    }

    fn load_default() -> Self {
        Self::load_from(Self::default_path())
    }

    fn load_from(path: PathBuf) -> Self {
        let mut cache = Self {
            path,
            entries: HashMap::new(),
        };
        if let Ok(raw) = std::fs::read_to_string(&cache.path) {
            match parse_clip_meta_cache_json(&raw) {
                Ok(entries) => {
                    cache.entries = entries;
                }
                Err(err) => {
                    debug!(
                        path = %cache.path.display(),
                        error = %err,
                        "Could not parse clip_meta_cache.json; rebuilding metadata cache lazily"
                    );
                }
            }
        }
        cache
    }

    fn retain<F>(&mut self, f: F)
    where
        F: FnMut(&(PathBuf, u64, u64), &mut Option<Mp4ClipMeta>) -> bool,
    {
        self.entries.retain(f);
    }

    fn save(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let json = serialize_clip_meta_cache_json(&self.entries);
        let tmp_path = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp_path, json.as_bytes()).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
            return;
        }
        if std::fs::rename(&tmp_path, &self.path).is_err() {
            let _ = std::fs::remove_file(&self.path);
            if std::fs::rename(&tmp_path, &self.path).is_err() {
                let _ = std::fs::remove_file(&tmp_path);
            }
        }
    }
}

#[inline]
fn system_time_to_unix_secs(ts: SystemTime) -> u64 {
    ts.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn serialize_clip_meta_cache_json(
    entries: &HashMap<(PathBuf, u64, u64), Option<Mp4ClipMeta>>,
) -> String {
    let mut out = String::with_capacity(entries.len() * 128 + 16);
    out.push_str("[\n");
    let mut rows: Vec<_> = entries.iter().collect();
    rows.sort_by(|((p1, s1, m1), _), ((p2, s2, m2), _)| {
        p1.cmp(p2).then_with(|| s1.cmp(s2)).then_with(|| m1.cmp(m2))
    });
    for (idx, ((path, size, mtime), meta_opt)) in rows.into_iter().enumerate() {
        if idx > 0 {
            out.push_str(",\n");
        }
        let path_json = json_escape_str(&path.to_string_lossy());
        match meta_opt {
            Some(m) => {
                let dur = if m.duration_secs.is_finite() {
                    m.duration_secs.max(0.0)
                } else {
                    0.0
                };
                let codec_json = json_escape_str(&m.codec);
                use std::fmt::Write as _;
                let _ = write!(
                    out,
                    "  {{\"p\":{path_json},\"s\":{size},\"m\":{mtime},\"ok\":1,\"w\":{},\"h\":{},\"f\":{},\"c\":{codec_json},\"d\":{dur:.4},\"a\":{}}}",
                    m.width, m.height, m.fps, m.audio_track_count
                );
            }
            None => {
                use std::fmt::Write as _;
                let _ = write!(
                    out,
                    "  {{\"p\":{path_json},\"s\":{size},\"m\":{mtime},\"ok\":0}}"
                );
            }
        }
    }
    out.push_str("\n]\n");
    out
}

fn parse_clip_meta_cache_json(
    raw: &str,
) -> Result<HashMap<(PathBuf, u64, u64), Option<Mp4ClipMeta>>, &'static str> {
    struct Cursor<'a> {
        bytes: &'a [u8],
        pos: usize,
    }
    impl<'a> Cursor<'a> {
        fn skip_ws(&mut self) {
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
        }
        fn peek(&mut self) -> Option<u8> {
            self.skip_ws();
            self.bytes.get(self.pos).copied()
        }
        fn expect_byte(&mut self, b: u8) -> Result<(), &'static str> {
            self.skip_ws();
            if self.bytes.get(self.pos) == Some(&b) {
                self.pos += 1;
                Ok(())
            } else {
                Err("unexpected token")
            }
        }
        fn parse_string(&mut self) -> Result<String, &'static str> {
            self.expect_byte(b'"')?;
            let mut out = String::new();
            let s = std::str::from_utf8(&self.bytes[self.pos..]).map_err(|_| "invalid utf8")?;
            let mut chars = s.char_indices();
            while let Some((off, ch)) = chars.next() {
                match ch {
                    '"' => {
                        self.pos += off + 1;
                        return Ok(out);
                    }
                    '\\' => {
                        let (_, esc) = chars.next().ok_or("eof in escape")?;
                        match esc {
                            '"' => out.push('"'),
                            '\\' => out.push('\\'),
                            '/' => out.push('/'),
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            'u' => {
                                let mut hex = String::with_capacity(4);
                                for _ in 0..4 {
                                    let (_, hc) = chars.next().ok_or("eof in unicode escape")?;
                                    hex.push(hc);
                                }
                                let code = u32::from_str_radix(&hex, 16)
                                    .map_err(|_| "bad unicode escape")?;
                                out.push(char::from_u32(code).ok_or("invalid codepoint")?);
                            }
                            _ => return Err("unknown escape"),
                        }
                    }
                    c => out.push(c),
                }
            }
            Err("unterminated string")
        }
        fn parse_number_str(&mut self) -> Result<&'a str, &'static str> {
            self.skip_ws();
            let start = self.pos;
            while self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.pos == start {
                return Err("expected number");
            }
            std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "bad number")
        }
    }

    let mut cur = Cursor {
        bytes: raw.as_bytes(),
        pos: 0,
    };
    cur.expect_byte(b'[')?;
    let mut out = HashMap::new();
    if cur.peek() == Some(b']') {
        return Ok(out);
    }

    loop {
        cur.expect_byte(b'{')?;
        let mut p: Option<String> = None;
        let mut s: Option<u64> = None;
        let mut m: Option<u64> = None;
        let mut ok: Option<u32> = None;
        let mut w: u32 = 0;
        let mut h: u32 = 0;
        let mut f: u32 = 0;
        let mut c = String::new();
        let mut d: f64 = 0.0;
        let mut a: u8 = 0;

        if cur.peek() != Some(b'}') {
            loop {
                let key = cur.parse_string()?;
                cur.expect_byte(b':')?;
                match key.as_str() {
                    "p" => p = Some(cur.parse_string()?),
                    "c" => c = cur.parse_string()?,
                    "s" => s = Some(cur.parse_number_str()?.parse::<u64>().map_err(|_| "bad s")?),
                    "m" => m = Some(cur.parse_number_str()?.parse::<u64>().map_err(|_| "bad m")?),
                    "ok" => ok = Some(cur.parse_number_str()?.parse::<u32>().map_err(|_| "bad ok")?),
                    "w" => w = cur.parse_number_str()?.parse::<u32>().map_err(|_| "bad w")?,
                    "h" => h = cur.parse_number_str()?.parse::<u32>().map_err(|_| "bad h")?,
                    "f" => f = cur.parse_number_str()?.parse::<u32>().map_err(|_| "bad f")?,
                    "d" => d = cur.parse_number_str()?.parse::<f64>().map_err(|_| "bad d")?,
                    "a" => a = cur.parse_number_str()?.parse::<u8>().map_err(|_| "bad a")?,
                    _ => return Err("unknown key"),
                }
                match cur.peek() {
                    Some(b',') => cur.pos += 1,
                    Some(b'}') => break,
                    _ => return Err("expected , or }"),
                }
            }
        }
        cur.expect_byte(b'}')?;

        let (Some(path_s), Some(size), Some(mtime), Some(ok_v)) = (p, s, m, ok) else {
            return Err("missing required fields");
        };
        let meta = if ok_v != 0 && d.is_finite() {
            Some(Mp4ClipMeta {
                width: w,
                height: h,
                fps: f,
                codec: c,
                duration_secs: d.max(0.0),
                audio_track_count: a,
            })
        } else {
            None
        };
        if out.len() < 1024 {
            out.insert((PathBuf::from(path_s), size, mtime), meta);
        }

        match cur.peek() {
            Some(b',') => cur.pos += 1,
            Some(b']') => break,
            _ => return Err("expected , or ]"),
        }
    }
    Ok(out)
}

fn load_embedded_brand_icons() -> (egui::IconData, Vec<u8>, u32, u32, egui::ColorImage) {
    let decoded = image::load_from_memory(APP_ICON_PNG)
        .expect("Embedded assets/icon_256.png must decode cleanly");
    let rgba_256 = decoded.to_rgba8();
    let (w256, h256) = rgba_256.dimensions();
    let raw_256 = rgba_256.as_raw().clone();

    let window_icon = egui::IconData {
        rgba: raw_256.clone(),
        width: w256,
        height: h256,
    };

    let tray_img =
        image::imageops::resize(&rgba_256, 32, 32, image::imageops::FilterType::Lanczos3);
    let tray_rgba = tray_img.into_raw();

    let ui_img =
        image::imageops::resize(&rgba_256, 64, 64, image::imageops::FilterType::Lanczos3);
    let color_image = egui::ColorImage::from_rgba_unmultiplied([64, 64], ui_img.as_raw());

    (window_icon, tray_rgba, 32, 32, color_image)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingTarget {
    SaveReplay,
    DirectRecord,
    OverlayPanel,
    MicMute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DurationUnit {
    Seconds,
    Minutes,
}

#[derive(Debug, Clone)]
struct LibraryClip {
    path: PathBuf,
    filename: String,
    game_name: String,
    timestamp_label: String,
    size_bytes: u64,
    modified: SystemTime,
    duration_secs: f64,
    meta_summary: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrimHandle {
    In,
    Out,
}

struct UiPreviewTelemetry {
    last_paint: Option<Instant>,
    last_log: Instant,
    paint_intervals_ms: Vec<f32>,
    color_image_ms: Vec<f32>,
    tex_set_ms: Vec<f32>,
    uploaded_frames: u64,
}

impl UiPreviewTelemetry {
    fn new() -> Self {
        Self {
            last_paint: None,
            last_log: Instant::now(),
            paint_intervals_ms: Vec::with_capacity(256),
            color_image_ms: Vec::with_capacity(256),
            tex_set_ms: Vec::with_capacity(256),
            uploaded_frames: 0,
        }
    }

    fn summarize(samples: &[f32]) -> (f64, f64, f64) {
        if samples.is_empty() {
            return (0.0, 0.0, 0.0);
        }
        let mut s = samples.to_vec();
        s.sort_by(|a, b| a.total_cmp(b));
        let avg = s.iter().map(|&v| v as f64).sum::<f64>() / s.len() as f64;
        let p95 = s[((s.len() as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(s.len() - 1)] as f64;
        let max = *s.last().unwrap_or(&0.0) as f64;
        (avg, p95, max)
    }
}

/// Rolling health monitor for `WGL_NV_DX_interop2` zero-copy preview.
/// Tracks active-playback cadence and `glBlitFramebuffer` / `wglDXLockObjectsNV` latency ONLY
/// while playing steadily (`playing && !finished && speed >= 0.5 && !seeking/dragging`), so
/// pauses or manual seeks never trigger a false fallback to CPU `staging_ring`.
struct InteropHealthWindow {
    window_start: Option<Instant>,
    last_transport_change: Instant,
    was_playing: bool,
    uploaded: u64,
    tex_set_ms_sum: f64,
    tex_set_samples: u64,
    max_paint_ms: f32,
    slow_blit_windows: u32,
}

impl InteropHealthWindow {
    fn new() -> Self {
        Self {
            window_start: None,
            last_transport_change: Instant::now(),
            was_playing: false,
            uploaded: 0,
            tex_set_ms_sum: 0.0,
            tex_set_samples: 0,
            max_paint_ms: 0.0,
            slow_blit_windows: 0,
        }
    }

    fn note_transport_change(&mut self) {
        self.last_transport_change = Instant::now();
        self.reset_window();
    }

    fn reset_window(&mut self) {
        self.window_start = None;
        self.uploaded = 0;
        self.tex_set_ms_sum = 0.0;
        self.tex_set_samples = 0;
        self.max_paint_ms = 0.0;
        self.slow_blit_windows = 0;
    }

    /// Returns `Some(reason)` when sustained slow/stalled WGL interop is detected during steady
    /// active playback, signaling an automatic seamless fallback to 3-slot CPU `staging_ring`.
    fn evaluate_and_maybe_reset(&mut self) -> Option<String> {
        let ws = self.window_start?;
        let elapsed = ws.elapsed();
        if elapsed < Duration::from_millis(1500) {
            return None;
        }
        let secs = elapsed.as_secs_f64();
        let fps = self.uploaded as f64 / secs.max(0.01);
        let avg_tex_ms = if self.tex_set_samples > 0 {
            self.tex_set_ms_sum / self.tex_set_samples as f64
        } else {
            0.0
        };
        let max_paint = self.max_paint_ms;
        let uploaded = self.uploaded;
        let tex_samples = self.tex_set_samples;

        // Reset counters for the next window while keeping `slow_blit_windows` hysteresis.
        self.window_start = Some(Instant::now());
        self.uploaded = 0;
        self.tex_set_ms_sum = 0.0;
        self.tex_set_samples = 0;
        self.max_paint_ms = 0.0;

        if uploaded < 15 && fps < 10.0 {
            return Some(format!(
                "stalled WGL cadence ({uploaded} frames in {secs:.2}s = {fps:.1} FPS, max_paint_ms={max_paint:.1}, avg_tex_ms={avg_tex_ms:.2})"
            ));
        }
        if max_paint >= 250.0 && fps < 25.0 {
            return Some(format!(
                "UI freeze under WGL interop (max_paint_ms={max_paint:.1}, fps={fps:.1}, avg_tex_ms={avg_tex_ms:.2})"
            ));
        }
        if tex_samples >= 8 && avg_tex_ms >= 3.0 {
            self.slow_blit_windows += 1;
            if self.slow_blit_windows >= 2 || max_paint >= 180.0 {
                return Some(format!(
                    "sustained slow WGL blit (avg_tex_ms={avg_tex_ms:.2} over {tex_samples} frames, max_paint_ms={max_paint:.1}, fps={fps:.1})"
                ));
            }
        } else {
            self.slow_blit_windows = 0;
        }
        None
    }
}

struct ActivePreview {
    clip: LibraryClip,
    header_meta_line: String,
    player: VideoPreviewPlayer,
    texture: Option<egui::TextureHandle>,
    display_tex_info: Option<(egui::TextureId, Vec2)>,
    using_zero_copy: bool,
    interop_health: InteropHealthWindow,
    waveform: Arc<Mutex<Option<Vec<f32>>>>,
    waveform_cancel: Arc<AtomicBool>,
    saving_frame: bool,
    trim_enabled: bool,
    trim_in: f64,
    trim_out: f64,
    confirm_replace_original: bool,
    active_trim_drag: Option<TrimHandle>,
    scrubbing_timeline: bool,
    scrub_pos: f64,
    last_scrub_seek_at: Option<Instant>,
    telemetry: UiPreviewTelemetry,
}

impl ActivePreview {
    fn seek(&mut self, secs: f64) {
        self.scrubbing_timeline = false;
        self.last_scrub_seek_at = None;
        self.scrub_pos = secs;
        self.interop_health.note_transport_change();
        self.player.seek(secs);
    }

    fn begin_scrub(&mut self, secs: f64) {
        self.scrubbing_timeline = true;
        self.scrub_pos = secs;
        self.last_scrub_seek_at = Some(Instant::now());
        self.interop_health.note_transport_change();
        self.player.begin_scrub(secs);
    }

    fn scrub_to_debounced(&mut self, secs: f64) {
        self.scrub_pos = secs;
        if !self.scrubbing_timeline {
            self.begin_scrub(secs);
            return;
        }
        let due = self
            .last_scrub_seek_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(50));
        if due {
            self.last_scrub_seek_at = Some(Instant::now());
            self.player.scrub_to(secs);
        } else {
            self.player.set_scrub_preview_pos(secs);
        }
    }

    fn end_scrub(&mut self, secs: f64) {
        self.scrubbing_timeline = false;
        self.last_scrub_seek_at = None;
        self.scrub_pos = secs;
        self.interop_health.note_transport_change();
        self.player.end_scrub(secs);
    }

    fn toggle_play(&mut self) {
        self.interop_health.note_transport_change();
        self.player.toggle_play();
    }

    fn set_speed(&mut self, speed: f32) {
        self.interop_health.note_transport_change();
        self.player.set_speed(speed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipJobKind {
    Trim,
    Compress,
}

/// EMA-smoothed ETA and realtime-speed (`x`) estimator for offline clip compression.
/// Skips the first `1.5 s` warm-up window (and `< 1.5%` progress) so MFT startup never causes
/// noisy jumps in the displayed remaining time.
struct CompressEtaTracker {
    started_at: Instant,
    media_duration_secs: f64,
    last_sample_at: Instant,
    last_frac: f64,
    ema_speed_x: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
struct CompressEtaSnapshot {
    eta_secs: f64,
    speed_x: f64,
}

impl CompressEtaTracker {
    fn new(media_duration_secs: f64, now: Instant) -> Self {
        let safe_dur = if media_duration_secs.is_finite() {
            media_duration_secs.clamp(0.5, 86_400.0)
        } else {
            1.0
        };
        Self {
            started_at: now,
            media_duration_secs: safe_dur,
            last_sample_at: now,
            last_frac: 0.0,
            ema_speed_x: None,
        }
    }

    fn update(&mut self, frac: f64, now: Instant) -> Option<CompressEtaSnapshot> {
        if !frac.is_finite() {
            return None;
        }
        let frac = frac.clamp(0.0, 1.0);
        let elapsed = now.duration_since(self.started_at).as_secs_f64();
        if !elapsed.is_finite() || elapsed < 1.5 || frac < 0.015 {
            if frac > self.last_frac {
                self.last_frac = frac;
                self.last_sample_at = now;
            }
            return None;
        }

        let dt = now.duration_since(self.last_sample_at).as_secs_f64();
        let df = frac - self.last_frac;
        if self.ema_speed_x.is_none() {
            let cum_speed = ((frac * self.media_duration_secs) / elapsed).clamp(0.05, 50.0);
            self.ema_speed_x = Some(cum_speed);
            self.last_frac = frac;
            self.last_sample_at = now;
        } else if dt >= 0.25 && df > 0.0005 {
            let inst_speed = ((df * self.media_duration_secs) / dt).clamp(0.05, 50.0);
            let prev = self.ema_speed_x.unwrap_or(inst_speed);
            self.ema_speed_x = Some((prev * 0.75 + inst_speed * 0.25).clamp(0.05, 50.0));
            self.last_frac = frac;
            self.last_sample_at = now;
        }

        let speed_x = self.ema_speed_x?;
        if !speed_x.is_finite() || speed_x <= 0.0 {
            return None;
        }
        let remaining_media = (1.0 - frac).max(0.0) * self.media_duration_secs;
        let eta_secs = (remaining_media / speed_x).max(0.0);
        if !eta_secs.is_finite() {
            return None;
        }
        Some(CompressEtaSnapshot { eta_secs, speed_x })
    }
}

fn format_eta_duration(secs: f64) -> String {
    if !secs.is_finite() {
        return "—".to_string();
    }
    let total = secs.round().clamp(0.0, 86_400.0) as u64;
    if total == 0 {
        "<1 с".to_string()
    } else if total < 60 {
        format!("~{total} с")
    } else {
        let mins = total / 60;
        let rem = total % 60;
        if rem == 0 {
            format!("~{mins} мин")
        } else {
            format!("~{mins} мин {rem} с")
        }
    }
}

fn format_compress_progress_label(frac: f32, eta: Option<CompressEtaSnapshot>) -> String {
    let pct = (frac.clamp(0.0, 1.0) * 100.0).round() as u32;
    match eta {
        Some(snap) => format!(
            "{pct}% • {} • {:.1}x",
            format_eta_duration(snap.eta_secs),
            snap.speed_x
        ),
        None => format!("{pct}%"),
    }
}

struct ClipJobState {
    kind: ClipJobKind,
    label: String,
    progress_permille: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    eta_tracker: Option<CompressEtaTracker>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompressPreset {
    High,
    Balanced,
    Discord,
    Custom,
}

struct CompressModalState {
    clip: LibraryClip,
    src_width: u32,
    src_height: u32,
    has_audio: bool,
    audio_track_count: u8,
    game_volume: f32,
    mic_volume: f32,
    mic_muted: bool,
    use_ffmpeg_svtav1: bool,
    preset: CompressPreset,
    use_target_size: bool,
    quality_pct: u32,
    target_mb: u32,
    trim_available: bool,
    use_trim_range: bool,
    trim_in: f64,
    trim_out: f64,
    replace_original: bool,
    confirm_replace_original: bool,
    finished_output: Option<ClipOpResult>,
    error: Option<String>,
}

struct ClipEditModalState {
    clip: LibraryClip,
    reopen_preview: bool,
    name_input: String,
    note_input: String,
    error: Option<String>,
    focus_requested: bool,
}

enum UiCommand {
    ShowWindow,
    SaveReplay,
    ToggleDirectRecording,
    ToggleRecording,
    ToggleMicMute,
    ToggleOverlayPanel,
    ReplaySaved(SavedReplayInfo),
    ReplaySaveFailed(String),
    OpenFolder,
    PickedFolder(PathBuf),
    PickedWav(PathBuf),
    EngineRestartFinished(Result<(), String>),
    EngineToggleFinished {
        running: bool,
        error: Option<String>,
    },
    UpdateCheckFinished {
        silent: bool,
        result: Result<UpdateCheckOutcome, String>,
    },
    UpdateDownloadFinished(Result<PathBuf, String>),
    ClipOpFinished {
        kind: ClipJobKind,
        replace_original: bool,
        src_path: PathBuf,
        result: Result<ClipOpResult, String>,
    },
    FrameSaved(Result<(PathBuf, u32, u32), String>),
    Exit,
}

/// Manages the dedicated Win32 message-pump thread for all global hotkeys.
struct HotkeyController {
    win32_thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl HotkeyController {
    #[allow(clippy::too_many_arguments)]
    fn start(
        save_spec: &str,
        record_spec: &str,
        overlay_spec: &str,
        mic_mute_spec: &str,
        on_save: Arc<dyn Fn() + Send + Sync>,
        on_record: Arc<dyn Fn() + Send + Sync>,
        on_overlay: Arc<dyn Fn() + Send + Sync>,
        on_mic_mute: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(Self, Vec<(String, String)>)> {
        let save_hk = parse_hotkey(save_spec).ok();
        let record_hk = parse_hotkey(record_spec).ok();
        let overlay_hk = parse_hotkey(overlay_spec).ok();
        let mic_mute_trimmed = mic_mute_spec.trim();
        let mic_mute_hk = if mic_mute_trimmed.is_empty() {
            None
        } else {
            parse_hotkey(mic_mute_trimmed).ok()
        };
        let save_str = save_spec.to_string();
        let record_str = record_spec.to_string();
        let overlay_str = overlay_spec.to_string();
        let mic_mute_str = mic_mute_trimmed.to_string();

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(u32, Vec<(String, String)>)>>(1);

        let handle = thread::Builder::new()
            .name("hotkey-listener".to_string())
            .spawn(move || {
                let manager = match GlobalHotKeyManager::new() {
                    Ok(m) => m,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "GlobalHotKeyManager::new failed: {err}"
                        )));
                        return;
                    }
                };

                let mut registered_ids = Vec::new();
                let mut conflicts: Vec<(String, String)> = Vec::new();
                let mut reg_save = None;
                let mut reg_record = None;
                let mut reg_overlay = None;
                let mut reg_mic_mute = None;

                if let Some(hk) = save_hk {
                    if manager.register(hk).is_ok() {
                        info!(hotkey = %save_str, "Global save hotkey registered");
                        registered_ids.push(hk.id());
                        reg_save = Some(hk);
                    } else {
                        warn!(
                            hotkey = %save_str,
                            "Global save hotkey is already occupied by another program (e.g. NVIDIA ShadowPlay / AMD Adrenalin)"
                        );
                        conflicts.push(("Сохранить откат".to_string(), save_str.clone()));
                    }
                }
                if let Some(hk) = record_hk {
                    if !registered_ids.contains(&hk.id()) {
                        if manager.register(hk).is_ok() {
                            info!(hotkey = %record_str, "Global direct-record hotkey registered");
                            registered_ids.push(hk.id());
                            reg_record = Some(hk);
                        } else {
                            warn!(
                                hotkey = %record_str,
                                "Global direct-record hotkey is already occupied by another program"
                            );
                            conflicts.push(("Прямая запись".to_string(), record_str.clone()));
                        }
                    }
                }
                if let Some(hk) = overlay_hk {
                    if !registered_ids.contains(&hk.id()) {
                        if manager.register(hk).is_ok() {
                            info!(hotkey = %overlay_str, "Global overlay hotkey registered");
                            registered_ids.push(hk.id());
                            reg_overlay = Some(hk);
                        } else {
                            warn!(
                                hotkey = %overlay_str,
                                "Global overlay hotkey is already occupied by another program"
                            );
                            conflicts.push(("Быстрая панель".to_string(), overlay_str.clone()));
                        }
                    }
                }
                if let Some(hk) = mic_mute_hk {
                    if !registered_ids.contains(&hk.id()) {
                        if manager.register(hk).is_ok() {
                            info!(hotkey = %mic_mute_str, "Global mic-mute hotkey registered");
                            registered_ids.push(hk.id());
                            reg_mic_mute = Some(hk);
                        } else {
                            warn!(
                                hotkey = %mic_mute_str,
                                "Global mic-mute hotkey is already occupied by another program"
                            );
                            conflicts.push(("Микрофон (Mute)".to_string(), mic_mute_str.clone()));
                        }
                    }
                }

                let tid = unsafe { GetCurrentThreadId() };
                let _ = ready_tx.send(Ok((tid, conflicts)));

                let receiver = GlobalHotKeyEvent::receiver();
                let mut last_save: Option<Instant> = None;
                let mut last_record: Option<Instant> = None;
                let mut last_overlay: Option<Instant> = None;
                let mut last_mic_mute: Option<Instant> = None;
                let mut msg = MSG::default();

                loop {
                    let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                    if ret.0 <= 0 {
                        break;
                    }
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }

                    while let Ok(event) = receiver.try_recv() {
                        if event.state != HotKeyState::Pressed {
                            continue;
                        }
                        if Some(event.id) == reg_save.map(|h| h.id()) {
                            if last_save
                                .map(|t| t.elapsed() >= SAVE_HOTKEY_DEBOUNCE)
                                .unwrap_or(true)
                            {
                                last_save = Some(Instant::now());
                                on_save();
                            }
                        } else if Some(event.id) == reg_record.map(|h| h.id()) {
                            if last_record.map(|t| t.elapsed() >= HOTKEY_DEBOUNCE).unwrap_or(true) {
                                last_record = Some(Instant::now());
                                on_record();
                            }
                        } else if Some(event.id) == reg_overlay.map(|h| h.id()) {
                            if last_overlay.map(|t| t.elapsed() >= HOTKEY_DEBOUNCE).unwrap_or(true)
                            {
                                last_overlay = Some(Instant::now());
                                on_overlay();
                            }
                        } else if Some(event.id) == reg_mic_mute.map(|h| h.id()) {
                            if last_mic_mute
                                .map(|t| t.elapsed() >= HOTKEY_DEBOUNCE)
                                .unwrap_or(true)
                            {
                                last_mic_mute = Some(Instant::now());
                                on_mic_mute();
                            }
                        }
                    }
                }

                for hk in [reg_save, reg_record, reg_overlay, reg_mic_mute]
                    .into_iter()
                    .flatten()
                {
                    let _ = manager.unregister(hk);
                }
            })
            .context("Failed to spawn hotkey listener thread")?;

        match ready_rx.recv() {
            Ok(Ok((tid, conflicts))) => Ok((
                Self {
                    win32_thread_id: tid,
                    join_handle: Some(handle),
                },
                conflicts,
            )),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(anyhow::anyhow!("Hotkey listener thread exited unexpectedly"))
            }
        }
    }
}

impl Drop for HotkeyController {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.win32_thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn run_tray_ui(
    initial_config: AppConfig,
    config_path: PathBuf,
    engine: Arc<ReplayEngine>,
    start_hidden: bool,
) -> Result<()> {
    let (window_icon, tray_rgba, tray_w, tray_h, brand_logo_image) = load_embedded_brand_icons();

    let (scr_w, scr_h) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN).max(1280) as f32,
            GetSystemMetrics(SM_CYSCREEN).max(720) as f32,
        )
    };
    let pos_x = ((scr_w - WINDOW_W) * 0.5).max(32.0);
    let pos_y = ((scr_h - WINDOW_H) * 0.5).max(32.0);

    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("rust-replay")
            .with_inner_size([WINDOW_W, WINDOW_H])
            .with_min_inner_size([860.0, 560.0])
            .with_position(Pos2::new(pos_x, pos_y))
            .with_resizable(true)
            .with_maximized(false)
            .with_visible(!start_hidden)
            .with_icon(window_icon),
        ..Default::default()
    };

    if let Err(err) = eframe::run_native(
        "rust-replay",
        options,
        Box::new(move |cc| {
            configure_fonts_and_theme(&cc.egui_ctx);
            let brand_logo_tex = cc.egui_ctx.load_texture(
                "brand_logo_icon",
                brand_logo_image,
                egui::TextureOptions::LINEAR,
            );
            let app = ReplayApp::new(
                cc.egui_ctx.clone(),
                initial_config,
                config_path,
                engine,
                tray_rgba,
                tray_w,
                tray_h,
                brand_logo_tex,
                start_hidden,
            );
            Ok(Box::new(app))
        }),
    ) {
        error!(error = %err, "eframe::run_native failed (OpenGL/WGL/winit initialization error)");
        return Err(anyhow::anyhow!("eframe::run_native failed: {err}"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProfileEditMode {
    Create,
    Rename(String),
}

struct ReplayApp {
    ctx: egui::Context,
    engine: Arc<ReplayEngine>,
    config_path: PathBuf,
    active_config: AppConfig,
    draft: AppConfig,
    output_dir_text: String,
    custom_sound_path_text: String,
    custom_res_w: u32,
    custom_res_h: u32,
    duration_unit: DurationUnit,
    active_tab: NavTab,
    binding_hotkey: Option<BindingTarget>,

    // Hardware & session discovery lists
    microphones: Vec<AudioDeviceInfo>,
    output_devices: Vec<AudioDeviceInfo>,
    audio_session_apps: Vec<AudioSessionAppInfo>,
    default_output_hands_free: bool,
    default_mic_hands_free: bool,
    available_windows: Vec<WindowInfo>,
    available_hw_codecs: Option<AvailableHwCodecs>,

    // Clips Library + Thumbnails + Built-in Preview Player
    library_clips: Vec<LibraryClip>,
    library_games: Vec<(String, usize)>,
    library_total_bytes: u64,
    library_revision: u64,
    library_loaded: bool,
    filtered_cache_rev: u64,
    filtered_cache_game: Option<String>,
    filtered_cache_query: String,
    filtered_indices_cache: Vec<usize>,
    filtered_bytes_cache: u64,
    disk_space: Option<(u64, u64)>,
    selected_game_filter: Option<String>,
    search_query: String,
    clip_meta_cache: ClipMetaCache,
    clip_notes: ClipNotesStore,
    /// Lazily initialized on first visible UI open so `--autostart` tray boots spawn zero
    /// preview/thumbnail worker threads and perform zero disk scans.
    thumb_service: Option<ThumbnailService>,
    thumb_textures: HashMap<PathBuf, egui::TextureHandle>,
    thumb_lru: VecDeque<PathBuf>,
    active_preview: Option<ActivePreview>,
    zero_copy_presenter: WglDxInteropPresenter,
    zero_copy_auto_disabled: bool,
    preview_volume: f32,
    preview_muted: bool,
    clip_job: Option<ClipJobState>,
    compress_modal: Option<CompressModalState>,
    clip_edit_modal: Option<ClipEditModalState>,

    // Cached engine status (refreshed only when atomic revision counter increments)
    cached_status: replay_core::EngineStatus,
    cached_status_ver: u64,

    // Smooth VU meter display values
    smooth_sys_vu: f32,
    smooth_mic_vu: f32,

    // Assets & platform controllers
    brand_logo_tex: egui::TextureHandle,
    cmd_tx: mpsc::Sender<UiCommand>,
    cmd_rx: mpsc::Receiver<UiCommand>,
    hotkey_controller: Option<HotkeyController>,
    hotkey_conflicts: Vec<(String, String)>,
    overlay: Option<Arc<OverlayManager>>,
    overlay_bridge_thread: Option<JoinHandle<()>>,
    profile_edit_mode: Option<ProfileEditMode>,
    profile_name_input: String,
    _tray_icon: Option<TrayIcon>,
    save_menu_item: Option<MenuItem>,
    toggle_menu_item: Option<MenuItem>,
    open_menu_item: Option<MenuItem>,
    folder_menu_item: Option<MenuItem>,
    exit_menu_item: Option<MenuItem>,

    // Active resolved UI language (`RU / EN / UK / PL`)
    lang: Language,
    shared_lang: Arc<Mutex<Language>>,

    // Window & transient feedback state
    window_visible: bool,
    /// Shared visibility mirror so background engine callbacks (`ReplaySaved` / `ReplaySaveFailed`)
    /// never wake the hidden OpenGL `egui` window while minimized in the system tray.
    window_visible_flag: Arc<AtomicBool>,
    /// Set when a clip is saved while hidden in the tray; triggers a fresh library scan on next `ShowWindow`.
    pending_library_refresh: Arc<AtomicBool>,
    tray_idle_active: bool,
    pending_initial_hide: bool,
    startup_frames: u8,
    last_shown_at: Option<Instant>,
    is_restarting: bool,
    exiting: bool,
    ui_feedback: Option<(String, bool, Instant)>,
    copied_clip_feedback: Option<(PathBuf, Instant)>,
    checking_updates: bool,
    available_update: Option<AvailableUpdate>,
    downloading_update: Option<Arc<DownloadProgress>>,
    update_status: Option<(String, bool)>,
    /// Staged `.new` executable deferred until `on_exit()` after GL/WGL teardown completes.
    pending_update_relaunch: Option<PathBuf>,
}

impl ReplayApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ctx: egui::Context,
        config: AppConfig,
        config_path: PathBuf,
        engine: Arc<ReplayEngine>,
        icon_rgba: Vec<u8>,
        icon_w: u32,
        icon_h: u32,
        brand_logo_tex: egui::TextureHandle,
        start_hidden: bool,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>();
        let lang = resolve_language(config.language);
        let (
            microphones,
            output_devices,
            audio_session_apps,
            default_output_hands_free,
            default_mic_hands_free,
            available_windows,
            thumb_service,
        ) = if start_hidden {
            // Lazy UI init for `--autostart` tray launch: defer device/window enumeration,
            // clips folder scanning, and thumbnail worker thread until first ShowWindow.
            (
                Vec::new(),
                Vec::new(),
                Vec::new(),
                false,
                false,
                Vec::new(),
                None,
            )
        } else {
            let thumb_ctx = ctx.clone();
            (
                enumerate_microphones(),
                enumerate_output_devices(),
                enumerate_audio_session_apps(),
                default_device_is_hands_free(false),
                default_device_is_hands_free(true),
                enumerate_windows(),
                Some(ThumbnailService::new(Arc::new(move || {
                    thumb_ctx.request_repaint();
                }))),
            )
        };

        let (ov_action_tx, ov_action_rx) = mpsc::channel::<OverlayAction>();
        let overlay = match OverlayManager::start(ov_action_tx, engine.overlay_visible_flag()) {
            Ok(mgr) => {
                mgr.set_language(lang);
                mgr.update_settings(
                    config.overlay_toasts_enabled,
                    config.overlay_indicator_enabled,
                    config.overlay_corner,
                );
                mgr.update_state(engine.is_running(), false, engine.is_mic_muted());
                Some(Arc::new(mgr))
            }
            Err(err) => {
                warn!(error = %err, "Could not start native overlay");
                None
            }
        };

        let window_visible_flag = Arc::new(AtomicBool::new(!start_hidden));
        let pending_library_refresh = Arc::new(AtomicBool::new(false));
        let shared_lang = Arc::new(Mutex::new(lang));

        let overlay_bridge_thread = {
            let tx = cmd_tx.clone();
            let egui_ctx = ctx.clone();
            thread::Builder::new()
                .name("overlay-bridge".to_string())
                .spawn(move || {
                    while let Ok(action) = ov_action_rx.recv() {
                        let cmd = match action {
                            OverlayAction::SaveReplay => UiCommand::SaveReplay,
                            OverlayAction::ToggleDirectRecording => {
                                UiCommand::ToggleDirectRecording
                            }
                            OverlayAction::ToggleMicMute => UiCommand::ToggleMicMute,
                            OverlayAction::ToggleRecording => UiCommand::ToggleRecording,
                            OverlayAction::OpenSettings => UiCommand::ShowWindow,
                        };
                        let _ = tx.send(cmd);
                        egui_ctx.request_repaint();
                    }
                })
                .ok()
        };

        {
            let tx = cmd_tx.clone();
            let egui_ctx = ctx.clone();
            let vis_flag = Arc::clone(&window_visible_flag);
            let pending_lib = Arc::clone(&pending_library_refresh);
            let lang_shared = Arc::clone(&shared_lang);
            let ov_weak = overlay.as_ref().map(Arc::downgrade);
            let engine_weak = Arc::downgrade(&engine);
            engine.set_on_saved_callback(Arc::new(move |info| {
                if vis_flag.load(Ordering::Relaxed) {
                    let _ = tx.send(UiCommand::ReplaySaved(info));
                    egui_ctx.request_repaint();
                } else {
                    // Window is hidden in tray: show native Win32 overlay toast directly and defer
                    // library rescan until `ShowWindow` so we NEVER wake the hidden OpenGL UI thread!
                    pending_lib.store(true, Ordering::Release);
                    if let Some(ov) = ov_weak.as_ref().and_then(|w| w.upgrade()) {
                        let cur_lang = *lang_shared.lock().unwrap_or_else(|e| e.into_inner());
                        let t = tr(cur_lang);
                        let title = if info.is_direct_recording {
                            t.toast_recording_saved
                        } else {
                            t.toast_replay_saved
                        };
                        if let Some(eng) = engine_weak.upgrade() {
                            let st = eng.status();
                            ov.update_state(
                                st.is_recording,
                                st.is_direct_recording,
                                eng.is_mic_muted(),
                            );
                        }
                        let dur_label = format_duration_short_lang(
                            cur_lang,
                            info.duration_secs.round() as u32,
                        );
                        ov.show_toast(
                            title,
                            format!("{dur_label} • {:.1} {}", info.size_mb, t.unit_mb),
                            ToastKind::Saved,
                        );
                    }
                }
            }));
        }

        {
            let tx = cmd_tx.clone();
            let egui_ctx = ctx.clone();
            let vis_flag = Arc::clone(&window_visible_flag);
            let lang_shared = Arc::clone(&shared_lang);
            let ov_weak = overlay.as_ref().map(Arc::downgrade);
            engine.set_on_save_error_callback(Arc::new(move |err_msg| {
                if vis_flag.load(Ordering::Relaxed) {
                    let _ = tx.send(UiCommand::ReplaySaveFailed(err_msg));
                    egui_ctx.request_repaint();
                } else if let Some(ov) = ov_weak.as_ref().and_then(|w| w.upgrade()) {
                    let cur_lang = *lang_shared.lock().unwrap_or_else(|e| e.into_inner());
                    let t = tr(cur_lang);
                    let short_reason: String = err_msg.chars().take(48).collect();
                    ov.show_toast(t.toast_save_failed, short_reason, ToastKind::Error);
                }
            }));
        }

        let (tray_icon, save_menu_item, toggle_menu_item, open_menu_item, folder_menu_item, exit_menu_item) =
            setup_tray(
                &ctx,
                &cmd_tx,
                &config.hotkey,
                engine.is_running(),
                lang,
                icon_rgba,
                icon_w,
                icon_h,
            );

        let (hotkey_controller, hotkey_conflicts) = Self::spawn_hotkeys(&config, &cmd_tx, &ctx);
        let (custom_res_w, custom_res_h) = match config.output_resolution {
            OutputResolution::Custom { width, height } => (width, height),
            _ => (1280, 960),
        };
        let output_dir_text = config.output_dir.to_string_lossy().to_string();
        let custom_sound_path_text = config
            .save_sound_custom_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let duration_unit = if config.buffer_secs >= 60 && config.buffer_secs.is_multiple_of(60) {
            DurationUnit::Minutes
        } else {
            DurationUnit::Seconds
        };

        let mut cached_status_ver = 0u64;
        let cached_status = engine
            .status_if_changed(&mut cached_status_ver)
            .unwrap_or_default();

        let mut app = Self {
            ctx,
            engine,
            config_path,
            active_config: config.clone(),
            draft: config,
            output_dir_text,
            custom_sound_path_text,
            custom_res_w,
            custom_res_h,
            duration_unit,
            active_tab: NavTab::Clips,
            binding_hotkey: None,
            microphones,
            output_devices,
            audio_session_apps,
            default_output_hands_free,
            default_mic_hands_free,
            available_windows,
            available_hw_codecs: None,
            library_clips: Vec::new(),
            library_games: Vec::new(),
            library_total_bytes: 0,
            library_revision: 0,
            library_loaded: false,
            filtered_cache_rev: u64::MAX,
            filtered_cache_game: None,
            filtered_cache_query: String::new(),
            filtered_indices_cache: Vec::new(),
            filtered_bytes_cache: 0,
            disk_space: None,
            selected_game_filter: None,
            search_query: String::new(),
            clip_meta_cache: ClipMetaCache::load_default(),
            clip_notes: ClipNotesStore::load_default(),
            thumb_service,
            thumb_textures: HashMap::new(),
            thumb_lru: VecDeque::with_capacity(MAX_CACHED_THUMB_TEXTURES + 4),
            active_preview: None,
            zero_copy_presenter: WglDxInteropPresenter::new(),
            zero_copy_auto_disabled: false,
            preview_volume: 0.8,
            preview_muted: false,
            clip_job: None,
            compress_modal: None,
            clip_edit_modal: None,
            cached_status,
            cached_status_ver,
            smooth_sys_vu: 0.0,
            smooth_mic_vu: 0.0,
            brand_logo_tex,
            cmd_tx,
            cmd_rx,
            hotkey_controller,
            hotkey_conflicts,
            overlay,
            overlay_bridge_thread,
            profile_edit_mode: None,
            profile_name_input: String::new(),
            _tray_icon: tray_icon,
            save_menu_item,
            toggle_menu_item,
            open_menu_item,
            folder_menu_item,
            exit_menu_item,
            lang,
            shared_lang,
            window_visible: !start_hidden,
            window_visible_flag,
            pending_library_refresh,
            tray_idle_active: false,
            pending_initial_hide: start_hidden,
            startup_frames: 0,
            last_shown_at: (!start_hidden).then(Instant::now),
            is_restarting: false,
            exiting: false,
            ui_feedback: None,
            copied_clip_feedback: None,
            checking_updates: false,
            available_update: None,
            downloading_update: None,
            update_status: None,
            pending_update_relaunch: None,
        };
        if !start_hidden {
            app.refresh_library();
            // Queue visible library thumbnails immediately on first launch so cards render
            // real preview frames right away without waiting for tray hide/reopen or clicks.
            app.prefetch_library_thumbnails();
            app.ctx.request_repaint_after(Duration::from_millis(60));
        }
        app.notify_if_codec_fell_back();
        if app.active_config.auto_check_updates {
            app.trigger_update_check(true);
        }
        app
    }

    fn notify_if_codec_fell_back(&mut self) {
        let st = self.engine.status();
        if !st.is_recording {
            return;
        }
        if let Some((requested, active)) =
            codec_fallback_notice(self.active_config.codec, &st.active_codec)
        {
            let t = tr(self.lang);
            let msg = format!("{requested} {} {active}", t.codec_fallback_sep);
            self.set_feedback(msg.clone(), false);
            if let Some(ref ov) = self.overlay {
                ov.show_toast(t.video_codec, msg, ToastKind::Info);
            }
        }
    }

    fn ensure_available_hw_codecs(&mut self) -> AvailableHwCodecs {
        if let Some(cached) = self.available_hw_codecs {
            return cached;
        }
        let probed = probe_available_hw_codecs();
        self.available_hw_codecs = Some(probed);
        probed
    }

    fn switch_replay_profile(&mut self, name: &str) {
        if self.is_restarting {
            return;
        }
        if let Some(applied) = self.draft.apply_profile_by_name(name) {
            self.duration_unit =
                if self.draft.buffer_secs >= 60 && self.draft.buffer_secs.is_multiple_of(60) {
                    DurationUnit::Minutes
                } else {
                    DurationUnit::Seconds
                };
            self.apply_settings();
            if self
                .active_config
                .active_profile
                .as_deref()
                .is_some_and(|a| profile_names_eq(a, &applied.name))
            {
                let t = tr(self.lang);
                let title = format!("{}: {}", t.toast_profile_switched, applied.name);
                let sub = format!(
                    "{} {} • {} FPS • {} {}",
                    applied.bitrate_mbps,
                    t.unit_mbps,
                    applied.fps,
                    applied.buffer_secs,
                    t.unit_sec
                );
                self.set_feedback(
                    format!("{title} • {} {}", applied.bitrate_mbps, t.unit_mbps),
                    false,
                );
                if let Some(ref ov) = self.overlay {
                    ov.show_toast(title, sub, ToastKind::Info);
                }
            }
        }
    }

    fn persist_profiles_only(&mut self) {
        self.active_config.profiles = self.draft.profiles.clone();
        self.active_config.active_profile = self.draft.active_profile.clone();
        if let Err(err) = self.active_config.save_to(&self.config_path) {
            warn!(error = %err, "Failed to save replay profiles to config.toml");
            self.set_feedback(format!("Ошибка сохранения профилей: {err}"), true);
        }
    }

    fn trigger_update_check(&mut self, silent: bool) {
        if self.checking_updates || self.downloading_update.is_some() {
            return;
        }
        self.checking_updates = true;
        if !silent {
            self.update_status = None;
        }
        let tx = self.cmd_tx.clone();
        let ctx_clone = self.ctx.clone();
        let current_ver = env!("CARGO_PKG_VERSION").to_string();
        let _ = thread::Builder::new()
            .name("github-update-check".to_string())
            .spawn(move || {
                let result = check_latest_release(&current_ver).map_err(|e| format!("{e:#}"));
                let _ = tx.send(UiCommand::UpdateCheckFinished { silent, result });
                ctx_clone.request_repaint();
            });
    }

    fn start_update_download(&mut self) {
        if self.downloading_update.is_some() {
            return;
        }
        let Some(upd) = self.available_update.clone() else {
            return;
        };
        let Some(download_url) = upd.download_url else {
            open_url_in_browser(&upd.release_url);
            self.set_feedback("Открыта страница релиза GitHub", false);
            return;
        };

        let progress = Arc::new(DownloadProgress::default());
        self.downloading_update = Some(Arc::clone(&progress));
        self.update_status = Some((format!("Скачивание {}...", upd.tag_name), false));

        let tx = self.cmd_tx.clone();
        let ctx_progress = self.ctx.clone();
        let ctx_done = self.ctx.clone();
        let expected_size = upd.expected_size;

        let _ = thread::Builder::new()
            .name("github-update-download".to_string())
            .spawn(move || {
                let res = download_update_binary(
                    &download_url,
                    expected_size,
                    progress,
                    Arc::new(move || {
                        ctx_progress.request_repaint();
                    }),
                )
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(UiCommand::UpdateDownloadFinished(res));
                ctx_done.request_repaint();
            });
    }

    fn ensure_thumb_service(&mut self) -> &mut ThumbnailService {
        if self.thumb_service.is_none() {
            let thumb_ctx = self.ctx.clone();
            self.thumb_service = Some(ThumbnailService::new(Arc::new(move || {
                thumb_ctx.request_repaint();
            })));
        }
        self.thumb_service
            .as_mut()
            .expect("thumb_service initialized")
    }

    fn sync_tray_labels(&self) {
        let t = tr(self.lang);
        if let Some(ref item) = self.save_menu_item {
            item.set_text(format!("{} ({})", t.tray_save_replay, self.active_config.hotkey));
        }
        if let Some(ref item) = self.toggle_menu_item {
            let running = self.engine.is_running();
            item.set_text(if running { t.tray_pause } else { t.tray_resume });
        }
        if let Some(ref item) = self.open_menu_item {
            item.set_text(t.tray_open_app);
        }
        if let Some(ref item) = self.folder_menu_item {
            item.set_text(t.tray_open_folder);
        }
        if let Some(ref item) = self.exit_menu_item {
            item.set_text(t.tray_exit);
        }
        if let Some(ref tray) = self._tray_icon {
            let _ = tray.set_tooltip(Some(t.tray_tooltip));
        }
    }

    fn set_window_visible(&mut self, visible: bool) {
        self.window_visible = visible;
        self.window_visible_flag.store(visible, Ordering::Relaxed);
    }

    fn apply_language_immediately(&mut self, pref: AppLanguage) {
        self.draft.language = pref;
        self.active_config.language = pref;
        let next_lang = resolve_language(pref);
        self.lang = next_lang;
        *self.shared_lang.lock().unwrap_or_else(|e| e.into_inner()) = next_lang;
        if let Err(err) = self.active_config.save_to(&self.config_path) {
            warn!(error = %err, "Failed to persist language preference to config.toml");
        }
        if let Some(ref ov) = self.overlay {
            ov.set_language(next_lang);
        }
        self.sync_tray_labels();
    }

    fn set_feedback(&mut self, msg: impl Into<String>, is_err: bool) {
        self.ui_feedback = Some((msg.into(), is_err, Instant::now()));
    }

    fn refresh_library(&mut self) {
        let dir = self.active_config.resolved_output_dir();
        let (clips, games, total_bytes) = scan_library_clips(&dir, MAX_LIBRARY_CLIPS, &mut self.clip_meta_cache);
        self.library_clips = clips;
        self.library_games = games;
        self.library_total_bytes = total_bytes;
        self.library_loaded = true;
        self.library_revision = self.library_revision.wrapping_add(1);
        self.disk_space = get_disk_space_bytes(&dir);

        // Drop textures for clips that no longer exist.
        let valid_paths: std::collections::HashSet<&PathBuf> =
            self.library_clips.iter().map(|c| &c.path).collect();
        self.thumb_textures.retain(|p, _| valid_paths.contains(p));
        self.thumb_lru.retain(|p| self.thumb_textures.contains_key(p));

        // Reset selected game filter if that game no longer has any clips.
        if let Some(ref game) = self.selected_game_filter {
            if !self.library_games.iter().any(|(g, _)| g == game) {
                self.selected_game_filter = None;
            }
        }
    }

    fn open_preview(&mut self, clip: LibraryClip) {
        self.close_preview();
        let repaint_ctx = self.ctx.clone();
        let allow_zero_copy = match self.active_config.preview_zero_copy {
            PreviewZeroCopyMode::Disabled => false,
            PreviewZeroCopyMode::Enabled => !self.zero_copy_presenter.is_permanently_unsupported(),
            PreviewZeroCopyMode::Auto => {
                !self.zero_copy_presenter.is_permanently_unsupported()
                    && !self.zero_copy_auto_disabled
            }
        };
        let player = VideoPreviewPlayer::open_with_options(
            clip.path.clone(),
            self.preview_volume,
            self.preview_muted,
            allow_zero_copy,
            Arc::new(move || {
                repaint_ctx.request_repaint();
            }),
        );
        let initial_out = clip.duration_secs.max(0.5);
        let header_meta_line = match &clip.meta_summary {
            Some(m) => format!(
                "{} • {} • {}",
                clip.timestamp_label,
                format_bytes_human(clip.size_bytes),
                m
            ),
            None => format!(
                "{} • {}",
                clip.timestamp_label,
                format_bytes_human(clip.size_bytes)
            ),
        };
        let waveform = Arc::new(Mutex::new(None));
        let waveform_cancel = Arc::new(AtomicBool::new(false));
        {
            let wf_path = clip.path.clone();
            let wf_slot = Arc::clone(&waveform);
            let wf_cancel = Arc::clone(&waveform_cancel);
            let wf_ctx = self.ctx.clone();
            let _ = thread::Builder::new()
                .name("clip-waveform".to_string())
                .spawn(move || {
                    if let Ok(bins) = extract_clip_waveform(&wf_path, 200, &wf_cancel) {
                        if !wf_cancel.load(Ordering::Relaxed) && !bins.is_empty() {
                            *wf_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(bins);
                            wf_ctx.request_repaint();
                        }
                    }
                });
        }
        self.active_preview = Some(ActivePreview {
            clip,
            header_meta_line,
            player,
            texture: None,
            display_tex_info: None,
            using_zero_copy: allow_zero_copy,
            interop_health: InteropHealthWindow::new(),
            waveform,
            waveform_cancel,
            saving_frame: false,
            trim_enabled: false,
            trim_in: 0.0,
            trim_out: initial_out,
            confirm_replace_original: false,
            active_trim_drag: None,
            scrubbing_timeline: false,
            scrub_pos: 0.0,
            last_scrub_seek_at: None,
            telemetry: UiPreviewTelemetry::new(),
        });
    }

    fn start_save_frame_png(&mut self, clip_path: PathBuf, position_secs: f64) {
        if let Some(ref mut active) = self.active_preview {
            if active.saving_frame {
                return;
            }
            active.saving_frame = true;
        }
        let total_s = position_secs.max(0.0).round() as u32;
        let suffix = format!("_{:02}-{:02}", total_s / 60, total_s % 60);
        let stem = clip_path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "clip".to_string());
        let parent = clip_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let mut dst_path = parent.join(format!("{stem}{suffix}.png"));
        if dst_path.exists() {
            for idx in 2..1000 {
                let candidate = parent.join(format!("{stem}{suffix}_{idx}.png"));
                if !candidate.exists() {
                    dst_path = candidate;
                    break;
                }
            }
        }
        let tx = self.cmd_tx.clone();
        let ctx = self.ctx.clone();
        if let Err(err) = thread::Builder::new()
            .name("clip-frame-png".to_string())
            .spawn(move || {
                let res = save_clip_frame_png(&clip_path, position_secs, &dst_path)
                    .map(|(w, h)| (dst_path, w, h))
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.send(UiCommand::FrameSaved(res));
                ctx.request_repaint();
            })
        {
            if let Some(ref mut active) = self.active_preview {
                active.saving_frame = false;
            }
            self.set_feedback(format!("Не удалось запустить экспорт кадра: {err}"), true);
        }
    }

    /// Deterministically cancels active clip jobs, stops preview/hotkeys/overlay/bridge/tray,
    /// and joins `ReplayEngine` on exit or self-update relaunch.
    fn shutdown_background_workers(&mut self) {
        if let Some(ref job) = self.clip_job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.close_preview();
        self.hotkey_controller.take();
        self.overlay.take();
        if let Some(handle) = self.overlay_bridge_thread.take() {
            let _ = handle.join();
        }
        self._tray_icon.take();
        self.engine.stop();
    }

    /// Immediately stops the background `IMFSourceReader` thread, cancels waveform extraction,
    /// and frees the preview texture.
    fn close_preview(&mut self) {
        if let Some(active) = self.active_preview.take() {
            active.waveform_cancel.store(true, Ordering::Relaxed);
            self.zero_copy_presenter.mark_slots_stale();
        }
    }

    /// Releases non-essential UI textures, preview decoder/waveform, modal state, and VRAM
    /// interop slots when hiding the window into the system tray, then trims the Windows
    /// process Working Set. Idempotent while hidden — runs strictly once per hide-to-tray.
    /// The active capture `ReplayEngine` and `RingBuffer` stay untouched.
    fn enter_tray_idle_mode(&mut self, gl: Option<&eframe::glow::Context>) {
        if self.tray_idle_active {
            return;
        }
        self.tray_idle_active = true;
        self.close_preview();
        self.compress_modal = None;
        self.clip_edit_modal = None;
        let cleared_thumbs = self.thumb_textures.len();
        self.thumb_textures.clear();
        self.thumb_lru.clear();
        if let Some(ref mut ts) = self.thumb_service {
            ts.clear_tracking();
            let _ = ts.poll_ready();
        }
        if let Some(gl) = gl {
            self.zero_copy_presenter.release_clip_slots_if_stale(gl);
        }
        trim_process_working_set();
        info!(
            cleared_thumbs,
            "Entered tray idle mode (released UI textures & trimmed working set)"
        );
    }

    fn open_compress_modal(
        &mut self,
        clip: LibraryClip,
        src_width: u32,
        src_height: u32,
        has_audio: bool,
        trim_range: Option<(f64, f64)>,
    ) {
        let (mut w, mut h, mut dur) = (src_width, src_height, clip.duration_secs);
        let mut audio_track_count = if has_audio { 1u8 } else { 0u8 };
        if let Some(meta) = peek_mp4_metadata(&clip.path) {
            if w == 0 {
                w = meta.width;
            }
            if h == 0 {
                h = meta.height;
            }
            if dur <= 0.1 {
                dur = meta.duration_secs;
            }
            if meta.audio_track_count > 0 {
                audio_track_count = meta.audio_track_count;
            }
        }
        let has_audio = has_audio || audio_track_count > 0;
        if w == 0 {
            w = 1920;
        }
        if h == 0 {
            h = 1080;
        }
        let dur = dur.max(1.0);
        let (trim_available, trim_in, trim_out) = match trim_range {
            Some((tin, tout))
                if (tout - tin) >= 0.5 && (tin > 0.05 || tout < dur - 0.05) =>
            {
                (true, tin.clamp(0.0, dur), tout.clamp(0.5, dur))
            }
            _ => (false, 0.0, dur),
        };
        self.compress_modal = Some(CompressModalState {
            clip: LibraryClip {
                duration_secs: dur,
                ..clip
            },
            src_width: w,
            src_height: h,
            has_audio,
            audio_track_count,
            game_volume: 1.0,
            mic_volume: 1.0,
            mic_muted: false,
            use_ffmpeg_svtav1: false,
            preset: CompressPreset::Balanced,
            use_target_size: false,
            quality_pct: 65,
            target_mb: 10,
            trim_available,
            use_trim_range: trim_available,
            trim_in,
            trim_out,
            replace_original: false,
            confirm_replace_original: false,
            finished_output: None,
            error: None,
        });
    }

    fn start_trim_job(
        &mut self,
        clip: LibraryClip,
        in_secs: f64,
        out_secs: f64,
        replace_original: bool,
    ) {
        if self.clip_job.is_some() {
            self.set_feedback("Дождитесь завершения текущей обработки клипа", true);
            return;
        }
        // Release active IMFSourceReader file handle before replacing the original on Windows!
        if replace_original
            && self
                .active_preview
                .as_ref()
                .is_some_and(|p| p.clip.path == clip.path)
        {
            self.close_preview();
        }
        let dst_path = if replace_original {
            clip.path.clone()
        } else {
            unique_sibling_path(&clip.path, "_trim")
        };
        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        self.clip_job = Some(ClipJobState {
            kind: ClipJobKind::Trim,
            label: if replace_original {
                format!("Обрезка и замена {}...", clip.filename)
            } else {
                format!("Обрезка {}...", clip.filename)
            },
            progress_permille: Arc::clone(&progress),
            cancel: Arc::clone(&cancel),
            eta_tracker: None,
        });

        let src_path = clip.path.clone();
        let req = TrimRequest {
            src_path: src_path.clone(),
            dst_path,
            in_secs,
            out_secs,
        };
        let tx = self.cmd_tx.clone();
        let ctx_prog = self.ctx.clone();
        let ctx_done = self.ctx.clone();

        let _ = thread::Builder::new()
            .name("clip-trim".to_string())
            .spawn(move || {
                let result = trim_clip_lossless(
                    &req,
                    progress,
                    cancel,
                    Arc::new(move || {
                        ctx_prog.request_repaint();
                    }),
                )
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(UiCommand::ClipOpFinished {
                    kind: ClipJobKind::Trim,
                    replace_original,
                    src_path,
                    result,
                });
                ctx_done.request_repaint();
            });
    }

    fn start_compress_job(&mut self) {
        if self.clip_job.is_some() {
            self.set_feedback("Дождитесь завершения текущей обработки клипа", true);
            return;
        }
        let (replace_original, src_path_check) = match self.compress_modal {
            Some(ref modal) => (modal.replace_original, modal.clip.path.clone()),
            None => return,
        };
        // Release active IMFSourceReader file handle BEFORE replacing the original on Windows!
        if replace_original
            && self
                .active_preview
                .as_ref()
                .is_some_and(|p| p.clip.path == src_path_check)
        {
            self.close_preview();
        }

        let Some(ref mut modal) = self.compress_modal else {
            return;
        };
        modal.finished_output = None;
        modal.error = None;
        modal.confirm_replace_original = false;

        let mode = if modal.use_target_size {
            CompressMode::TargetSizeMb(modal.target_mb.max(2))
        } else {
            CompressMode::Quality(modal.quality_pct.clamp(10, 95))
        };
        let suffix = if modal.preset == CompressPreset::Discord {
            "_discord"
        } else {
            "_compressed"
        };
        let dst_path = if replace_original {
            modal.clip.path.clone()
        } else {
            unique_sibling_path(&modal.clip.path, suffix)
        };
        let (in_secs, out_secs) = if modal.trim_available && modal.use_trim_range {
            (Some(modal.trim_in), Some(modal.trim_out))
        } else {
            (None, None)
        };
        let src_path = modal.clip.path.clone();
        let clip_name = modal.clip.filename.clone();

        let eff_dur = if modal.trim_available && modal.use_trim_range {
            (modal.trim_out - modal.trim_in).max(0.5)
        } else {
            modal.clip.duration_secs.max(0.5)
        };
        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        self.clip_job = Some(ClipJobState {
            kind: ClipJobKind::Compress,
            label: if replace_original {
                format!("Сжатие и замена {clip_name}...")
            } else {
                format!("Сжатие {clip_name}...")
            },
            progress_permille: Arc::clone(&progress),
            cancel: Arc::clone(&cancel),
            eta_tracker: Some(CompressEtaTracker::new(eff_dur, Instant::now())),
        });

        let plan = compute_compress_plan(
            eff_dur,
            modal.src_width,
            modal.src_height,
            modal.has_audio,
            mode,
        );
        let audio_mix = AudioMixSettings {
            game_volume: modal.game_volume.clamp(0.0, 1.5),
            mic_volume: modal.mic_volume.clamp(0.0, 1.5),
            mic_muted: modal.mic_muted,
        };
        let backend = if modal.use_ffmpeg_svtav1 && detect_ffmpeg_svtav1_path().is_some() {
            CompressBackend::FfmpegSvtAv1
        } else {
            CompressBackend::HardwareGpu
        };
        let req = CompressRequest {
            src_path: src_path.clone(),
            dst_path,
            in_secs,
            out_secs,
            plan,
            audio_mix,
            backend,
        };
        let tx = self.cmd_tx.clone();
        let ctx_prog = self.ctx.clone();
        let ctx_done = self.ctx.clone();

        let _ = thread::Builder::new()
            .name("clip-compress".to_string())
            .spawn(move || {
                let result = compress_clip(
                    &req,
                    progress,
                    cancel,
                    Arc::new(move || {
                        ctx_prog.request_repaint();
                    }),
                )
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(UiCommand::ClipOpFinished {
                    kind: ClipJobKind::Compress,
                    replace_original,
                    src_path,
                    result,
                });
                ctx_done.request_repaint();
            });
    }

    fn reset_draft_to_active(&mut self) {
        self.draft = self.active_config.clone();
        self.output_dir_text = self.active_config.output_dir.to_string_lossy().to_string();
        self.custom_sound_path_text = self
            .active_config
            .save_sound_custom_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        if let OutputResolution::Custom { width, height } = self.active_config.output_resolution {
            self.custom_res_w = width;
            self.custom_res_h = height;
        }
        self.binding_hotkey = None;
        // Restore live runtime controls back to active_config values.
        self.engine.set_mic_gain(self.active_config.mic_gain);
        self.engine.set_mic_noise_gate(self.active_config.mic_noise_gate);
        self.engine
            .set_mic_noise_suppression(self.active_config.mic_noise_suppression);
        self.engine.set_mic_noise_suppression_strength(
            self.active_config.mic_noise_suppression_strength,
        );
        self.engine.set_system_volume(self.active_config.system_volume);
        self.engine.set_audio_offset_ms(self.active_config.audio_offset_ms);
        self.engine
            .set_extra_audio_apps(self.active_config.extra_audio_apps.clone());
        self.set_feedback("Несохранённые изменения сброшены", false);
    }

    fn spawn_hotkeys(
        cfg: &AppConfig,
        cmd_tx: &mpsc::Sender<UiCommand>,
        ctx: &egui::Context,
    ) -> (Option<HotkeyController>, Vec<(String, String)>) {
        let tx_save = cmd_tx.clone();
        let ctx_save = ctx.clone();
        let on_save = Arc::new(move || {
            let _ = tx_save.send(UiCommand::SaveReplay);
            ctx_save.request_repaint();
        });

        let tx_rec = cmd_tx.clone();
        let ctx_rec = ctx.clone();
        let on_record = Arc::new(move || {
            let _ = tx_rec.send(UiCommand::ToggleDirectRecording);
            ctx_rec.request_repaint();
        });

        let tx_ov = cmd_tx.clone();
        let ctx_ov = ctx.clone();
        let on_overlay = Arc::new(move || {
            let _ = tx_ov.send(UiCommand::ToggleOverlayPanel);
            ctx_ov.request_repaint();
        });

        let tx_mic = cmd_tx.clone();
        let ctx_mic = ctx.clone();
        let on_mic_mute = Arc::new(move || {
            let _ = tx_mic.send(UiCommand::ToggleMicMute);
            ctx_mic.request_repaint();
        });

        match HotkeyController::start(
            &cfg.hotkey,
            &cfg.record_hotkey,
            &cfg.overlay_hotkey,
            &cfg.mic_mute_hotkey,
            on_save,
            on_record,
            on_overlay,
            on_mic_mute,
        ) {
            Ok((ctrl, conflicts)) => (Some(ctrl), conflicts),
            Err(err) => {
                warn!(error = %err, "Failed to initialize global hotkey listener");
                (None, Vec::new())
            }
        }
    }

    fn has_unsaved_changes(&self) -> bool {
        let dir_trimmed = self.output_dir_text.trim();
        let draft_dir = if dir_trimmed.is_empty() {
            Path::new("replays")
        } else {
            Path::new(dir_trimmed)
        };
        let wav_trimmed = self.custom_sound_path_text.trim();
        let draft_wav = if wav_trimmed.is_empty() {
            None
        } else {
            Some(Path::new(wav_trimmed))
        };

        let AppConfig {
            config_version: _,
            language: _,
            buffer_secs,
            fps,
            bitrate_mbps,
            codec,
            capture_source,
            output_resolution,
            scale_mode,
            capture_backend,
            capture_cursor,
            preview_zero_copy,
            resolution_preset,
            rate_control,
            quality_qp,
            gop_secs,
            color_range,
            latency_mode,
            audio_mode,
            output_device_id,
            system_volume,
            audio_offset_ms,
            audio_bitrate_kbps,
            extra_audio_apps,
            mic_enabled,
            mic_device_id,
            mic_gain,
            mic_noise_suppression,
            mic_noise_suppression_strength,
            mic_noise_gate,
            mic_separate_track,
            hotkey,
            record_hotkey,
            mic_mute_hotkey,
            output_dir: _,
            sort_by_game_folder,
            max_folder_gb,
            play_sound_on_save,
            save_sound_preset,
            save_sound_volume,
            save_sound_custom_path: _,
            autostart,
            auto_check_updates,
            minimize_to_tray_on_close,
            overlay_toasts_enabled,
            overlay_indicator_enabled,
            overlay_corner,
            overlay_hotkey,
            profiles: _,
            active_profile: _,
        } = &self.draft;
        let act = &self.active_config;

        *buffer_secs != act.buffer_secs
            || *fps != act.fps
            || *bitrate_mbps != act.bitrate_mbps
            || *codec != act.codec
            || *capture_source != act.capture_source
            || *output_resolution != act.output_resolution
            || *scale_mode != act.scale_mode
            || *capture_backend != act.capture_backend
            || *capture_cursor != act.capture_cursor
            || *preview_zero_copy != act.preview_zero_copy
            || *resolution_preset != act.resolution_preset
            || *rate_control != act.rate_control
            || *quality_qp != act.quality_qp
            || *gop_secs != act.gop_secs
            || *color_range != act.color_range
            || *latency_mode != act.latency_mode
            || *audio_mode != act.audio_mode
            || *output_device_id != act.output_device_id
            || *system_volume != act.system_volume
            || *audio_offset_ms != act.audio_offset_ms
            || *audio_bitrate_kbps != act.audio_bitrate_kbps
            || *extra_audio_apps != act.extra_audio_apps
            || *mic_enabled != act.mic_enabled
            || *mic_device_id != act.mic_device_id
            || *mic_gain != act.mic_gain
            || *mic_noise_suppression != act.mic_noise_suppression
            || *mic_noise_suppression_strength != act.mic_noise_suppression_strength
            || *mic_noise_gate != act.mic_noise_gate
            || *mic_separate_track != act.mic_separate_track
            || *hotkey != act.hotkey
            || *record_hotkey != act.record_hotkey
            || *mic_mute_hotkey != act.mic_mute_hotkey
            || draft_dir != act.output_dir.as_path()
            || *sort_by_game_folder != act.sort_by_game_folder
            || *max_folder_gb != act.max_folder_gb
            || *play_sound_on_save != act.play_sound_on_save
            || *save_sound_preset != act.save_sound_preset
            || *save_sound_volume != act.save_sound_volume
            || draft_wav != act.save_sound_custom_path.as_deref()
            || *autostart != act.autostart
            || *auto_check_updates != act.auto_check_updates
            || *minimize_to_tray_on_close != act.minimize_to_tray_on_close
            || *overlay_toasts_enabled != act.overlay_toasts_enabled
            || *overlay_indicator_enabled != act.overlay_indicator_enabled
            || *overlay_corner != act.overlay_corner
            || *overlay_hotkey != act.overlay_hotkey
    }

    fn prefetch_library_thumbnails(&mut self) {
        const PREFETCH_LIMIT: usize = 24;
        if self.library_clips.is_empty() {
            return;
        }
        self.ensure_thumb_service();
        let mut queued = 0usize;
        if let Some(ref mut ts) = self.thumb_service {
            for clip in self.library_clips.iter().take(PREFETCH_LIMIT) {
                if !self.thumb_textures.contains_key(&clip.path) {
                    ts.request(clip.path.clone(), clip.size_bytes, clip.modified);
                    queued += 1;
                }
            }
        }
        if queued > 0 {
            info!(
                queued,
                total_clips = self.library_clips.len(),
                cached_textures = self.thumb_textures.len(),
                "Queued library thumbnails for background load"
            );
        }
    }

    fn insert_thumb_texture(&mut self, path: PathBuf, tex: egui::TextureHandle) {
        self.thumb_textures.insert(path.clone(), tex);
        if let Some(pos) = self.thumb_lru.iter().position(|p| p == &path) {
            self.thumb_lru.remove(pos);
        }
        self.thumb_lru.push_back(path);
        while self.thumb_textures.len() > MAX_CACHED_THUMB_TEXTURES {
            if let Some(oldest) = self.thumb_lru.pop_front() {
                self.thumb_textures.remove(&oldest);
                if let Some(ref mut ts) = self.thumb_service {
                    ts.forget(&oldest);
                }
            } else {
                break;
            }
        }
    }

    fn touch_thumb_lru(&mut self, path: &Path) {
        if let Some(pos) = self.thumb_lru.iter().position(|p| p.as_path() == path) {
            if pos + 1 < self.thumb_lru.len() {
                if let Some(item) = self.thumb_lru.remove(pos) {
                    self.thumb_lru.push_back(item);
                }
            }
        }
    }

    fn remove_thumb_texture(&mut self, path: &Path) -> Option<egui::TextureHandle> {
        if let Some(pos) = self.thumb_lru.iter().position(|p| p.as_path() == path) {
            self.thumb_lru.remove(pos);
        }
        if let Some(ref mut ts) = self.thumb_service {
            ts.forget(path);
        }
        self.thumb_textures.remove(path)
    }

    fn poll_background_thumbnails(&mut self, ctx: &egui::Context) {
        let ready_items = match self.thumb_service.as_mut() {
            Some(ts) => ts.poll_ready(),
            None => return,
        };
        let mut loaded_any = false;
        for ready in ready_items {
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [ready.width as usize, ready.height as usize],
                &ready.rgba,
            );
            let tex = ctx.load_texture(
                format!("thumb_{}", ready.path.display()),
                img,
                egui::TextureOptions::LINEAR,
            );
            self.insert_thumb_texture(ready.path, tex);
            loaded_any = true;
        }
        if loaded_any {
            ctx.request_repaint();
        }
    }

    fn process_commands(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                UiCommand::ShowWindow => {
                    self.microphones = enumerate_microphones();
                    self.output_devices = enumerate_output_devices();
                    self.audio_session_apps = enumerate_audio_session_apps();
                    self.default_output_hands_free = default_device_is_hands_free(false);
                    self.default_mic_hands_free = default_device_is_hands_free(true);
                    self.available_windows = enumerate_windows();
                    self.pending_library_refresh.store(false, Ordering::Relaxed);
                    self.refresh_library();
                    self.set_window_visible(true);
                    self.tray_idle_active = false;
                    self.pending_initial_hide = false;
                    self.last_shown_at = Some(Instant::now());
                    // Lazily initialize ThumbnailService on first ShowWindow, clear stale tracking,
                    // and prefetch visible clip thumbnails immediately.
                    let ts = self.ensure_thumb_service();
                    ts.clear_tracking();
                    let _ = ts.poll_ready();
                    self.prefetch_library_thumbnails();
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    ctx.request_repaint();
                    ctx.request_repaint_after(Duration::from_millis(60));
                }
                UiCommand::SaveReplay => {
                    self.engine.save_replay();
                }
                UiCommand::ToggleDirectRecording => {
                    self.toggle_direct_recording();
                }
                UiCommand::ReplaySaved(info) => {
                    info!(path = %info.path.display(), "UI notified of saved clip");
                    if self.window_visible || self.library_loaded {
                        self.refresh_library();
                    }
                    if self.window_visible {
                        ctx.request_repaint();
                    }
                    let t = tr(self.lang);
                    let title = if info.is_direct_recording {
                        t.toast_recording_saved
                    } else {
                        t.toast_replay_saved
                    };
                    self.set_feedback(
                        format!("{title} ({:.1} {})", info.size_mb, t.unit_mb),
                        false,
                    );
                    if let Some(ref ov) = self.overlay {
                        let st = self.engine.status();
                        ov.update_state(
                            st.is_recording,
                            st.is_direct_recording,
                            self.engine.is_mic_muted(),
                        );
                        let dur_label =
                            format_duration_short_lang(self.lang, info.duration_secs.round() as u32);
                        ov.show_toast(
                            title,
                            format!("{dur_label} • {:.1} {}", info.size_mb, t.unit_mb),
                            ToastKind::Saved,
                        );
                    }
                }
                UiCommand::ReplaySaveFailed(reason) => {
                    warn!(reason = %reason, "UI notified of replay save failure");
                    let t = tr(self.lang);
                    self.set_feedback(format!("{}: {reason}", t.toast_save_failed), true);
                    if let Some(ref ov) = self.overlay {
                        let short_reason: String = reason.chars().take(48).collect();
                        ov.show_toast(t.toast_save_failed, short_reason, ToastKind::Error);
                    }
                }
                UiCommand::ToggleRecording => {
                    self.toggle_recording();
                }
                UiCommand::ToggleMicMute => {
                    let muted = self.engine.toggle_mic_mute();
                    let t = tr(self.lang);
                    if let Some(ref ov) = self.overlay {
                        let st = self.engine.status();
                        ov.update_state(st.is_recording, st.is_direct_recording, muted);
                        ov.show_toast(
                            if muted {
                                t.toast_mic_muted
                            } else {
                                t.toast_mic_unmuted
                            },
                            t.hotkey_overlay,
                            ToastKind::Info,
                        );
                    }
                }
                UiCommand::ToggleOverlayPanel => {
                    if let Some(ref ov) = self.overlay {
                        let st = self.engine.status();
                        ov.update_state(
                            st.is_recording,
                            st.is_direct_recording,
                            self.engine.is_mic_muted(),
                        );
                        ov.toggle_quick_panel();
                    }
                }
                UiCommand::OpenFolder => {
                    open_folder_in_explorer(&self.active_config.resolved_output_dir());
                }
                UiCommand::PickedFolder(path) => {
                    self.draft.output_dir = path.clone();
                    self.output_dir_text = path.to_string_lossy().to_string();
                }
                UiCommand::PickedWav(path) => {
                    self.draft.save_sound_custom_path = Some(path.clone());
                    self.custom_sound_path_text = path.to_string_lossy().to_string();
                    self.draft.save_sound_preset = SaveSoundPreset::Custom;
                }
                UiCommand::EngineRestartFinished(res) => {
                    self.is_restarting = false;
                    let t = tr(self.lang);
                    match res {
                        Ok(()) => {
                            self.sync_tray_labels();
                            if let Some(ref ov) = self.overlay {
                                ov.update_state(true, false, self.engine.is_mic_muted());
                            }
                            self.set_feedback(t.fb_applied, false);
                            self.notify_if_codec_fell_back();
                        }
                        Err(err) => {
                            error!(error = %err, "Failed to restart ReplayEngine");
                            self.set_feedback(format!("{}: {err}", t.toast_save_failed), true);
                        }
                    }
                }
                UiCommand::EngineToggleFinished { running, error } => {
                    self.is_restarting = false;
                    let t = tr(self.lang);
                    if let Some(err) = error {
                        error!(error = %err, "Failed to resume replay capture");
                        self.set_feedback(format!("{}: {err}", t.toast_save_failed), true);
                    } else if running {
                        self.sync_tray_labels();
                        self.ui_feedback = None;
                        if let Some(ref ov) = self.overlay {
                            ov.update_state(true, false, self.engine.is_mic_muted());
                            ov.show_toast(
                                t.toast_recording_resumed,
                                format!(
                                    "{} • {} FPS",
                                    format_duration_short_lang(self.lang, self.active_config.buffer_secs),
                                    self.active_config.fps
                                ),
                                ToastKind::Resumed,
                            );
                        }
                        self.notify_if_codec_fell_back();
                    } else {
                        self.sync_tray_labels();
                        if let Some(ref ov) = self.overlay {
                            ov.update_state(false, false, self.engine.is_mic_muted());
                            ov.show_toast(t.toast_recording_paused, t.status_paused, ToastKind::Paused);
                        }
                    }
                }
                UiCommand::UpdateCheckFinished { silent, result } => {
                    self.checking_updates = false;
                    let t = tr(self.lang);
                    match result {
                        Ok(UpdateCheckOutcome::UpToDate { latest_tag }) => {
                            self.available_update = None;
                            if !silent {
                                self.update_status =
                                    Some((format!("{} ({latest_tag})", t.fb_up_to_date), false));
                            }
                        }
                        Ok(UpdateCheckOutcome::UpdateAvailable(upd)) => {
                            let tag = upd.tag_name.clone();
                            self.available_update = Some(upd);
                            if !silent {
                                self.update_status =
                                    Some((format!("{} {tag}", t.top_update_available), false));
                            }
                        }
                        Err(err) => {
                            if !silent {
                                self.update_status =
                                    Some((format!("{}: {err}", t.fb_update_check_err), true));
                            }
                        }
                    }
                }
                UiCommand::UpdateDownloadFinished(res) => {
                    self.downloading_update = None;
                    match res {
                        Ok(staged_path) => {
                            info!(
                                path = %staged_path.display(),
                                "Staged update verified; closing UI/GL before swapping executable"
                            );
                            self.shutdown_background_workers();
                            self.pending_update_relaunch = Some(staged_path);
                            self.exiting = true;
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }
                        Err(err) => {
                            warn!(error = %err, "Failed to download update binary");
                            let msg = format!("Ошибка скачивания: {err}");
                            self.update_status = Some((msg.clone(), true));
                            self.set_feedback(msg, true);
                        }
                    }
                }
                UiCommand::ClipOpFinished {
                    kind,
                    replace_original,
                    src_path,
                    result,
                } => {
                    self.clip_job = None;
                    match result {
                        Ok(res) => {
                            self.remove_thumb_texture(&res.output_path);
                            self.clip_meta_cache
                                .retain(|(p, _, _), _| p != &res.output_path);
                            if replace_original {
                                self.remove_thumb_texture(&src_path);
                                self.clip_meta_cache.retain(|(p, _, _), _| p != &src_path);
                                if let Some(ref mut ts) = self.thumb_service {
                                    ts.clear_tracking();
                                }
                                if self
                                    .active_preview
                                    .as_ref()
                                    .is_some_and(|p| p.clip.path == src_path)
                                {
                                    self.close_preview();
                                }
                            }
                            self.refresh_library();

                            let size_label = format_bytes_human(res.size_bytes);
                            match kind {
                                ClipJobKind::Trim => {
                                    if let Some(ref mut active) = self.active_preview {
                                        active.trim_enabled = false;
                                        active.confirm_replace_original = false;
                                        active.active_trim_drag = None;
                                    }
                                    if replace_original {
                                        self.set_feedback(
                                            format!("Оригинал обрезан и обновлён ({size_label})"),
                                            false,
                                        );
                                    } else {
                                        self.set_feedback(
                                            format!("Обрезанный клип сохранён ({size_label})"),
                                            false,
                                        );
                                    }
                                }
                                ClipJobKind::Compress => {
                                    if let Some(ref mut modal) = self.compress_modal {
                                        if replace_original {
                                            modal.clip.size_bytes = res.size_bytes;
                                            modal.clip.duration_secs = res.duration_secs;
                                        }
                                        modal.confirm_replace_original = false;
                                        modal.finished_output = Some(res.clone());
                                        modal.error = None;
                                    }
                                    if replace_original {
                                        self.set_feedback(
                                            format!("Оригинал сжат и заменён ({size_label})"),
                                            false,
                                        );
                                    } else {
                                        self.set_feedback(
                                            format!("Сжатый клип сохранён ({size_label})"),
                                            false,
                                        );
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, ?kind, "Background clip operation failed");
                            if kind == ClipJobKind::Compress {
                                if let Some(ref mut modal) = self.compress_modal {
                                    modal.error = Some(err.clone());
                                }
                            }
                            self.set_feedback(format!("Ошибка обработки клипа: {err}"), true);
                        }
                    }
                }
                UiCommand::FrameSaved(res) => {
                    if let Some(ref mut active) = self.active_preview {
                        active.saving_frame = false;
                    }
                    let t = tr(self.lang);
                    match res {
                        Ok((saved_path, w, h)) => {
                            let fname = saved_path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| "frame.png".to_string());
                            self.set_feedback(
                                format!("{}: {fname} ({w}x{h})", t.fb_png_saved),
                                false,
                            );
                        }
                        Err(err) => {
                            warn!(error = %err, "Failed to save full-resolution PNG frame");
                            self.set_feedback(format!("{}: {err}", t.fb_png_error), true);
                        }
                    }
                }
                UiCommand::Exit => {
                    info!("Exit requested from system tray");
                    self.exiting = true;
                    self.shutdown_background_workers();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    fn toggle_direct_recording(&mut self) {
        let t = tr(self.lang);
        match self.engine.toggle_direct_recording() {
            Some(true) => {
                if let Some(ref ov) = self.overlay {
                    ov.update_state(true, true, self.engine.is_mic_muted());
                    ov.show_toast(
                        t.toast_direct_rec_started,
                        format!("{}: {}", t.overlay_stop_rec, self.active_config.record_hotkey),
                        ToastKind::Resumed,
                    );
                }
            }
            Some(false) => {
                if let Some(ref ov) = self.overlay {
                    ov.update_state(true, false, self.engine.is_mic_muted());
                }
            }
            None => {
                if let Some(ref ov) = self.overlay {
                    ov.show_toast(t.toast_recording_paused, t.tray_resume, ToastKind::Paused);
                }
            }
        }
    }

    fn toggle_recording(&mut self) {
        if self.is_restarting {
            return;
        }
        let currently_running = self.engine.is_running();
        self.is_restarting = true;
        let engine = Arc::clone(&self.engine);
        let cfg = self.active_config.clone();
        let tx = self.cmd_tx.clone();
        let ctx = self.ctx.clone();

        let _ = thread::Builder::new()
            .name("engine-toggle".to_string())
            .spawn(move || {
                if currently_running {
                    info!("Pausing replay capture");
                    engine.stop();
                    let _ = tx.send(UiCommand::EngineToggleFinished {
                        running: false,
                        error: None,
                    });
                } else {
                    info!("Resuming replay capture");
                    let res = engine.start(cfg);
                    let _ = tx.send(UiCommand::EngineToggleFinished {
                        running: res.is_ok(),
                        error: res.err().map(|e| format!("{e:#}")),
                    });
                }
                ctx.request_repaint();
            });
    }

    fn apply_settings(&mut self) {
        if self.is_restarting {
            return;
        }
        let mut new_cfg = self.draft.clone();
        let dir_trimmed = self.output_dir_text.trim();
        new_cfg.output_dir = if dir_trimmed.is_empty() {
            PathBuf::from("replays")
        } else {
            PathBuf::from(dir_trimmed)
        };
        let wav_trimmed = self.custom_sound_path_text.trim();
        new_cfg.save_sound_custom_path = if wav_trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(wav_trimmed))
        };
        new_cfg.sanitize();

        if let Err(err) = parse_hotkey(&new_cfg.hotkey) {
            self.set_feedback(format!("Некорректный хоткей отката: {err}"), true);
            return;
        }
        if let Err(err) = parse_hotkey(&new_cfg.record_hotkey) {
            self.set_feedback(format!("Некорректный хоткей записи: {err}"), true);
            return;
        }
        if let Err(err) = parse_hotkey(&new_cfg.overlay_hotkey) {
            self.set_feedback(format!("Некорректный хоткей оверлея: {err}"), true);
            return;
        }
        if !new_cfg.mic_mute_hotkey.is_empty() {
            if let Err(err) = parse_hotkey(&new_cfg.mic_mute_hotkey) {
                self.set_feedback(format!("Некорректный хоткей микрофона: {err}"), true);
                return;
            }
        }

        if let Err(err) = new_cfg.save_to(&self.config_path) {
            self.set_feedback(format!("Ошибка сохранения config.toml: {err}"), true);
            return;
        }

        if new_cfg.autostart != self.active_config.autostart {
            if let Err(err) = apply_autostart(new_cfg.autostart) {
                warn!(error = %err, "Failed to update Windows autostart registry key");
                self.set_feedback(format!("Ошибка автозапуска: {err}"), true);
                return;
            }
        }

        if new_cfg.hotkey != self.active_config.hotkey
            || new_cfg.record_hotkey != self.active_config.record_hotkey
            || new_cfg.overlay_hotkey != self.active_config.overlay_hotkey
            || new_cfg.mic_mute_hotkey != self.active_config.mic_mute_hotkey
        {
            self.hotkey_controller.take();
            let (ctrl, conflicts) = Self::spawn_hotkeys(&new_cfg, &self.cmd_tx, &self.ctx);
            self.hotkey_controller = ctrl;
            self.hotkey_conflicts = conflicts;
            if let Some(ref item) = self.save_menu_item {
                item.set_text(format!("{} ({})", tr(self.lang).tray_save_replay, new_cfg.hotkey));
            }
        }

        if let Some(ref ov) = self.overlay {
            ov.update_settings(
                new_cfg.overlay_toasts_enabled,
                new_cfg.overlay_indicator_enabled,
                new_cfg.overlay_corner,
            );
        }

        let needs_engine_restart = new_cfg.buffer_secs != self.active_config.buffer_secs
            || new_cfg.fps != self.active_config.fps
            || new_cfg.bitrate_mbps != self.active_config.bitrate_mbps
            || new_cfg.codec != self.active_config.codec
            || new_cfg.capture_source != self.active_config.capture_source
            || new_cfg.output_resolution != self.active_config.output_resolution
            || new_cfg.scale_mode != self.active_config.scale_mode
            || new_cfg.capture_backend != self.active_config.capture_backend
            || new_cfg.capture_cursor != self.active_config.capture_cursor
            || new_cfg.rate_control != self.active_config.rate_control
            || new_cfg.quality_qp != self.active_config.quality_qp
            || new_cfg.gop_secs != self.active_config.gop_secs
            || new_cfg.color_range != self.active_config.color_range
            || new_cfg.latency_mode != self.active_config.latency_mode
            || new_cfg.audio_mode != self.active_config.audio_mode
            || new_cfg.output_device_id != self.active_config.output_device_id
            || new_cfg.audio_bitrate_kbps != self.active_config.audio_bitrate_kbps
            || new_cfg.mic_enabled != self.active_config.mic_enabled
            || new_cfg.mic_device_id != self.active_config.mic_device_id
            || new_cfg.mic_separate_track != self.active_config.mic_separate_track
            || new_cfg.output_dir != self.active_config.output_dir
            || new_cfg.sort_by_game_folder != self.active_config.sort_by_game_folder
            || new_cfg.max_folder_gb != self.active_config.max_folder_gb;

        if new_cfg.preview_zero_copy != self.active_config.preview_zero_copy {
            self.zero_copy_auto_disabled = false;
        }
        self.engine.set_mic_gain(new_cfg.mic_gain);
        self.engine.set_mic_noise_gate(new_cfg.mic_noise_gate);
        self.engine
            .set_mic_noise_suppression(new_cfg.mic_noise_suppression);
        self.engine
            .set_mic_noise_suppression_strength(new_cfg.mic_noise_suppression_strength);
        self.engine.set_system_volume(new_cfg.system_volume);
        self.engine.set_audio_offset_ms(new_cfg.audio_offset_ms);
        self.engine
            .set_extra_audio_apps(new_cfg.extra_audio_apps.clone());
        self.engine
            .set_save_sound(SaveSoundSettings::from_config(&new_cfg));
        self.active_config = new_cfg.clone();
        self.draft = new_cfg.clone();
        self.output_dir_text = new_cfg.output_dir.to_string_lossy().to_string();
        self.custom_sound_path_text = new_cfg
            .save_sound_custom_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        if let Some(ref mut ts) = self.thumb_service {
            ts.clear_tracking();
        }
        self.refresh_library();

        let engine_running = self.engine.is_running();
        let failed_initial_start = !engine_running && self.engine.status().last_error.is_some();

        if (needs_engine_restart && engine_running) || failed_initial_start {
            self.is_restarting = true;
            self.set_feedback("Применение изменений...", false);
            let engine = Arc::clone(&self.engine);
            let tx = self.cmd_tx.clone();
            let ctx = self.ctx.clone();
            if let Err(err) = thread::Builder::new()
                .name("engine-restart".to_string())
                .spawn(move || {
                    let res = if engine_running {
                        engine.restart(new_cfg)
                    } else {
                        engine.start(new_cfg)
                    }
                    .map_err(|e| format!("{e:#}"));
                    let _ = tx.send(UiCommand::EngineRestartFinished(res));
                    ctx.request_repaint();
                })
            {
                self.is_restarting = false;
                self.set_feedback(format!("Ошибка запуска перезапуска: {err}"), true);
            }
        } else {
            self.set_feedback("Изменения сохранены", false);
        }
    }

    fn handle_hotkey_capture(&mut self, ctx: &egui::Context) {
        let Some(target) = self.binding_hotkey else {
            return;
        };

        let events = ctx.input(|i| i.events.clone());
        for ev in events {
            if let Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = ev
            {
                if key == Key::Escape {
                    self.binding_hotkey = None;
                    return;
                }
                if let Some(key_name) = egui_key_to_hotkey_name(key) {
                    let mut parts: Vec<&str> = Vec::new();
                    if modifiers.ctrl {
                        parts.push("Ctrl");
                    }
                    if modifiers.alt {
                        parts.push("Alt");
                    }
                    if modifiers.shift {
                        parts.push("Shift");
                    }
                    parts.push(key_name);
                    let combo = parts.join("+");

                    match target {
                        BindingTarget::SaveReplay => self.draft.hotkey = combo,
                        BindingTarget::DirectRecord => self.draft.record_hotkey = combo,
                        BindingTarget::OverlayPanel => self.draft.overlay_hotkey = combo,
                        BindingTarget::MicMute => self.draft.mic_mute_hotkey = combo,
                    }
                    self.binding_hotkey = None;
                    return;
                }
            }
        }
    }

    fn copy_clip(&mut self, path: &Path) {
        let t = tr(self.lang);
        match copy_file_to_clipboard(path) {
            Ok(()) => {
                self.copied_clip_feedback = Some((path.to_path_buf(), Instant::now()));
                self.set_feedback(t.fb_copied, false);
            }
            Err(err) => {
                warn!(error = %err, "Failed to copy clip file to clipboard");
                self.set_feedback(format!("{}: {err}", t.fb_copy_error), true);
            }
        }
    }

    fn delete_clip(&mut self, path: &Path) {
        let t = tr(self.lang);
        if self
            .active_preview
            .as_ref()
            .is_some_and(|p| p.clip.path == path)
        {
            self.close_preview();
        }
        match delete_file_to_recycle_bin(path) {
            Ok(()) => {
                self.remove_thumb_texture(path);
                self.clip_notes.remove(path);
                self.refresh_library();
                self.set_feedback(t.fb_deleted, false);
            }
            Err(err) => {
                warn!(error = %err, "Failed to move clip to Recycle Bin");
                self.set_feedback(format!("{}: {err}", t.fb_delete_error), true);
            }
        }
    }
}

impl eframe::App for ReplayApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.process_commands(ctx);

        // Expire non-error transient feedback after 4 seconds so sticky bar disappears cleanly.
        if let Some((_, is_err, ts)) = self.ui_feedback {
            let ttl = if is_err { 7 } else { 4 };
            if !self.is_restarting && ts.elapsed() > Duration::from_secs(ttl) {
                self.ui_feedback = None;
            }
        }

        self.startup_frames = self.startup_frames.saturating_add(1);
        // `eframe` unconditionally calls `window.set_visible(true)` in `post_rendering()` after
        // frame 1 to prevent white-flash. For `--autostart` launches (`pending_initial_hide`),
        // trigger frame 2 immediately and re-hide cleanly so it stays silent in the system tray.
        if self.pending_initial_hide {
            if self.startup_frames == 1 {
                ctx.request_repaint();
            } else {
                self.pending_initial_hide = false;
                if !self.window_visible {
                    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                }
            }
        }

        // Self-heal if the OS/taskbar/Alt-Tab revealed the window without `UiCommand::ShowWindow`.
        if !self.window_visible
            && !self.pending_initial_hide
            && !self.exiting
            && ctx.input(|i| i.viewport().focused == Some(true))
        {
            info!("Window became focused while marked hidden; syncing visibility & prefetching thumbnails");
            self.set_window_visible(true);
            self.tray_idle_active = false;
            self.last_shown_at = Some(Instant::now());
            let needs_refresh =
                !self.library_loaded || self.pending_library_refresh.swap(false, Ordering::AcqRel);
            if needs_refresh {
                self.microphones = enumerate_microphones();
                self.output_devices = enumerate_output_devices();
                self.audio_session_apps = enumerate_audio_session_apps();
                self.default_output_hands_free = default_device_is_hands_free(false);
                self.default_mic_hands_free = default_device_is_hands_free(true);
                self.available_windows = enumerate_windows();
                self.refresh_library();
            }
            let ts = self.ensure_thumb_service();
            ts.clear_tracking();
            let _ = ts.poll_ready();
            self.prefetch_library_thumbnails();
            ctx.request_repaint();
            ctx.request_repaint_after(Duration::from_millis(60));
        }

        if !self.window_visible && !self.tray_idle_active && !self.exiting {
            self.enter_tray_idle_mode(frame.gl().map(|v| &**v));
        }

        if ctx.input(|i| i.viewport().close_requested()) && !self.exiting {
            if self.active_config.minimize_to_tray_on_close {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                self.set_window_visible(false);
                self.binding_hotkey = None;
                self.enter_tray_idle_mode(frame.gl().map(|v| &**v));
                info!("Window hidden to system tray on close (X)");
            } else {
                info!("Exiting application on close (X) per user setting");
                self.exiting = true;
                self.close_preview();
                if let Some(gl) = frame.gl() {
                    self.zero_copy_presenter.release_clip_slots_if_stale(gl);
                }
            }
        }

        // Zero background CPU/GPU when hidden in tray or minimized.
        let is_minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let recently_shown = self
            .last_shown_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(800));
        if self.window_visible && (!is_minimized || recently_shown) && !self.exiting {
            let preview_playing = self
                .active_preview
                .as_ref()
                .is_some_and(|p| p.player.snapshot().playing);
            if preview_playing {
                // Video frames wake `egui` strictly at their PTS via `VideoPreviewPlayer`'s
                // `on_state()` callback (~60 Hz), avoiding 165/240 Hz OpenGL SwapBuffers spam.
                // Keep a light 33 ms safety fallback so the scrubber remains smooth on low-FPS clips.
                ctx.request_repaint_after(Duration::from_millis(33));
            } else {
                let interval = if self.active_tab == NavTab::Audio
                    || self.clip_job.is_some()
                    || self.thumb_service.as_ref().is_some_and(|ts| ts.has_pending())
                    || self.is_restarting
                {
                    Duration::from_millis(60)
                } else {
                    // 2 Hz idle refresh when Library/Settings is open (0 Hz when hidden in tray).
                    Duration::from_millis(500)
                };
                ctx.request_repaint_after(interval);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.active_preview.is_none() {
            if let Some(gl) = frame.gl() {
                self.zero_copy_presenter.release_clip_slots_if_stale(gl);
            }
        }
        if ctx.input(|i| i.viewport().close_requested())
            && !self.exiting
            && self.active_config.minimize_to_tray_on_close
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            self.set_window_visible(false);
            self.binding_hotkey = None;
            self.enter_tray_idle_mode(frame.gl().map(|v| &**v));
        }

        self.handle_hotkey_capture(&ctx);
        if self.window_visible {
            self.poll_background_thumbnails(&ctx);
        }

        if let Some(fresh_status) = self.engine.status_if_changed(&mut self.cached_status_ver) {
            self.cached_status = fresh_status;
        }
        let status = self.cached_status.clone();
        let dirty = self.has_unsaved_changes();

        // ── 1. Narrow Left Icon Rail (48px, #0D0E12) ─────────────────────────
        let prev_tab = self.active_tab;
        egui::Panel::left("icon_rail")
            .exact_size(RAIL_W)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(BG_RAIL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(6, 10)),
            )
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    let t = tr(self.lang);
                    // Brand icon at top
                    let logo_resp = ui
                        .add(
                            egui::Image::new(&self.brand_logo_tex)
                                .fit_to_exact_size(Vec2::splat(26.0))
                                .corner_radius(CornerRadius::same(6))
                                .sense(Sense::click()),
                        )
                        .on_hover_text(format!("rust-replay — {}", t.nav_clips));
                    if logo_resp.clicked() {
                        self.active_tab = NavTab::Clips;
                        self.close_preview();
                    }

                    ui.add_space(14.0);

                    rail_nav_button(ui, &mut self.active_tab, NavTab::Clips, t.nav_clips);
                    rail_nav_button(ui, &mut self.active_tab, NavTab::Video, t.nav_video);
                    rail_nav_button(ui, &mut self.active_tab, NavTab::Audio, t.nav_audio);
                    rail_nav_button(ui, &mut self.active_tab, NavTab::Settings, t.nav_settings);
                });

                ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
                    ui.label(
                        RichText::new(env!("CARGO_PKG_VERSION"))
                            .monospace()
                            .size(9.5)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(5.0);

                    let (dot_col, tip) = if status.is_direct_recording {
                        (
                            ACCENT_RED,
                            format!(
                                "Идёт прямая запись ({})",
                                format_mm_ss(status.direct_recording_secs as u32)
                            ),
                        )
                    } else if status.window_capture_waiting {
                        (ACCENT_AMBER, "Ожидание целевого окна игры".to_string())
                    } else if status.is_recording {
                        (
                            ACCENT_GREEN,
                            format!(
                                "Буфер активен: {} • {}x{} • {} FPS • {:.1} МБ RAM ({})",
                                status.active_codec,
                                status.resolution.0,
                                status.resolution.1,
                                status.fps,
                                status.buffer_ram_mb,
                                status.capture_backend
                            ),
                        )
                    } else {
                        (ACCENT_AMBER, "Запись на паузе".to_string())
                    };
                    let (r, resp) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 4.5, dot_col);
                    resp.on_hover_text(tip);
                });
            });

        // Release preview decoder + texture immediately if user switched away from Clips tab.
        if prev_tab == NavTab::Clips && self.active_tab != NavTab::Clips {
            self.close_preview();
        }

        // ── 2. Top Status Bar (42px, #111216) ────────────────────────────────
        egui::Panel::top("top_status_bar")
            .exact_size(TOPBAR_H)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(BG_TOPBAR)
                    .stroke(Stroke::new(1.0, BORDER_TOPBAR))
                    .inner_margin(Margin::symmetric(14, 0)),
            )
            .show(ui, |ui| {
                self.render_top_status_bar(ui, &status);
            });

        // ── 3. Sticky Footer (ONLY shown when dirty, restarting, active clip job, or feedback toast) ──
        let show_sticky_bar =
            dirty || self.is_restarting || self.clip_job.is_some() || self.ui_feedback.is_some();
        if show_sticky_bar {
            egui::Panel::bottom("sticky_apply_bar")
                .exact_size(52.0)
                .resizable(false)
                .frame(
                    Frame::new()
                        .fill(BG_TOPBAR)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .inner_margin(Margin::symmetric(18, 9)),
                )
                .show(ui, |ui| {
                    ui.horizontal_centered(|ui| {
                        if let Some(ref mut job) = self.clip_job {
                            let frac = (job.progress_permille.load(Ordering::Relaxed) as f32
                                / 1000.0)
                                .clamp(0.0, 1.0);
                            let eta_snap = job
                                .eta_tracker
                                .as_mut()
                                .and_then(|tr| tr.update(frac as f64, Instant::now()));
                            let prog_text = format_compress_progress_label(frac, eta_snap);
                            ui.label(
                                RichText::new(&job.label)
                                    .family(semibold_family())
                                    .size(12.0)
                                    .color(TEXT_PRIMARY),
                            );
                            ui.add_space(10.0);
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_width(170.0)
                                    .desired_height(8.0)
                                    .fill(ACCENT_BRAND),
                            );
                            ui.label(
                                RichText::new(prog_text)
                                    .monospace()
                                    .size(11.5)
                                    .color(TEXT_SECONDARY),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let cancel_btn = egui::Button::new(
                                    RichText::new("Отмена").size(12.0).color(TEXT_PRIMARY),
                                )
                                .fill(BG_ELEVATED)
                                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(82.0, 28.0));
                                if ui.add(cancel_btn).clicked() {
                                    job.cancel.store(true, Ordering::Relaxed);
                                }
                            });
                        } else if let Some((ref msg, is_err, _)) = self.ui_feedback {
                            let col = if is_err {
                                Color32::from_rgb(248, 113, 113)
                            } else {
                                Color32::from_rgb(74, 222, 128)
                            };
                            ui.label(RichText::new(msg).size(12.5).color(col));
                        } else if dirty {
                            let t = tr(self.lang);
                            ui.label(
                                RichText::new(t.unsaved_banner)
                                    .family(semibold_family())
                                    .size(12.5)
                                    .color(ACCENT_AMBER),
                            );
                        }

                        if dirty || self.is_restarting {
                            let t = tr(self.lang);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let can_apply = dirty && !self.is_restarting;
                                let (fill, label) = if self.is_restarting {
                                    (Color32::from_rgb(130, 52, 38), t.btn_applying)
                                } else {
                                    (ACCENT_BRAND, t.btn_apply)
                                };
                                let apply_btn = egui::Button::new(
                                    RichText::new(label)
                                        .family(semibold_family())
                                        .size(12.5)
                                        .color(Color32::WHITE),
                                )
                                .fill(fill)
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(172.0, 32.0));
                                if ui.add_enabled(can_apply, apply_btn).clicked() {
                                    self.apply_settings();
                                }

                                let reset_btn = egui::Button::new(
                                    RichText::new(t.btn_reset).size(12.5).color(TEXT_SECONDARY),
                                )
                                .fill(BG_ELEVATED)
                                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(92.0, 32.0));
                                if ui.add_enabled(can_apply, reset_btn).clicked() {
                                    self.reset_draft_to_active();
                                }
                            });
                        }
                    });
                });
        }

        // ── 4. Main Content Area ─────────────────────────────────────────────
        if self.active_tab == NavTab::Clips {
            self.render_clips_tab(ui, frame, &status);
        } else {
            egui::CentralPanel::default()
                .frame(
                    Frame::new()
                        .fill(BG_BASE)
                        .inner_margin(Margin::symmetric(24, 18)),
                )
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            let content_max = ui.available_width().min(920.0);
                            ui.set_max_width(content_max);
                            match self.active_tab {
                                NavTab::Video => self.render_video_tab(ui),
                                NavTab::Audio => self.render_audio_tab(ui, &status),
                                NavTab::Settings => self.render_settings_tab(ui),
                                NavTab::Clips => {}
                            }
                            ui.add_space(12.0);
                        });
                });
        }

        // ── 5. Floating Clip Modals (Compress + Rename / Note) ───────────────
        self.render_compress_modal(&ctx);
        self.render_clip_edit_modal(&ctx);
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        self.shutdown_background_workers();
        self.zero_copy_presenter.destroy(gl);
        if let Some(staged_path) = self.pending_update_relaunch.take() {
            if let Err(err) = apply_staged_update_and_relaunch(&staged_path) {
                error!(
                    path = %staged_path.display(),
                    error = %format!("{err:#}"),
                    "Failed to apply staged update during exit"
                );
            }
        }
    }
}

// ── Top Status Bar ──────────────────────────────────────────────────────────────────────

impl ReplayApp {
    fn render_top_status_bar(&mut self, ui: &mut egui::Ui, status: &replay_core::EngineStatus) {
        let t = tr(self.lang);
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;

            // Left: Capture Status Pill (Medal-style)
            let (dot_col, pill_bg, pill_text, hover_tip) = if status.is_direct_recording {
                (
                    ACCENT_RED,
                    Color32::from_rgba_unmultiplied(239, 68, 68, 30),
                    format!("LIVE {}", format_mm_ss(status.direct_recording_secs as u32)),
                    format!(
                        "{} • {} • {}x{} • {} FPS",
                        t.status_rec_active,
                        status.active_codec,
                        status.resolution.0,
                        status.resolution.1,
                        status.fps
                    ),
                )
            } else if status.window_capture_waiting {
                (
                    ACCENT_AMBER,
                    Color32::from_rgba_unmultiplied(245, 158, 11, 24),
                    t.status_waiting_window.to_string(),
                    t.status_waiting_window.to_string(),
                )
            } else if status.is_recording {
                let backend = if status.capture_backend.is_empty() {
                    "DXGI"
                } else {
                    status.capture_backend.as_str()
                };
                let dur = format_duration_short_lang(self.lang, self.active_config.buffer_secs);
                (
                    ACCENT_GREEN,
                    BG_SUBBAR,
                    format!("{} • {dur} • {backend}", t.status_buffer_ready),
                    format!(
                        "{:.1} {} / {} {} • {:.1} {} RAM\n{} • {}x{} • {} FPS",
                        status.buffered_secs,
                        t.unit_sec,
                        self.active_config.buffer_secs,
                        t.unit_sec,
                        status.buffer_ram_mb,
                        t.unit_mb,
                        status.active_codec,
                        status.resolution.0,
                        status.resolution.1,
                        status.fps
                    ),
                )
            } else {
                (
                    ACCENT_AMBER,
                    BG_SUBBAR,
                    t.status_paused.to_string(),
                    t.top_resume_tip.to_string(),
                )
            };

            let pill_resp = Frame::new()
                .fill(pill_bg)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 3.5, dot_col);
                        ui.label(
                            RichText::new(pill_text)
                                .family(semibold_family())
                                .size(11.5)
                                .color(TEXT_PRIMARY),
                        );
                    });
                })
                .response;
            pill_resp.on_hover_text(hover_tip);

            // Quick Pause / Resume button
            let (toggle_icon, toggle_tip) = if status.is_recording {
                (MiniIcon::Pause, t.top_pause_tip)
            } else {
                (MiniIcon::Play, t.top_resume_tip)
            };
            if ui
                .add_enabled_ui(!self.is_restarting, |ui| {
                    mini_icon_button(ui, toggle_icon, toggle_tip)
                })
                .inner
                .clicked()
            {
                self.toggle_recording();
            }

            // Quick Mic Mute button when mic is active
            if status.is_recording && status.mic_active {
                let muted = self.engine.is_mic_muted();
                let tip = if muted {
                    t.top_mic_unmute_tip
                } else {
                    t.top_mic_mute_tip
                };
                if mini_icon_button(ui, MiniIcon::Mic { muted }, tip).clicked() {
                    let _ = self.cmd_tx.send(UiCommand::ToggleMicMute);
                }
            }

            // Subtle vertical divider
            let (div_r, _) = ui.allocate_exact_size(Vec2::new(1.0, 18.0), Sense::hover());
            ui.painter()
                .rect_filled(div_r, CornerRadius::ZERO, BORDER_SUBTLE);

            // Medal-style clickable keycap hotkey buttons
            let save_enabled = status.is_recording && !self.engine.is_saving();
            if topbar_hotkey_action(
                ui,
                &self.active_config.hotkey,
                t.top_clip_hint,
                false,
                save_enabled,
            )
            .on_hover_text(t.tray_save_replay)
            .clicked()
            {
                let _ = self.engine.save_replay();
            }

            let rec_label = if status.is_direct_recording {
                format!("{} {}", t.overlay_stop_rec, format_mm_ss(status.direct_recording_secs as u32))
            } else {
                t.top_rec_hint.to_string()
            };
            if topbar_hotkey_action(
                ui,
                &self.active_config.record_hotkey,
                &rec_label,
                status.is_direct_recording,
                status.is_recording,
            )
            .on_hover_text(if status.is_direct_recording {
                t.top_direct_rec_stop_tip
            } else {
                t.top_direct_rec_start_tip
            })
            .clicked()
            {
                self.toggle_direct_recording();
            }

            // Right side: Open Folder button + Search (on Clips tab)
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;

                // Open Clips Folder button with crisp vector icon
                let (folder_rect, folder_resp) =
                    ui.allocate_exact_size(Vec2::new(152.0, 27.0), Sense::click());
                if ui.is_rect_visible(folder_rect) {
                    let p = ui.painter();
                    let hovered = folder_resp.hovered();
                    p.rect_filled(
                        folder_rect,
                        CornerRadius::same(7),
                        if hovered { BG_ELEVATED } else { BG_SUBBAR },
                    );
                    p.rect_stroke(
                        folder_rect,
                        CornerRadius::same(7),
                        Stroke::new(1.0, if hovered { BORDER_HOVER } else { BORDER_SUBTLE }),
                        StrokeKind::Inside,
                    );
                    let fg = if hovered { TEXT_PRIMARY } else { TEXT_SECONDARY };
                    draw_folder_icon(
                        p,
                        Pos2::new(folder_rect.left() + 16.0, folder_rect.center().y),
                        fg,
                    );
                    p.text(
                        Pos2::new(folder_rect.left() + 28.0, folder_rect.center().y),
                        Align2::LEFT_CENTER,
                        t.top_open_folder,
                        FontId::proportional(11.5),
                        fg,
                    );
                }
                if folder_resp
                    .on_hover_text(t.top_open_folder_tip)
                    .clicked()
                {
                    open_folder_in_explorer(&self.active_config.resolved_output_dir());
                }

                // Subtle auto-update pill in top bar (only when a newer release with rust-replay.exe exists or is downloading)
                if let Some(ref prog) = self.downloading_update {
                    let pct_text = match prog.fraction() {
                        Some(f) => format!(
                            "{} {:.0}% ({:.1} {})",
                            t.top_downloading,
                            f * 100.0,
                            prog.downloaded_mb(),
                            t.unit_mb
                        ),
                        None => format!(
                            "{} ({:.1} {})...",
                            t.top_downloading,
                            prog.downloaded_mb(),
                            t.unit_mb
                        ),
                    };
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(255, 77, 46, 30))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(255, 77, 46, 120),
                        ))
                        .corner_radius(CornerRadius::same(7))
                        .inner_margin(Margin::symmetric(9, 4))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(pct_text)
                                    .monospace()
                                    .size(11.0)
                                    .color(Color32::from_rgb(255, 195, 180)),
                            );
                        });
                } else if let Some(ref upd) = self.available_update {
                    if upd.download_url.is_some() {
                        let lbl = format!("{} v{}", t.top_update_available, upd.version);
                        let tip = format!("{} ({})", t.top_update_tip, upd.tag_name);
                        let btn = egui::Button::new(
                            RichText::new(lbl)
                                .family(semibold_family())
                                .size(11.5)
                                .color(Color32::from_rgb(255, 210, 198)),
                        )
                        .fill(Color32::from_rgba_unmultiplied(255, 77, 46, 36))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(255, 77, 46, 140),
                        ))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(0.0, 27.0));
                        if ui.add(btn).on_hover_text(tip).clicked() {
                            self.start_update_download();
                        }
                    }
                }

                // Compact search input (shown on Clips tab)
                if self.active_tab == NavTab::Clips {
                    Frame::new()
                        .fill(BG_SUBBAR)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(7))
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                let (ir, _) =
                                    ui.allocate_exact_size(Vec2::splat(13.0), Sense::hover());
                                draw_search_icon(ui.painter(), ir.center(), TEXT_MUTED);
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.search_query)
                                        .frame(Frame::NONE)
                                        .hint_text(
                                            RichText::new(t.top_search_hint)
                                                .size(11.5)
                                                .color(TEXT_MUTED),
                                        )
                                        .desired_width(142.0),
                                );
                                if !self.search_query.is_empty()
                                    && mini_icon_button(ui, MiniIcon::Close, t.top_clear_search)
                                        .clicked()
                                {
                                    self.search_query.clear();
                                }
                            });
                        });
                }
            });
        });
    }
}

// ── Clips Tab (Library Sidebar + Empty State + 16:9 Grid + Built-in Preview) ───────────

impl ReplayApp {
    fn render_clips_tab(
        &mut self,
        ui: &mut egui::Ui,
        frame: &mut eframe::Frame,
        status: &replay_core::EngineStatus,
    ) {
        // Inner Left Library Column (180px, #16171C)
        egui::Panel::left("library_subbar")
            .exact_size(LIBRARY_SUBBAR_W)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(BG_SUBBAR)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(10, 12)),
            )
            .show(ui, |ui| {
                let t = tr(self.lang);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(t.lib_title)
                            .family(semibold_family())
                            .size(14.5)
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if mini_icon_button(ui, MiniIcon::Refresh, t.lib_refresh_tip)
                            .clicked()
                        {
                            self.refresh_library();
                        }
                    });
                });

                ui.add_space(10.0);

                // Primary filter: All Clips
                let all_selected = self.selected_game_filter.is_none();
                if sidebar_filter_row(ui, t.lib_all_clips, self.library_clips.len(), all_selected)
                    .clicked()
                {
                    self.selected_game_filter = None;
                    self.close_preview();
                }

                ui.add_space(14.0);
                ui.label(
                    RichText::new(t.lib_by_games)
                        .family(semibold_family())
                        .size(10.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(6.0);

                // Reserve bottom height for Storage widget
                let storage_reserved = 92.0;
                let scroll_h = (ui.available_height() - storage_reserved).max(60.0);
                egui::ScrollArea::vertical()
                    .id_salt("library_games_scroll")
                    .max_height(scroll_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.library_games.is_empty() {
                            ui.label(
                                RichText::new(t.lib_games_empty)
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        } else {
                            let mut clicked_game: Option<Option<String>> = None;
                            for (game, count) in &self.library_games {
                                let selected =
                                    self.selected_game_filter.as_deref() == Some(game.as_str());
                                if sidebar_filter_row(ui, game, *count, selected).clicked() {
                                    clicked_game = Some(if selected {
                                        None
                                    } else {
                                        Some(game.clone())
                                    });
                                }
                            }
                            if let Some(next_filter) = clicked_game {
                                self.selected_game_filter = next_filter;
                                self.close_preview();
                            }
                        }
                    });

                // Bottom pinned Storage block (clean 2-line layout without awkward wrapping)
                let lang = self.lang;
                let t = tr(lang);
                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    let used_bytes = self.library_total_bytes;
                    let (ratio, line1, line2) = if self.active_config.max_folder_gb > 0 {
                        let limit_bytes =
                            (self.active_config.max_folder_gb as u64) * 1024 * 1024 * 1024;
                        let r = (used_bytes as f64 / limit_bytes.max(1) as f64).clamp(0.0, 1.0)
                            as f32;
                        (
                            r,
                            format!(
                                "{} {}",
                                format_bytes_human_lang(lang, used_bytes),
                                t.lib_clips_word
                            ),
                            format!(
                                "{}: {} {}",
                                t.lib_limit, self.active_config.max_folder_gb, t.unit_gb
                            ),
                        )
                    } else if let Some((total_disk, free_disk)) = self.disk_space {
                        let disk_used = total_disk.saturating_sub(free_disk);
                        let r = (disk_used as f64 / total_disk.max(1) as f64).clamp(0.0, 1.0)
                            as f32;
                        (
                            r,
                            format!(
                                "{} {}",
                                format_bytes_human_lang(lang, used_bytes),
                                t.lib_clips_word
                            ),
                            format!(
                                "{}: {}",
                                t.lib_free,
                                format_bytes_human_lang(lang, free_disk)
                            ),
                        )
                    } else {
                        (
                            0.0,
                            format!(
                                "{} {}",
                                format_bytes_human_lang(lang, used_bytes),
                                t.lib_clips_word
                            ),
                            String::new(),
                        )
                    };

                    if !line2.is_empty() {
                        ui.label(RichText::new(line2).size(10.5).color(TEXT_MUTED));
                    }
                    ui.label(RichText::new(line1).size(11.0).color(TEXT_SECONDARY));
                    ui.add_space(5.0);

                    // Sleek 4px storage bar
                    let bar_w = ui.available_width();
                    let (bar_rect, _) =
                        ui.allocate_exact_size(Vec2::new(bar_w, 4.0), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(bar_rect, CornerRadius::same(2), BG_ELEVATED);
                    let fill_w = (bar_rect.width() * ratio).max(if used_bytes > 0 { 4.0 } else { 0.0 });
                    if fill_w > 0.5 {
                        let fill_col = if ratio > 0.90 {
                            ACCENT_RED
                        } else {
                            ACCENT_BRAND
                        };
                        p.rect_filled(
                            Rect::from_min_size(bar_rect.min, Vec2::new(fill_w, bar_rect.height())),
                            CornerRadius::same(2),
                            fill_col,
                        );
                    }

                    ui.add_space(5.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t.lib_storage)
                                .family(semibold_family())
                                .size(10.0)
                                .color(TEXT_MUTED),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if mini_icon_button(ui, MiniIcon::Gear, t.lib_storage_settings_tip)
                                .clicked()
                            {
                                self.active_tab = NavTab::Settings;
                                self.close_preview();
                            }
                        });
                    });

                    ui.add_space(6.0);
                    let (sep, _) =
                        ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                    ui.painter().rect_filled(sep, CornerRadius::ZERO, BORDER_SUBTLE);
                });
            });

        // Main Center Area: Preview Player OR Empty State OR 16:9 Thumbnail Grid
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_BASE)
                    .inner_margin(Margin::symmetric(20, 16)),
            )
            .show(ui, |ui| {
                self.render_status_warnings(ui, status);

                if self.active_preview.is_some() {
                    self.render_preview_player(ui, frame);
                    return;
                }

                if self.library_clips.is_empty() {
                    let t = tr(self.lang);
                    render_empty_library_steps(
                        ui,
                        &self.active_config.hotkey,
                        t.empty_step1_title,
                        t.empty_step1_desc,
                        t.empty_step2_title,
                        t.empty_step2_desc,
                        t.empty_step3_title,
                        t.empty_step3_desc,
                    );
                    return;
                }

                // Recompute filtered clip indices & byte total ONLY when library revision,
                // selected game filter, or search query actually changed (zero per-frame allocs).
                if self.filtered_cache_rev != self.library_revision
                    || self.filtered_cache_game != self.selected_game_filter
                    || self.filtered_cache_query != self.search_query
                {
                    let query_lower = self.search_query.trim().to_lowercase();
                    self.filtered_indices_cache.clear();
                    let mut total_bytes: u64 = 0;
                    for (idx, c) in self.library_clips.iter().enumerate() {
                        if let Some(ref game) = self.selected_game_filter {
                            if !c.game_name.eq_ignore_ascii_case(game) {
                                continue;
                            }
                        }
                        if !query_lower.is_empty() {
                            let in_name = c.filename.to_lowercase().contains(&query_lower);
                            let in_game = c.game_name.to_lowercase().contains(&query_lower);
                            let in_date = c.timestamp_label.to_lowercase().contains(&query_lower);
                            let in_note = self
                                .clip_notes
                                .get(&c.path)
                                .is_some_and(|n| n.to_lowercase().contains(&query_lower));
                            if !in_name && !in_game && !in_date && !in_note {
                                continue;
                            }
                        }
                        self.filtered_indices_cache.push(idx);
                        total_bytes += c.size_bytes;
                    }
                    self.filtered_bytes_cache = total_bytes;
                    self.filtered_cache_rev = self.library_revision;
                    self.filtered_cache_game = self.selected_game_filter.clone();
                    self.filtered_cache_query.clear();
                    self.filtered_cache_query.push_str(&self.search_query);
                }

                if self.filtered_indices_cache.is_empty() {
                    let t = tr(self.lang);
                    let top_pad = ((ui.available_height() - 120.0) * 0.35).max(32.0);
                    ui.add_space(top_pad);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(t.lib_not_found_title)
                                .family(semibold_family())
                                .size(16.0)
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(t.lib_not_found_desc)
                                .size(12.5)
                                .color(TEXT_SECONDARY),
                        );
                        ui.add_space(12.0);
                        let btn = egui::Button::new(
                            RichText::new(t.lib_reset_filters).size(12.0).color(TEXT_PRIMARY),
                        )
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(7));
                        if ui.add(btn).clicked() {
                            self.search_query.clear();
                            self.selected_game_filter = None;
                        }
                    });
                    return;
                }

                // Header strip above the grid
                let t = tr(self.lang);
                let header_title = self
                    .selected_game_filter
                    .as_deref()
                    .unwrap_or(t.lib_all_clips);
                let filtered_count = self.filtered_indices_cache.len();
                let filtered_bytes = self.filtered_bytes_cache;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(header_title)
                            .family(semibold_family())
                            .size(16.5)
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "{} • {}",
                            filtered_count,
                            format_bytes_human_lang(self.lang, filtered_bytes)
                        ))
                        .monospace()
                        .size(11.5)
                        .color(TEXT_MUTED),
                    );
                });
                ui.add_space(12.0);

                // Responsive 16:9 Thumbnail Grid (strictly uniform card width across 2-3 columns)
                let mut open_clip_idx: Option<usize> = None;
                let mut edit_clip_idx: Option<usize> = None;
                let mut compress_clip_idx: Option<usize> = None;
                let mut copy_path_req: Option<PathBuf> = None;
                let mut reveal_path_req: Option<PathBuf> = None;
                let mut delete_path_req: Option<PathBuf> = None;

                egui::ScrollArea::vertical()
                    .id_salt("clips_grid_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let avail_w = (ui.available_width() - 4.0).max(260.0);
                        let gap = 14.0;
                        let cols: usize = if avail_w >= 820.0 {
                            3
                        } else if avail_w >= 500.0 {
                            2
                        } else {
                            1
                        };
                        let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();

                        let track_lru_touches =
                            self.thumb_textures.len() >= MAX_CACHED_THUMB_TEXTURES;
                        let mut touched_thumbs: Vec<PathBuf> = Vec::new();
                        let total_filtered = self.filtered_indices_cache.len();
                        let mut row_start = 0usize;
                        while row_start < total_filtered {
                            let row_end = (row_start + cols).min(total_filtered);
                            let row = &self.filtered_indices_cache[row_start..row_end];
                            let row_has_note = row.iter().any(|&idx| {
                                self.clip_notes.get(&self.library_clips[idx].path).is_some()
                            });
                            let footer_h = if row_has_note { 70.0 } else { 54.0 };
                            let row_h = (card_w * 9.0 / 16.0).round() + footer_h;
                            let row_rect = Rect::from_min_size(
                                ui.cursor().min,
                                Vec2::new(avail_w, row_h),
                            );
                            // Only request/touch thumbnails for rows in or 1-row adjacent to the
                            // visible scroll viewport so large libraries stay strictly <= 64 textures.
                            let row_near_viewport =
                                ui.clip_rect().expand(row_h).intersects(row_rect);

                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = gap;
                                for &clip_idx in row {
                                    let clip = &self.library_clips[clip_idx];
                                    if self.window_visible && row_near_viewport {
                                        if self.thumb_textures.contains_key(&clip.path) {
                                            if track_lru_touches {
                                                touched_thumbs.push(clip.path.clone());
                                            }
                                        } else {
                                            if let Some(ref mut ts) = self.thumb_service {
                                                ts.request(
                                                    clip.path.clone(),
                                                    clip.size_bytes,
                                                    clip.modified,
                                                );
                                            }
                                        }
                                    }

                                    let thumb_tex = self.thumb_textures.get(&clip.path);
                                    let clip_note = self.clip_notes.get(&clip.path);
                                    let is_copied = self
                                        .copied_clip_feedback
                                        .as_ref()
                                        .is_some_and(|(p, t)| {
                                            p == &clip.path && t.elapsed() < Duration::from_secs(2)
                                        });

                                    let card_action = ui
                                        .allocate_ui_with_layout(
                                            Vec2::new(card_w, row_h),
                                            Layout::top_down(Align::LEFT),
                                            |ui| {
                                                ui.set_min_width(card_w);
                                                ui.set_max_width(card_w);
                                                render_clip_card(
                                                    ui, clip, clip_note, card_w, thumb_tex,
                                                    is_copied, self.lang,
                                                )
                                            },
                                        )
                                        .inner;
                                    match card_action {
                                        ClipCardAction::None => {}
                                        ClipCardAction::OpenPreview => {
                                            open_clip_idx = Some(clip_idx);
                                        }
                                        ClipCardAction::Edit => {
                                            edit_clip_idx = Some(clip_idx);
                                        }
                                        ClipCardAction::Compress => {
                                            compress_clip_idx = Some(clip_idx);
                                        }
                                        ClipCardAction::Copy => {
                                            copy_path_req = Some(clip.path.clone());
                                        }
                                        ClipCardAction::Reveal => {
                                            reveal_path_req = Some(clip.path.clone());
                                        }
                                        ClipCardAction::Delete => {
                                            delete_path_req = Some(clip.path.clone());
                                        }
                                    }
                                }
                            });
                            ui.add_space(gap);
                            row_start = row_end;
                        }
                        for p in touched_thumbs {
                            self.touch_thumb_lru(&p);
                        }
                    });

                if let Some(idx) = open_clip_idx {
                    let clip = self.library_clips[idx].clone();
                    self.open_preview(clip);
                } else if let Some(idx) = edit_clip_idx {
                    let clip = self.library_clips[idx].clone();
                    self.open_clip_edit_modal(clip, false);
                } else if let Some(idx) = compress_clip_idx {
                    let clip = self.library_clips[idx].clone();
                    self.open_compress_modal(clip, 0, 0, true, None);
                } else if let Some(path) = copy_path_req {
                    self.copy_clip(&path);
                } else if let Some(path) = reveal_path_req {
                    reveal_file_in_explorer(&path);
                } else if let Some(path) = delete_path_req {
                    self.delete_clip(&path);
                }
            });
    }

    fn render_status_warnings(&self, ui: &mut egui::Ui, status: &replay_core::EngineStatus) {
        if !self.hotkey_conflicts.is_empty() {
            Frame::new()
                .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 22))
                .stroke(Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(245, 158, 11, 95),
                ))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    for (action_name, hk) in &self.hotkey_conflicts {
                        ui.label(
                            RichText::new(format!(
                                "Горячая клавиша {hk} ({action_name}) занята другой программой — переназначьте в разделе «Настройки»"
                            ))
                            .size(11.5)
                            .color(Color32::from_rgb(252, 211, 77)),
                        );
                    }
                });
            ui.add_space(10.0);
        }

        if let Some(ref warn_msg) = status.capture_warning {
            Frame::new()
                .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 22))
                .stroke(Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(245, 158, 11, 95),
                ))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new(warn_msg)
                            .size(11.5)
                            .color(Color32::from_rgb(252, 211, 77)),
                    );
                });
            ui.add_space(10.0);
        }

        if let Some(ref err) = status.last_error {
            Frame::new()
                .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 22))
                .stroke(Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(239, 68, 68, 95),
                ))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new(format!("Ошибка движка: {err}"))
                            .size(11.5)
                            .color(Color32::from_rgb(248, 113, 113)),
                    );
                });
            ui.add_space(10.0);
        }
    }

    fn render_preview_player(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // Keyboard shortcuts for preview: Esc = Close modal / Exit trim / Back, Space = Play/Pause
        let wants_kb = ui.ctx().egui_wants_keyboard_input();
        let no_modal_open = self.compress_modal.is_none() && self.clip_edit_modal.is_none();
        if !wants_kb && no_modal_open && ui.input(|i| i.key_pressed(Key::Escape)) {
            if let Some(ref mut active) = self.active_preview {
                if active.trim_enabled {
                    active.trim_enabled = false;
                    active.confirm_replace_original = false;
                    active.active_trim_drag = None;
                } else {
                    self.close_preview();
                    return;
                }
            }
        }
        if !wants_kb && no_modal_open && ui.input(|i| i.key_pressed(Key::Space)) {
            if let Some(ref mut active) = self.active_preview {
                active.toggle_play();
            }
        }

        // Pull at most one due frame from the bounded 3-frame lookahead queue and recycle its
        // RGBA buffer immediately after uploading into the reused `egui::TextureHandle`.
        let primary_down = ui.input(|i| i.pointer.primary_down());
        let (clip_dur, snap, trim_enabled) = {
            let Some(ref mut active) = self.active_preview else {
                return;
            };
            // Safety guard: if mouse was released outside the window during scrubbing, finish cleanly.
            if active.scrubbing_timeline && !primary_down {
                let target = active.scrub_pos;
                active.active_trim_drag = None;
                active.end_scrub(target);
            }
            let snap = active.player.snapshot();
            let steady_playing = snap.playing
                && !snap.finished
                && !active.scrubbing_timeline
                && snap.playback_speed >= 0.5
                && active.active_trim_drag.is_none();
            if steady_playing && !active.interop_health.was_playing {
                active.interop_health.note_transport_change();
            }
            active.interop_health.was_playing = steady_playing;

            let monitor_interop = steady_playing
                && self.active_config.preview_zero_copy == PreviewZeroCopyMode::Auto
                && !self.zero_copy_auto_disabled
                && active.using_zero_copy
                && active.interop_health.last_transport_change.elapsed()
                    >= Duration::from_millis(800);
            if !monitor_interop {
                active.interop_health.reset_window();
            } else if active.interop_health.window_start.is_none() {
                active.interop_health.window_start = Some(Instant::now());
            }

            if snap.playing {
                if let Some(prev) = active.telemetry.last_paint {
                    let paint_ms = prev.elapsed().as_secs_f32() * 1000.0;
                    if active.telemetry.paint_intervals_ms.len() < 1024 {
                        active.telemetry.paint_intervals_ms.push(paint_ms);
                    }
                    if monitor_interop && paint_ms > active.interop_health.max_paint_ms {
                        active.interop_health.max_paint_ms = paint_ms;
                    }
                }
                active.telemetry.last_paint = Some(Instant::now());
            } else {
                active.telemetry.last_paint = None;
            }
            if let Some(pframe) = active
                .player
                .drain_latest_frame(snap.position_secs, snap.playing && !active.scrubbing_timeline)
            {
                match pframe.payload {
                    PreviewFramePayload::SharedVram(lease) => {
                        let t_tex = Instant::now();
                        let gl_opt = frame.gl().cloned();
                        let zc_res = match gl_opt {
                            Some(ref gl) => self.zero_copy_presenter.present_lease_in_eframe(
                                gl,
                                &lease,
                                |native_tex| frame.register_native_glow_texture(native_tex),
                            ),
                            None => Err(anyhow::anyhow!("eframe::Frame::gl() unavailable")),
                        };
                        drop(lease);
                        let tex_ms = t_tex.elapsed().as_secs_f32() * 1000.0;

                        match zc_res {
                            Ok(Some((tex_id, size_vec))) => {
                                active.display_tex_info = Some((tex_id, size_vec));
                                active.using_zero_copy = true;
                                if active.telemetry.color_image_ms.len() < 1024 {
                                    active.telemetry.color_image_ms.push(0.0);
                                    active.telemetry.tex_set_ms.push(tex_ms);
                                }
                                active.telemetry.uploaded_frames += 1;
                                if monitor_interop {
                                    active.interop_health.uploaded += 1;
                                    active.interop_health.tex_set_ms_sum += tex_ms as f64;
                                    active.interop_health.tex_set_samples += 1;
                                }
                            }
                            Ok(None) => {
                                // Stale generation lease after clip switch or resize — ignore safely.
                            }
                            Err(err) => {
                                self.zero_copy_presenter.log_fallback_once(&err);
                                active.using_zero_copy = false;
                                active.player.disable_zero_copy_fallback();
                            }
                        }
                    }
                    PreviewFramePayload::CpuRgba(rgba) => {
                        active.using_zero_copy = false;
                        let t_ci = Instant::now();
                        let img = egui::ColorImage::from_rgba_unmultiplied(
                            [pframe.width as usize, pframe.height as usize],
                            &rgba,
                        );
                        let ci_ms = t_ci.elapsed().as_secs_f32() * 1000.0;
                        // Return the pixel buffer back to the decoder's zero-alloc pool immediately.
                        active.player.recycle_buffer(rgba);

                        let t_tex = Instant::now();
                        if let Some(ref mut tex) = active.texture {
                            tex.set(img, egui::TextureOptions::LINEAR);
                        } else {
                            active.texture = Some(ui.ctx().load_texture(
                                "video_preview_frame",
                                img,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                        if let Some(ref tex) = active.texture {
                            active.display_tex_info = Some((tex.id(), tex.size_vec2()));
                        }
                        let tex_ms = t_tex.elapsed().as_secs_f32() * 1000.0;

                        if active.telemetry.color_image_ms.len() < 1024 {
                            active.telemetry.color_image_ms.push(ci_ms);
                            active.telemetry.tex_set_ms.push(tex_ms);
                        }
                        active.telemetry.uploaded_frames += 1;
                    }
                }
            }

            if monitor_interop {
                if let Some(reason) = active.interop_health.evaluate_and_maybe_reset() {
                    warn!(
                        reason = %reason,
                        "Auto-detected slow/stalled WGL_NV_DX_interop2 preview; seamlessly falling back to 3-slot CPU staging_ring for this session"
                    );
                    active.using_zero_copy = false;
                    active.player.disable_zero_copy_fallback();
                    self.zero_copy_auto_disabled = true;
                    self.zero_copy_presenter.mark_slots_stale();
                    active.interop_health.reset_window();
                }
            }
            if snap.playing && active.telemetry.last_log.elapsed() >= Duration::from_secs(3) {
                let perf = active.player.take_perf_window();
                let (p_avg, p_p95, p_max) =
                    UiPreviewTelemetry::summarize(&active.telemetry.paint_intervals_ms);
                let (ci_avg, ci_p95, ci_max) =
                    UiPreviewTelemetry::summarize(&active.telemetry.color_image_ms);
                let (tx_avg, tx_p95, tx_max) =
                    UiPreviewTelemetry::summarize(&active.telemetry.tex_set_ms);
                info!(
                    zero_copy = perf.zero_copy_active,
                    hw_decode = perf.hw_decode_active,
                    gpu_convert = perf.gpu_convert_active,
                    src_res = format_args!("{}x{}", perf.src_width, perf.src_height),
                    out_res = format_args!("{}x{}", perf.out_width, perf.out_height),
                    uploaded = active.telemetry.uploaded_frames,
                    dropped_late = perf.dropped_late,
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
                    tex_set_ms = format_args!("avg={tx_avg:.2} p95={tx_p95:.2} max={tx_max:.2}"),
                    paint_interval_ms = format_args!("avg={p_avg:.2} p95={p_p95:.2} max={p_max:.2}"),
                    av_drift_ms = format_args!(
                        "avg={:+.1} max_abs={:.1}",
                        perf.av_drift_avg_ms, perf.av_drift_max_abs_ms
                    ),
                    "Preview UI telemetry"
                );
                active.telemetry.paint_intervals_ms.clear();
                active.telemetry.color_image_ms.clear();
                active.telemetry.tex_set_ms.clear();
                active.telemetry.uploaded_frames = 0;
                active.telemetry.last_log = Instant::now();
            }
            let total_dur = snap.duration_secs.max(active.clip.duration_secs).max(0.5);
            if active.trim_out <= 0.5 || active.trim_out > total_dur {
                active.trim_out = total_dur;
            }
            if active.trim_in > active.trim_out - 0.5 {
                active.trim_in = (active.trim_out - 0.5).max(0.0);
            }
            // Loop cleanly inside [trim_in, trim_out] while previewing an active cut.
            if active.trim_enabled
                && snap.playing
                && active.trim_out < total_dur - 0.05
                && snap.position_secs >= active.trim_out
            {
                let target = active.trim_in;
                active.seek(target);
            }
            (active.clip.duration_secs, snap, active.trim_enabled)
        };

        let mut close_now = false;
        let mut delete_now = false;
        let mut copy_now = false;
        let mut edit_now = false;
        let mut open_compress_now = false;
        let mut save_frame_now = false;
        let mut reveal_now = false;
        let mut external_now = false;
        let mut trim_save_req: Option<(f64, f64, bool)> = None;
        let job_busy = self.clip_job.is_some();
        let saving_frame = self
            .active_preview
            .as_ref()
            .is_some_and(|a| a.saving_frame);

        let t = tr(self.lang);
        // Top preview header bar (reads `&active.clip` in-place with zero per-frame String/PathBuf clones)
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;

            if mini_icon_button(ui, MiniIcon::Back, t.player_back_tip).clicked() {
                close_now = true;
            }
            let back_lbl = ui.add(
                egui::Label::new(
                    RichText::new(t.player_back)
                        .family(semibold_family())
                        .size(12.0)
                        .color(TEXT_PRIMARY),
                )
                .sense(Sense::click()),
            );
            if back_lbl.on_hover_text(t.player_back_tip).clicked() {
                close_now = true;
            }

            let is_copied = self.active_preview.as_ref().is_some_and(|a| {
                self.copied_clip_feedback
                    .as_ref()
                    .is_some_and(|(p, t)| p == &a.clip.path && t.elapsed() < Duration::from_secs(2))
            });

            if let Some(ref active) = self.active_preview {
                draw_game_pill(ui, &active.clip.game_name);
                let note_opt = self.clip_notes.get(&active.clip.path);

                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(&active.clip.filename)
                            .family(semibold_family())
                            .size(13.0)
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(&active.header_meta_line)
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );
                    if let Some(note_text) = note_opt {
                        ui.label(
                            RichText::new(truncate_chars(note_text, 64))
                                .size(11.0)
                                .color(Color32::from_rgb(208, 213, 224)),
                        )
                        .on_hover_text(note_text);
                    }
                });
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;

                if mini_icon_button(ui, MiniIcon::Trash, t.card_delete_tip).clicked() {
                    delete_now = true;
                }
                if mini_icon_button(ui, MiniIcon::Folder, t.card_reveal_tip).clicked() {
                    reveal_now = true;
                }
                if mini_icon_button(ui, MiniIcon::External, t.player_open_external).clicked() {
                    external_now = true;
                }
                if mini_icon_button(ui, MiniIcon::Edit, t.card_edit_tip).clicked() {
                    edit_now = true;
                }

                let copy_lbl = if is_copied {
                    t.card_copied
                } else {
                    t.player_copy
                };
                let copy_fill = if is_copied {
                    Color32::from_rgba_unmultiplied(34, 197, 94, 34)
                } else {
                    ACCENT_BRAND
                };
                let copy_btn = egui::Button::new(
                    RichText::new(copy_lbl)
                        .family(semibold_family())
                        .size(12.0)
                        .color(Color32::WHITE),
                )
                .fill(copy_fill)
                .corner_radius(CornerRadius::same(7))
                .min_size(Vec2::new(98.0, 28.0));
                if ui.add(copy_btn).on_hover_text(t.card_copy_tip).clicked() {
                    copy_now = true;
                }

                // Save current frame as full-resolution PNG
                if ui
                    .add_enabled_ui(!saving_frame, |ui| {
                        preview_toolbar_button(
                            ui,
                            MiniIcon::Camera,
                            if saving_frame {
                                "PNG..."
                            } else {
                                t.player_save_png
                            },
                            false,
                            t.player_save_png_tip,
                        )
                    })
                    .inner
                    .clicked()
                {
                    save_frame_now = true;
                }

                // Compress Clip button
                if preview_toolbar_button(
                    ui,
                    MiniIcon::Compress,
                    t.player_compress,
                    false,
                    t.player_compress_tip,
                )
                .clicked()
                {
                    open_compress_now = true;
                }

                // Trim Clip button (toggles In/Out handles on timeline)
                if preview_toolbar_button(
                    ui,
                    MiniIcon::Scissors {
                        active: trim_enabled,
                    },
                    t.player_trim_btn,
                    trim_enabled,
                    t.player_trim_tip,
                )
                .clicked()
                {
                    if let Some(ref mut active) = self.active_preview {
                        let dur = snap.duration_secs.max(active.clip.duration_secs).max(0.5);
                        active.trim_enabled = !active.trim_enabled;
                        active.confirm_replace_original = false;
                        active.active_trim_drag = None;
                        if active.trim_enabled
                            && (active.trim_out <= active.trim_in + 0.5 || active.trim_out > dur)
                        {
                            active.trim_in = 0.0;
                            active.trim_out = dur;
                        }
                    }
                }
            });
        });

        ui.add_space(10.0);

        // Video stage (reserving extra height when Trim timeline + action row are open)
        let controls_reserve = if trim_enabled { 142.0 } else { 70.0 };
        let stage_h = (ui.available_height() - controls_reserve).max(170.0);
        let stage_w = ui.available_width();
        let (stage_rect, stage_resp) =
            ui.allocate_exact_size(Vec2::new(stage_w, stage_h), Sense::click());

        let p = ui.painter();
        p.rect_filled(stage_rect, CornerRadius::same(10), Color32::from_rgb(8, 9, 12));
        p.rect_stroke(
            stage_rect,
            CornerRadius::same(10),
            Stroke::new(1.0, BORDER_SUBTLE),
            StrokeKind::Inside,
        );

        if let Some(ref err_msg) = snap.error {
            p.text(
                stage_rect.center(),
                Align2::CENTER_CENTER,
                err_msg,
                FontId::proportional(13.0),
                Color32::from_rgb(248, 113, 113),
            );
        } else if let Some(ref active) = self.active_preview {
            if let Some((tex_id, tex_size)) = active.display_tex_info {
                let ppp = ui.ctx().pixels_per_point().max(1.0);
                let aspect = (tex_size.x / tex_size.y.max(1.0)).max(0.2);
                let inner = stage_rect.shrink(4.0);
                let raw_w = if inner.width() / inner.height().max(1.0) > aspect {
                    inner.height() * aspect
                } else {
                    inner.width()
                };
                // Snap fitted dimensions to exact even physical monitor pixels (`pixels_per_point`)
                // while preserving aspect ratio without cropping and rendering via LINEAR filtering.
                let fit_w_phys = ((raw_w * ppp).round().max(2.0) as u32) & !1;
                let fit_w = fit_w_phys as f32 / ppp;
                let fit_h_phys = (((fit_w_phys as f32 / aspect).round())
                    .min((inner.height() * ppp).floor())
                    .max(2.0) as u32)
                    & !1;
                let fit_h = fit_h_phys as f32 / ppp;
                let left = ((inner.center().x - fit_w * 0.5) * ppp).round() / ppp;
                let top = ((inner.center().y - fit_h * 0.5) * ppp).round() / ppp;
                let vid_rect = Rect::from_min_size(Pos2::new(left, top), Vec2::new(fit_w, fit_h));
                p.image(
                    tex_id,
                    vid_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                p.text(
                    stage_rect.center(),
                    Align2::CENTER_CENTER,
                    "Загрузка видео...",
                    FontId::proportional(13.0),
                    TEXT_MUTED,
                );
            }

            if !snap.playing {
                let c = stage_rect.center();
                p.circle_filled(c, 28.0, Color32::from_rgba_unmultiplied(14, 15, 19, 185));
                p.circle_stroke(c, 28.0, Stroke::new(1.5, ACCENT_BRAND));
                let tri = vec![
                    Pos2::new(c.x - 7.0, c.y - 10.5),
                    Pos2::new(c.x + 11.5, c.y),
                    Pos2::new(c.x - 7.0, c.y + 10.5),
                ];
                p.add(Shape::convex_polygon(tri, Color32::WHITE, Stroke::NONE));
            }
        }

        if stage_resp.clicked() {
            if let Some(ref mut active) = self.active_preview {
                active.toggle_play();
            }
        }

        ui.add_space(10.0);

        // Bottom player controls bar (Trim timeline when active + Play/Pause + Seek + Speed + Audio)
        Frame::new()
            .fill(BG_SUBBAR)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let total_dur = snap.duration_secs.max(clip_dur).max(0.5);
                let mut pos = self
                    .active_preview
                    .as_ref()
                    .filter(|a| a.scrubbing_timeline)
                    .map(|a| a.scrub_pos)
                    .unwrap_or(snap.position_secs)
                    .clamp(0.0, total_dur);

                if trim_enabled {
                    // Interactive Trim In/Out range bar overlaid on timeline with audio waveform
                    if let Some(ref mut active) = self.active_preview {
                        let track_w = ui.available_width();
                        let (track_rect, track_resp) =
                            ui.allocate_exact_size(Vec2::new(track_w, 34.0), Sense::click_and_drag());
                        let pad_x = 6.0;
                        let inner_left = track_rect.left() + pad_x;
                        let inner_w = (track_rect.width() - pad_x * 2.0).max(20.0);
                        let time_to_x =
                            |t: f64| inner_left + ((t / total_dur).clamp(0.0, 1.0) as f32) * inner_w;
                        let x_to_time =
                            |x: f32| (((x - inner_left) / inner_w).clamp(0.0, 1.0) as f64) * total_dur;

                        let in_x = time_to_x(active.trim_in);
                        let out_x = time_to_x(active.trim_out);

                        if track_resp.drag_started() {
                            if let Some(pointer) = track_resp.interact_pointer_pos() {
                                let d_in = (pointer.x - in_x).abs();
                                let d_out = (pointer.x - out_x).abs();
                                if d_in <= 14.0 && d_in <= d_out {
                                    active.active_trim_drag = Some(TrimHandle::In);
                                    let clamped =
                                        x_to_time(pointer.x).clamp(0.0, (active.trim_out - 0.5).max(0.0));
                                    active.trim_in = clamped;
                                    pos = clamped;
                                    active.begin_scrub(clamped);
                                } else if d_out <= 14.0 {
                                    active.active_trim_drag = Some(TrimHandle::Out);
                                    let clamped = x_to_time(pointer.x)
                                        .clamp((active.trim_in + 0.5).min(total_dur), total_dur);
                                    active.trim_out = clamped;
                                    pos = clamped;
                                    active.begin_scrub(clamped);
                                } else {
                                    active.active_trim_drag = None;
                                    let t = x_to_time(pointer.x);
                                    pos = t;
                                    active.begin_scrub(t);
                                }
                            }
                        } else if track_resp.dragged() {
                            if let Some(pointer) = track_resp.interact_pointer_pos() {
                                let t = x_to_time(pointer.x);
                                match active.active_trim_drag {
                                    Some(TrimHandle::In) => {
                                        let clamped = t.clamp(0.0, (active.trim_out - 0.5).max(0.0));
                                        active.trim_in = clamped;
                                        pos = clamped;
                                        active.scrub_to_debounced(clamped);
                                    }
                                    Some(TrimHandle::Out) => {
                                        let clamped =
                                            t.clamp((active.trim_in + 0.5).min(total_dur), total_dur);
                                        active.trim_out = clamped;
                                        pos = clamped;
                                        active.scrub_to_debounced(clamped);
                                    }
                                    None => {
                                        pos = t;
                                        active.scrub_to_debounced(t);
                                    }
                                }
                            }
                        } else if track_resp.clicked() {
                            if let Some(pointer) = track_resp.interact_pointer_pos() {
                                let t = x_to_time(pointer.x);
                                pos = t;
                                active.seek(t);
                            }
                        }

                        if track_resp.drag_stopped() {
                            active.active_trim_drag = None;
                            if active.scrubbing_timeline {
                                let final_pos = active.scrub_pos;
                                active.end_scrub(final_pos);
                            }
                        }

                        // Paint trim track with waveform bars, dimmed edges, active range, handles, and playhead
                        let tp = ui.painter();
                        let rail = track_rect.shrink2(Vec2::new(0.0, 2.0));
                        tp.rect_filled(rail, CornerRadius::same(5), BG_BASE);

                        let wf_guard = active.waveform.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(ref peaks) = *wf_guard {
                            paint_waveform_bars(
                                tp,
                                Rect::from_min_max(
                                    Pos2::new(inner_left, rail.top() + 3.0),
                                    Pos2::new(inner_left + inner_w, rail.bottom() - 3.0),
                                ),
                                peaks,
                                None,
                                Color32::from_rgba_unmultiplied(255, 165, 140, 115),
                                Color32::from_rgba_unmultiplied(156, 163, 175, 95),
                            );
                        }
                        drop(wf_guard);

                        tp.rect_stroke(
                            rail,
                            CornerRadius::same(5),
                            Stroke::new(1.0, BORDER_SUBTLE),
                            StrokeKind::Inside,
                        );

                        let in_x = time_to_x(active.trim_in);
                        let out_x = time_to_x(active.trim_out);
                        let pos_x = time_to_x(pos);

                        // Dimmed left & right unselected regions
                        if in_x > rail.left() + 1.0 {
                            tp.rect_filled(
                                Rect::from_min_max(rail.min, Pos2::new(in_x, rail.bottom())),
                                CornerRadius {
                                    nw: 5,
                                    sw: 5,
                                    ne: 0,
                                    se: 0,
                                },
                                Color32::from_rgba_unmultiplied(6, 7, 10, 175),
                            );
                        }
                        if out_x < rail.right() - 1.0 {
                            tp.rect_filled(
                                Rect::from_min_max(Pos2::new(out_x, rail.top()), rail.max),
                                CornerRadius {
                                    nw: 0,
                                    sw: 0,
                                    ne: 5,
                                    se: 5,
                                },
                                Color32::from_rgba_unmultiplied(6, 7, 10, 175),
                            );
                        }

                        // Highlighted selected span
                        let sel_rect = Rect::from_min_max(
                            Pos2::new(in_x, rail.top()),
                            Pos2::new(out_x, rail.bottom()),
                        );
                        tp.rect_filled(
                            sel_rect,
                            CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(255, 77, 46, 36),
                        );
                        tp.line_segment(
                            [Pos2::new(in_x, rail.top() + 1.0), Pos2::new(out_x, rail.top() + 1.0)],
                            Stroke::new(2.0, ACCENT_BRAND),
                        );
                        tp.line_segment(
                            [
                                Pos2::new(in_x, rail.bottom() - 1.0),
                                Pos2::new(out_x, rail.bottom() - 1.0),
                            ],
                            Stroke::new(2.0, ACCENT_BRAND),
                        );

                        // Playhead line
                        tp.line_segment(
                            [Pos2::new(pos_x, rail.top()), Pos2::new(pos_x, rail.bottom())],
                            Stroke::new(2.0, Color32::WHITE),
                        );

                        // Draggable In / Out pill handles
                        for (hx, is_active) in [
                            (in_x, active.active_trim_drag == Some(TrimHandle::In)),
                            (out_x, active.active_trim_drag == Some(TrimHandle::Out)),
                        ] {
                            let hrect = Rect::from_center_size(
                                Pos2::new(hx, track_rect.center().y),
                                Vec2::new(10.0, track_rect.height()),
                            );
                            tp.rect_filled(
                                hrect,
                                CornerRadius::same(4),
                                if is_active {
                                    Color32::from_rgb(255, 110, 82)
                                } else {
                                    ACCENT_BRAND
                                },
                            );
                            // Crisp center grip line
                            tp.line_segment(
                                [
                                    Pos2::new(hx, hrect.center().y - 5.0),
                                    Pos2::new(hx, hrect.center().y + 5.0),
                                ],
                                Stroke::new(1.5, Color32::WHITE),
                            );
                        }

                        ui.add_space(6.0);

                        // Trim action row: live cut duration + Save As New / Replace Original / Cancel
                        let trim_dur = (active.trim_out - active.trim_in).max(0.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                RichText::new(format!(
                                    "In {}  •  Out {}  •  Вырезка: {}",
                                    format_clip_duration_tenths(active.trim_in),
                                    format_clip_duration_tenths(active.trim_out),
                                    format_clip_duration_tenths(trim_dur),
                                ))
                                .monospace()
                                .size(11.5)
                                .color(TEXT_PRIMARY),
                            );

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;

                                if active.confirm_replace_original {
                                    let no_btn = egui::Button::new(
                                        RichText::new("Нет").size(11.5).color(TEXT_SECONDARY),
                                    )
                                    .fill(BG_ELEVATED)
                                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(50.0, 25.0));
                                    if ui.add(no_btn).clicked() {
                                        active.confirm_replace_original = false;
                                    }

                                    let yes_btn = egui::Button::new(
                                        RichText::new("Да, заменить")
                                            .family(semibold_family())
                                            .size(11.5)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(ACCENT_RED)
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(98.0, 25.0));
                                    if ui.add_enabled(!job_busy, yes_btn).clicked() {
                                        trim_save_req = Some((active.trim_in, active.trim_out, true));
                                    }

                                    ui.label(
                                        RichText::new("Заменить оригинал?")
                                            .size(11.5)
                                            .color(ACCENT_AMBER),
                                    );
                                } else {
                                    let cancel_btn = egui::Button::new(
                                        RichText::new("Отмена").size(11.5).color(TEXT_SECONDARY),
                                    )
                                    .fill(BG_ELEVATED)
                                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(66.0, 25.0));
                                    if ui.add(cancel_btn).clicked() {
                                        active.trim_enabled = false;
                                        active.confirm_replace_original = false;
                                        active.active_trim_drag = None;
                                    }

                                    let replace_btn = egui::Button::new(
                                        RichText::new("Заменить оригинал")
                                            .size(11.5)
                                            .color(TEXT_PRIMARY),
                                    )
                                    .fill(BG_ELEVATED)
                                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(124.0, 25.0));
                                    if ui
                                        .add_enabled(!job_busy && trim_dur >= 0.5, replace_btn)
                                        .on_hover_text("Заменит исходный файл обрезанной версией")
                                        .clicked()
                                    {
                                        active.confirm_replace_original = true;
                                    }

                                    let save_new_btn = egui::Button::new(
                                        RichText::new("Сохранить как новый")
                                            .family(semibold_family())
                                            .size(11.5)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(ACCENT_BRAND)
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(140.0, 25.0));
                                    if ui
                                        .add_enabled(!job_busy && trim_dur >= 0.5, save_new_btn)
                                        .on_hover_text("Сохранит рядом файл *_trim.mp4 без потери качества")
                                        .clicked()
                                    {
                                        trim_save_req =
                                            Some((active.trim_in, active.trim_out, false));
                                    }
                                }
                            });
                        });

                        ui.add_space(6.0);
                    }
                }

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;

                    let (icon, tip) = if snap.playing {
                        (MiniIcon::Pause, "Пауза (Space)")
                    } else {
                        (MiniIcon::Play, "Воспроизвести (Space)")
                    };
                    if mini_icon_button(ui, icon, tip).clicked() {
                        if let Some(ref mut active) = self.active_preview {
                            active.toggle_play();
                        }
                    }

                    let has_preview_audio = snap.has_audio;
                    let right_controls_w = if has_preview_audio { 294.0 } else { 276.0 };
                    let slider_w = (ui.available_width() - right_controls_w).max(80.0);
                    if !trim_enabled {
                        let (scrub_rect, scrub_resp) = ui.allocate_exact_size(
                            Vec2::new(slider_w, 26.0),
                            Sense::click_and_drag(),
                        );
                        let pointer_to_secs = |pointer: Pos2| {
                            let frac = ((pointer.x - scrub_rect.left())
                                / scrub_rect.width().max(1.0))
                            .clamp(0.0, 1.0) as f64;
                            frac * total_dur
                        };
                        if scrub_resp.drag_started() {
                            if let Some(pointer) = scrub_resp.interact_pointer_pos() {
                                pos = pointer_to_secs(pointer);
                                if let Some(ref mut active) = self.active_preview {
                                    active.begin_scrub(pos);
                                }
                            }
                        } else if scrub_resp.dragged() {
                            if let Some(pointer) = scrub_resp.interact_pointer_pos() {
                                pos = pointer_to_secs(pointer);
                                if let Some(ref mut active) = self.active_preview {
                                    active.scrub_to_debounced(pos);
                                }
                            }
                        } else if scrub_resp.clicked() {
                            if let Some(pointer) = scrub_resp.interact_pointer_pos() {
                                pos = pointer_to_secs(pointer);
                                if let Some(ref mut active) = self.active_preview {
                                    active.seek(pos);
                                }
                            }
                        }
                        if scrub_resp.drag_stopped() {
                            if let Some(ref mut active) = self.active_preview {
                                if active.scrubbing_timeline {
                                    let final_pos = active.scrub_pos;
                                    pos = final_pos;
                                    active.end_scrub(final_pos);
                                }
                            }
                        }
                        if ui.is_rect_visible(scrub_rect) {
                            let sp = ui.painter();
                            let rail = scrub_rect.shrink2(Vec2::new(0.0, 1.0));
                            sp.rect_filled(rail, CornerRadius::same(5), BG_BASE);
                            let frac = (pos / total_dur).clamp(0.0, 1.0) as f32;
                            let play_x = rail.left() + rail.width() * frac;

                            let has_wf = if let Some(ref active) = self.active_preview {
                                let g = active.waveform.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(ref peaks) = *g {
                                    paint_waveform_bars(
                                        sp,
                                        rail.shrink2(Vec2::new(4.0, 3.0)),
                                        peaks,
                                        Some(play_x),
                                        ACCENT_BRAND,
                                        Color32::from_rgba_unmultiplied(156, 163, 175, 85),
                                    );
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            if !has_wf {
                                // Clean horizontal progress line while waveform loads or clip has no audio
                                let mid_y = rail.center().y;
                                let bar_h = 4.0;
                                let full_bar = Rect::from_min_max(
                                    Pos2::new(rail.left() + 6.0, mid_y - bar_h * 0.5),
                                    Pos2::new(rail.right() - 6.0, mid_y + bar_h * 0.5),
                                );
                                sp.rect_filled(full_bar, CornerRadius::same(2), BG_ELEVATED);
                                let fill_x = full_bar.left() + full_bar.width() * frac;
                                if fill_x > full_bar.left() + 1.0 {
                                    sp.rect_filled(
                                        Rect::from_min_max(
                                            full_bar.min,
                                            Pos2::new(fill_x, full_bar.bottom()),
                                        ),
                                        CornerRadius::same(2),
                                        ACCENT_BRAND,
                                    );
                                }
                            }
                            sp.rect_stroke(
                                rail,
                                CornerRadius::same(5),
                                Stroke::new(
                                    1.0,
                                    if scrub_resp.hovered() || scrub_resp.dragged() {
                                        BORDER_HOVER
                                    } else {
                                        BORDER_SUBTLE
                                    },
                                ),
                                StrokeKind::Inside,
                            );
                            sp.line_segment(
                                [Pos2::new(play_x, rail.top() + 1.0), Pos2::new(play_x, rail.bottom() - 1.0)],
                                Stroke::new(2.0, Color32::WHITE),
                            );
                        }
                    } else {
                        ui.style_mut().spacing.slider_width = slider_w;
                        let seek_resp = ui.add(
                            egui::Slider::new(&mut pos, 0.0..=total_dur)
                                .show_value(false)
                                .trailing_fill(true),
                        );
                        if seek_resp.drag_started() {
                            if let Some(ref mut active) = self.active_preview {
                                active.begin_scrub(pos);
                            }
                        } else if seek_resp.dragged() {
                            if let Some(ref mut active) = self.active_preview {
                                active.scrub_to_debounced(pos);
                            }
                        } else if seek_resp.changed() {
                            if let Some(ref mut active) = self.active_preview {
                                active.seek(pos);
                            }
                        }
                        if seek_resp.drag_stopped() {
                            if let Some(ref mut active) = self.active_preview {
                                if active.scrubbing_timeline {
                                    let final_pos = active.scrub_pos;
                                    active.end_scrub(final_pos);
                                }
                            }
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;

                        // Playback speed selector pill (`0.25x` .. `2.0x`)
                        let cur_speed = snap.playback_speed;
                        let speed_label = format_playback_speed(cur_speed);
                        let speed_col = if (cur_speed - 1.0).abs() >= 0.01 {
                            ACCENT_BRAND
                        } else {
                            TEXT_PRIMARY
                        };
                        egui::ComboBox::from_id_salt("preview_speed_combo")
                            .selected_text(
                                RichText::new(speed_label)
                                    .monospace()
                                    .size(11.5)
                                    .color(speed_col),
                            )
                            .width(56.0)
                            .show_ui(ui, |ui| {
                                for preset in [0.25f32, 0.5, 0.75, 1.0, 1.5, 2.0] {
                                    let selected = (cur_speed - preset).abs() < 0.01;
                                    let lbl = format_playback_speed(preset);
                                    if ui.selectable_label(selected, lbl).clicked() {
                                        if let Some(ref mut active) = self.active_preview {
                                            active.set_speed(preset);
                                        }
                                    }
                                }
                            });

                        if has_preview_audio {
                            ui.style_mut().spacing.slider_width = 64.0;
                            let mut vol = if self.preview_muted {
                                0.0
                            } else {
                                self.preview_volume
                            };
                            let vol_resp = ui.add(
                                egui::Slider::new(&mut vol, 0.0..=1.0)
                                    .show_value(false)
                                    .trailing_fill(true),
                            );
                            if vol_resp.changed() {
                                self.preview_volume = vol.clamp(0.0, 1.0);
                                self.preview_muted = vol <= 0.001;
                                if let Some(ref active) = self.active_preview {
                                    active.player.set_volume(self.preview_volume);
                                    active.player.set_muted(self.preview_muted);
                                }
                            }
                            let mute_tip = if self.preview_muted {
                                "Включить звук"
                            } else {
                                "Выключить звук (Mute)"
                            };
                            if mini_icon_button(
                                ui,
                                MiniIcon::Volume {
                                    muted: self.preview_muted,
                                    has_audio: true,
                                },
                                mute_tip,
                            )
                            .clicked()
                            {
                                self.preview_muted = !self.preview_muted;
                                if !self.preview_muted && self.preview_volume <= 0.01 {
                                    self.preview_volume = 0.8;
                                }
                                if let Some(ref active) = self.active_preview {
                                    active.player.set_volume(self.preview_volume);
                                    active.player.set_muted(self.preview_muted);
                                }
                            }
                        } else {
                            let no_audio_tip = "В этом клипе нет аудиодорожки";
                            ui.label(
                                RichText::new("Без звука")
                                    .size(11.0)
                                    .color(Color32::from_rgb(96, 102, 116)),
                            )
                            .on_hover_text(no_audio_tip);
                            let _ = mini_icon_button(
                                ui,
                                MiniIcon::Volume {
                                    muted: true,
                                    has_audio: false,
                                },
                                no_audio_tip,
                            );
                        }

                        ui.label(
                            RichText::new(format!(
                                "{} / {}",
                                format_clip_duration(pos),
                                format_clip_duration(total_dur)
                            ))
                            .monospace()
                            .size(11.5)
                            .color(TEXT_SECONDARY),
                        );
                    });
                });
            });

        if save_frame_now {
            if let Some(path) = self.active_preview.as_ref().map(|a| a.clip.path.clone()) {
                self.start_save_frame_png(path, snap.position_secs);
            }
        }
        if reveal_now {
            if let Some(ref active) = self.active_preview {
                reveal_file_in_explorer(&active.clip.path);
            }
        }
        if external_now {
            if let Some(ref active) = self.active_preview {
                open_file_with_default_app(&active.clip.path);
            }
        }
        if let Some((tin, tout, replace_original)) = trim_save_req {
            if let Some(clip) = self.active_preview.as_ref().map(|a| a.clip.clone()) {
                self.start_trim_job(clip, tin, tout, replace_original);
            }
        } else if edit_now {
            if let Some(clip) = self.active_preview.as_ref().map(|a| a.clip.clone()) {
                self.open_clip_edit_modal(clip, true);
            }
        } else if open_compress_now {
            if let Some((clip, trim_range)) = self.active_preview.as_ref().map(|a| {
                let tr = if a.trim_enabled {
                    Some((a.trim_in, a.trim_out))
                } else {
                    None
                };
                (a.clip.clone(), tr)
            }) {
                self.open_compress_modal(
                    clip,
                    snap.width,
                    snap.height,
                    snap.has_audio,
                    trim_range,
                );
            }
        } else if close_now {
            self.close_preview();
        } else if delete_now {
            if let Some(path) = self.active_preview.as_ref().map(|a| a.clip.path.clone()) {
                self.delete_clip(&path);
            }
        } else if copy_now {
            if let Some(path) = self.active_preview.as_ref().map(|a| a.clip.path.clone()) {
                self.copy_clip(&path);
            }
        }
    }

    fn render_compress_modal(&mut self, ctx: &egui::Context) {
        if self.compress_modal.is_none() {
            return;
        }
        if !ctx.egui_wants_keyboard_input() && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.compress_modal = None;
            return;
        }

        let mut close_modal = false;
        let mut start_compress = false;
        let mut copy_result_path: Option<PathBuf> = None;
        let mut reveal_result_path: Option<PathBuf> = None;
        let mut cancel_job = false;

        let active_compress_progress = self.clip_job.as_mut().and_then(|j| {
            if j.kind == ClipJobKind::Compress {
                let frac = (j.progress_permille.load(Ordering::Relaxed) as f32 / 1000.0)
                    .clamp(0.0, 1.0);
                let eta_snap = j
                    .eta_tracker
                    .as_mut()
                    .and_then(|tr| tr.update(frac as f64, Instant::now()));
                Some((frac, format_compress_progress_label(frac, eta_snap)))
            } else {
                None
            }
        });
        let any_job_busy = self.clip_job.is_some();

        let t = tr(self.lang);
        egui::Window::new(t.modal_compress_title)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .min_width(496.0)
            .max_width(496.0)
            .frame(
                Frame::new()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, BORDER_HOVER))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(16)),
            )
            .show(ctx, |ui| {
                let Some(ref mut modal) = self.compress_modal else {
                    return;
                };

                // Header info line
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(truncate_chars(&modal.clip.filename, 38))
                            .family(semibold_family())
                            .size(13.0)
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} • {}",
                                format_bytes_human(modal.clip.size_bytes),
                                format_clip_duration(modal.clip.duration_secs)
                            ))
                            .monospace()
                            .size(11.0)
                            .color(TEXT_MUTED),
                        );
                    });
                });

                ui.add_space(10.0);

                // 3 Quick Presets
                ui.label(
                    RichText::new("Пресет сжатия")
                        .family(semibold_family())
                        .size(11.5)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(5.0);
                ui.columns(3, |cols| {
                    preset_chip(
                        &mut cols[0],
                        "Минимум потерь",
                        "Высокое • 85%",
                        modal.preset == CompressPreset::High,
                        || {
                            modal.preset = CompressPreset::High;
                            modal.use_target_size = false;
                            modal.quality_pct = 85;
                            modal.finished_output = None;
                        },
                    );
                    preset_chip(
                        &mut cols[1],
                        "Баланс",
                        "Рекомендуется • 65%",
                        modal.preset == CompressPreset::Balanced,
                        || {
                            modal.preset = CompressPreset::Balanced;
                            modal.use_target_size = false;
                            modal.quality_pct = 65;
                            modal.finished_output = None;
                        },
                    );
                    preset_chip(
                        &mut cols[2],
                        "Под Discord",
                        "Сильное • ~10 МБ",
                        modal.preset == CompressPreset::Discord,
                        || {
                            modal.preset = CompressPreset::Discord;
                            modal.use_target_size = true;
                            modal.target_mb = 10;
                            modal.finished_output = None;
                        },
                    );
                });

                ui.add_space(12.0);

                // Manual Mode: Quality/Loss Slider OR Target Size (MB)
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Режим настройки")
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        segmented_container(ui, |ui| {
                            if segment_pill(ui, modal.use_target_size, "Целевой размер").clicked() {
                                modal.use_target_size = true;
                                modal.preset = if modal.target_mb == 10 {
                                    CompressPreset::Discord
                                } else {
                                    CompressPreset::Custom
                                };
                                modal.finished_output = None;
                            }
                            if segment_pill(ui, !modal.use_target_size, "Качество / потеря")
                                .clicked()
                            {
                                modal.use_target_size = false;
                                modal.preset = CompressPreset::Custom;
                                modal.finished_output = None;
                            }
                        });
                    });
                });

                ui.add_space(8.0);

                if !modal.use_target_size {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Качество: {}%", modal.quality_pct))
                                .family(semibold_family())
                                .size(12.0)
                                .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let loss = 100u32.saturating_sub(modal.quality_pct);
                            ui.label(
                                RichText::new(format!("Потеря качества: ~{loss}%"))
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                    });
                    ui.style_mut().spacing.slider_width = ui.available_width();
                    if ui
                        .add(
                            egui::Slider::new(&mut modal.quality_pct, 10..=95)
                                .show_value(false)
                                .trailing_fill(true),
                        )
                        .changed()
                    {
                        modal.preset = match modal.quality_pct {
                            85 => CompressPreset::High,
                            65 => CompressPreset::Balanced,
                            _ => CompressPreset::Custom,
                        };
                        modal.finished_output = None;
                    }
                } else {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        segmented_container(ui, |ui| {
                            for (mb, lbl) in [(10u32, "10 МБ"), (25, "25 МБ"), (50, "50 МБ")] {
                                if segment_pill(ui, modal.target_mb == mb, lbl).clicked() {
                                    modal.target_mb = mb;
                                    modal.preset = if mb == 10 {
                                        CompressPreset::Discord
                                    } else {
                                        CompressPreset::Custom
                                    };
                                    modal.finished_output = None;
                                }
                            }
                        });
                        ui.label(RichText::new("Свой:").size(11.5).color(TEXT_MUTED));
                        let dv = ui.add(
                            egui::DragValue::new(&mut modal.target_mb)
                                .range(2..=2000)
                                .suffix(" МБ")
                                .speed(1.0),
                        );
                        if dv.changed() {
                            modal.preset = CompressPreset::Custom;
                            modal.finished_output = None;
                        }
                    });
                }

                // Optional Trim In/Out toggle
                if modal.trim_available {
                    ui.add_space(10.0);
                    let trim_span = (modal.trim_out - modal.trim_in).max(0.5);
                    let lbl = format!(
                        "Учитывать текущую обрезку In/Out ({} – {}, {})",
                        format_clip_duration_tenths(modal.trim_in),
                        format_clip_duration_tenths(modal.trim_out),
                        format_clip_duration_tenths(trim_span),
                    );
                    if toggle_switch(ui, &mut modal.use_trim_range, &lbl, false).changed() {
                        modal.finished_output = None;
                    }
                }

                // Multi-track Audio Export Balance (shown automatically when clip has >= 2 audio tracks)
                if modal.audio_track_count >= 2 {
                    ui.add_space(10.0);
                    Frame::new()
                        .fill(BG_SUBBAR)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(
                                RichText::new("Баланс звука при экспорте (2 дорожки)")
                                    .family(semibold_family())
                                    .size(11.5)
                                    .color(TEXT_SECONDARY),
                            );
                            ui.add_space(5.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Игра").size(11.5).color(TEXT_PRIMARY));
                                ui.add_space(4.0);
                                let mut game_pct = (modal.game_volume * 100.0).round() as u32;
                                ui.style_mut().spacing.slider_width = 160.0;
                                if ui
                                    .add(
                                        egui::Slider::new(&mut game_pct, 0..=150)
                                            .show_value(false)
                                            .trailing_fill(true),
                                    )
                                    .changed()
                                {
                                    modal.game_volume = game_pct as f32 / 100.0;
                                    modal.finished_output = None;
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!("{game_pct}%"))
                                            .monospace()
                                            .size(11.0)
                                            .color(TEXT_SECONDARY),
                                    );
                                });
                            });
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Микрофон").size(11.5).color(TEXT_PRIMARY));
                                let mut mic_pct = if modal.mic_muted {
                                    0u32
                                } else {
                                    (modal.mic_volume * 100.0).round() as u32
                                };
                                ui.style_mut().spacing.slider_width = 132.0;
                                if ui
                                    .add(
                                        egui::Slider::new(&mut mic_pct, 0..=150)
                                            .show_value(false)
                                            .trailing_fill(true),
                                    )
                                    .changed()
                                {
                                    modal.mic_volume = mic_pct as f32 / 100.0;
                                    modal.mic_muted = mic_pct == 0;
                                    modal.finished_output = None;
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if mini_icon_button(
                                        ui,
                                        MiniIcon::Mic {
                                            muted: modal.mic_muted,
                                        },
                                        if modal.mic_muted {
                                            "Включить микрофон в экспорте"
                                        } else {
                                            "Вырезать микрофон из сжатого клипа"
                                        },
                                    )
                                    .clicked()
                                    {
                                        modal.mic_muted = !modal.mic_muted;
                                        if !modal.mic_muted && modal.mic_volume <= 0.01 {
                                            modal.mic_volume = 1.0;
                                        }
                                        modal.finished_output = None;
                                    }
                                    ui.label(
                                        RichText::new(if modal.mic_muted {
                                            "Выкл".to_string()
                                        } else {
                                            format!("{mic_pct}%")
                                        })
                                        .monospace()
                                        .size(11.0)
                                        .color(if modal.mic_muted {
                                            ACCENT_RED
                                        } else {
                                            TEXT_SECONDARY
                                        }),
                                    );
                                });
                            });
                        });
                }

                // Optional Ultra-Quality CPU SVT-AV1 mode (shown ONLY if ffmpeg with libsvtav1 is installed)
                if detect_ffmpeg_svtav1_path().is_some() {
                    ui.add_space(10.0);
                    if toggle_switch(
                        ui,
                        &mut modal.use_ffmpeg_svtav1,
                        "Ультра-качество (SVT-AV1, CPU)",
                        false,
                    )
                    .on_hover_text(
                        "Использует найденный ffmpeg (libsvtav1) для максимальной чёткости на мегабайт (медленнее аппаратного GPU-сжатия)",
                    )
                    .changed()
                    {
                        modal.finished_output = None;
                    }
                }

                // Live Estimated Output Size card
                ui.add_space(12.0);
                let eff_dur = if modal.trim_available && modal.use_trim_range {
                    (modal.trim_out - modal.trim_in).max(0.5)
                } else {
                    modal.clip.duration_secs.max(0.5)
                };
                let mode = if modal.use_target_size {
                    CompressMode::TargetSizeMb(modal.target_mb.max(2))
                } else {
                    CompressMode::Quality(modal.quality_pct.clamp(10, 95))
                };
                let plan = compute_compress_plan(
                    eff_dur,
                    modal.src_width,
                    modal.src_height,
                    modal.has_audio,
                    mode,
                );
                let orig_mb = modal.clip.size_bytes as f64 / (1024.0 * 1024.0);
                let est_col = if plan.estimated_mb < orig_mb * 0.95 {
                    ACCENT_GREEN
                } else {
                    ACCENT_AMBER
                };

                Frame::new()
                    .fill(BG_SUBBAR)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(12, 9))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Расчётный размер: ~{:.1} МБ", plan.estimated_mb))
                                    .family(semibold_family())
                                    .size(12.5)
                                    .color(est_col),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!("Оригинал: {:.1} МБ", orig_mb))
                                        .monospace()
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                            });
                        });
                        ui.add_space(3.0);
                        let audio_desc = if modal.has_audio {
                            format!("аудио {} кбит/с", plan.audio_bitrate_kbps)
                        } else {
                            "без аудио".to_string()
                        };
                        ui.label(
                            RichText::new(format!(
                                "{}x{} • {:.1} Мбит/с видео • {audio_desc}",
                                plan.out_width,
                                plan.out_height,
                                plan.video_bitrate_bps as f64 / 1_000_000.0,
                            ))
                            .monospace()
                            .size(11.0)
                            .color(TEXT_SECONDARY),
                        );
                    });

                // Output mode: Save as New vs Replace Original (same safe UX as Trim)
                if active_compress_progress.is_none() && modal.finished_output.is_none() {
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Сохранение")
                                .size(12.0)
                                .color(TEXT_SECONDARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            segmented_container(ui, |ui| {
                                if segment_pill(ui, modal.replace_original, "Заменить оригинал")
                                    .on_hover_text(
                                        "Атомарно заменит исходный файл после успешного сжатия (при ошибке оригинал не пострадает)",
                                    )
                                    .clicked()
                                {
                                    modal.replace_original = true;
                                    modal.confirm_replace_original = false;
                                    modal.finished_output = None;
                                }
                                if segment_pill(ui, !modal.replace_original, "Сохранить как новый")
                                    .on_hover_text("Сохранит рядом файл *_compressed.mp4")
                                    .clicked()
                                {
                                    modal.replace_original = false;
                                    modal.confirm_replace_original = false;
                                    modal.finished_output = None;
                                }
                            });
                        });
                    });
                }

                // Error banner (if any)
                if let Some(ref err) = modal.error {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!("Ошибка: {err}"))
                            .size(11.5)
                            .color(Color32::from_rgb(248, 113, 113)),
                    );
                }

                ui.add_space(14.0);

                // Progress bar / Completed state / Start button
                if let Some((frac, ref prog_text)) = active_compress_progress {
                    ui.vertical(|ui| {
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_width(ui.available_width())
                                .desired_height(10.0)
                                .fill(ACCENT_BRAND),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(prog_text)
                                    .monospace()
                                    .size(11.5)
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let cbtn = egui::Button::new(
                                    RichText::new("Отмена").size(12.0).color(TEXT_PRIMARY),
                                )
                                .fill(BG_ELEVATED)
                                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(76.0, 28.0));
                                if ui.add(cbtn).clicked() {
                                    cancel_job = true;
                                }
                            });
                        });
                    });
                } else if let Some(ref res) = modal.finished_output {
                    let out_name = res
                        .output_path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(34, 197, 94, 24))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(34, 197, 94, 100),
                        ))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(
                                RichText::new(format!(
                                    "Готово: {} ({})",
                                    truncate_chars(&out_name, 34),
                                    format_bytes_human(res.size_bytes)
                                ))
                                .family(semibold_family())
                                .size(12.0)
                                .color(Color32::from_rgb(134, 239, 172)),
                            );
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let copy_btn = egui::Button::new(
                                RichText::new("Копировать файл")
                                    .family(semibold_family())
                                    .size(12.0)
                                    .color(Color32::WHITE),
                            )
                            .fill(ACCENT_BRAND)
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(132.0, 30.0));
                            if ui
                                .add(copy_btn)
                                .on_hover_text("Копировать сжатый файл (Ctrl+V в Discord / Telegram)")
                                .clicked()
                            {
                                copy_result_path = Some(res.output_path.clone());
                            }

                            let folder_btn = egui::Button::new(
                                RichText::new("Показать в папке")
                                    .size(12.0)
                                    .color(TEXT_PRIMARY),
                            )
                            .fill(BG_ELEVATED)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(122.0, 30.0));
                            if ui.add(folder_btn).clicked() {
                                reveal_result_path = Some(res.output_path.clone());
                            }

                            let close_btn = egui::Button::new(
                                RichText::new("Закрыть").size(12.0).color(TEXT_SECONDARY),
                            )
                            .fill(BG_SUBBAR)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(76.0, 30.0));
                            if ui.add(close_btn).clicked() {
                                close_modal = true;
                            }
                        });
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if modal.replace_original && modal.confirm_replace_original {
                                let no_btn = egui::Button::new(
                                    RichText::new("Нет").size(12.0).color(TEXT_SECONDARY),
                                )
                                .fill(BG_ELEVATED)
                                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(62.0, 30.0));
                                if ui.add(no_btn).clicked() {
                                    modal.confirm_replace_original = false;
                                }

                                let yes_btn = egui::Button::new(
                                    RichText::new("Да, заменить")
                                        .family(semibold_family())
                                        .size(12.0)
                                        .color(Color32::WHITE),
                                )
                                .fill(ACCENT_RED)
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(112.0, 30.0));
                                if ui.add_enabled(!any_job_busy, yes_btn).clicked() {
                                    start_compress = true;
                                }

                                ui.label(
                                    RichText::new("Заменить исходный файл?")
                                        .size(11.5)
                                        .color(ACCENT_AMBER),
                                );
                            } else {
                                let go_label = if modal.replace_original {
                                    "Сжать и заменить"
                                } else {
                                    "Сжать"
                                };
                                let go_btn = egui::Button::new(
                                    RichText::new(go_label)
                                        .family(semibold_family())
                                        .size(12.5)
                                        .color(Color32::WHITE),
                                )
                                .fill(ACCENT_BRAND)
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(if modal.replace_original { 142.0 } else { 108.0 }, 30.0));
                                if ui.add_enabled(!any_job_busy, go_btn).clicked() {
                                    if modal.replace_original {
                                        modal.confirm_replace_original = true;
                                    } else {
                                        start_compress = true;
                                    }
                                }

                                let close_btn = egui::Button::new(
                                    RichText::new("Закрыть").size(12.0).color(TEXT_SECONDARY),
                                )
                                .fill(BG_ELEVATED)
                                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(82.0, 30.0));
                                if ui.add(close_btn).clicked() {
                                    close_modal = true;
                                }
                            }
                        });
                    });
                }
            });

        if cancel_job {
            if let Some(ref job) = self.clip_job {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
        if start_compress {
            self.start_compress_job();
        }
        if let Some(path) = copy_result_path {
            self.copy_clip(&path);
        }
        if let Some(path) = reveal_result_path {
            reveal_file_in_explorer(&path);
        }
        if close_modal {
            self.compress_modal = None;
        }
    }

    fn open_clip_edit_modal(&mut self, clip: LibraryClip, reopen_preview: bool) {
        let stem = clip
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| {
                clip.filename
                    .strip_suffix(".mp4")
                    .unwrap_or(&clip.filename)
                    .to_string()
            });
        let note_input = self
            .clip_notes
            .get(&clip.path)
            .unwrap_or_default()
            .to_string();
        self.clip_edit_modal = Some(ClipEditModalState {
            clip,
            reopen_preview,
            name_input: stem,
            note_input,
            error: None,
            focus_requested: true,
        });
    }

    fn commit_clip_edit(&mut self) {
        let Some(ref modal) = self.clip_edit_modal else {
            return;
        };
        let old_path = modal.clip.path.clone();
        let reopen_preview = modal.reopen_preview;
        let name_input = modal.name_input.clone();
        let note_input = modal.note_input.clone();

        let new_filename = match validate_clip_rename(&name_input) {
            Ok(name) => name,
            Err(err) => {
                if let Some(ref mut m) = self.clip_edit_modal {
                    m.error = Some(err);
                }
                return;
            }
        };

        let parent = old_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.active_config.resolved_output_dir());
        let new_path = parent.join(&new_filename);
        let renamed = new_path != old_path;

        if renamed {
            let same_case_insensitive = new_path
                .to_string_lossy()
                .eq_ignore_ascii_case(&old_path.to_string_lossy());
            if !same_case_insensitive && new_path.exists() {
                if let Some(ref mut m) = self.clip_edit_modal {
                    m.error = Some("Файл с таким именем уже существует в этой папке".to_string());
                }
                return;
            }

            // Close active preview first so IMFSourceReader releases the Windows file lock!
            let was_open = self
                .active_preview
                .as_ref()
                .is_some_and(|p| p.clip.path == old_path);
            if was_open {
                self.close_preview();
            }

            if let Err(err) = std::fs::rename(&old_path, &new_path) {
                warn!(
                    old = %old_path.display(),
                    new = %new_path.display(),
                    error = %err,
                    "Failed to rename clip file"
                );
                if let Some(ref mut m) = self.clip_edit_modal {
                    m.error = Some(format!("Не удалось переименовать файл: {err}"));
                }
                return;
            }

            if let Some(tex) = self.remove_thumb_texture(&old_path) {
                self.insert_thumb_texture(new_path.clone(), tex);
            }
            self.clip_meta_cache
                .retain(|(p, _, _), _| p != &old_path && p != &new_path);
            self.clip_notes.rename_key(&old_path, &new_path);
        }

        let final_path = if renamed { new_path } else { old_path };
        self.clip_notes.set(&final_path, &note_input);
        self.clip_edit_modal = None;
        self.refresh_library();

        if renamed && reopen_preview {
            if let Some(updated) = self
                .library_clips
                .iter()
                .find(|c| c.path == final_path)
                .cloned()
            {
                self.open_preview(updated);
            }
        }

        if renamed {
            self.set_feedback(format!("Клип переименован в {new_filename}"), false);
        } else if !note_input.trim().is_empty() {
            self.set_feedback("Заметка к клипу сохранена", false);
        } else {
            self.set_feedback("Заметка удалена", false);
        }
    }

    fn render_clip_edit_modal(&mut self, ctx: &egui::Context) {
        if self.clip_edit_modal.is_none() {
            return;
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.clip_edit_modal = None;
            return;
        }

        let mut close_modal = false;
        let mut commit_now = false;

        let t = tr(self.lang);
        egui::Window::new(t.modal_edit_title)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .min_width(420.0)
            .max_width(420.0)
            .frame(
                Frame::new()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, BORDER_HOVER))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(16)),
            )
            .show(ctx, |ui| {
                let Some(ref mut modal) = self.clip_edit_modal else {
                    return;
                };

                ui.label(
                    RichText::new(t.modal_filename)
                        .family(semibold_family())
                        .size(11.5)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let name_resp = ui.add(
                        egui::TextEdit::singleline(&mut modal.name_input)
                            .desired_width(ui.available_width() - 42.0)
                            .hint_text(t.modal_note_hint),
                    );
                    if modal.focus_requested {
                        name_resp.request_focus();
                        modal.focus_requested = false;
                    }
                    if name_resp.changed() {
                        modal.error = None;
                    }
                    if name_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        commit_now = true;
                    }
                    ui.label(
                        RichText::new(".mp4")
                            .monospace()
                            .size(12.0)
                            .color(TEXT_MUTED),
                    );
                });

                ui.add_space(10.0);

                ui.label(
                    RichText::new(t.modal_note)
                        .family(semibold_family())
                        .size(11.5)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(4.0);
                let note_resp = ui.add(
                    egui::TextEdit::singleline(&mut modal.note_input)
                        .desired_width(ui.available_width())
                        .char_limit(240)
                        .hint_text(t.modal_note_hint),
                );
                if note_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    commit_now = true;
                }

                if let Some(ref err) = modal.error {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(err)
                            .size(11.5)
                            .color(Color32::from_rgb(248, 113, 113)),
                    );
                }

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if !modal.note_input.trim().is_empty() {
                        let clear_btn = egui::Button::new(
                            RichText::new(t.hotkey_clear)
                                .size(11.5)
                                .color(TEXT_MUTED),
                        )
                        .fill(BG_SUBBAR)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(0.0, 28.0));
                        if ui.add(clear_btn).clicked() {
                            modal.note_input.clear();
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let save_btn = egui::Button::new(
                            RichText::new(t.modal_save)
                                .family(semibold_family())
                                .size(12.0)
                                .color(Color32::WHITE),
                        )
                        .fill(ACCENT_BRAND)
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(104.0, 30.0));
                        if ui.add(save_btn).clicked() {
                            commit_now = true;
                        }

                        let cancel_btn = egui::Button::new(
                            RichText::new(t.modal_cancel).size(12.0).color(TEXT_SECONDARY),
                        )
                        .fill(BG_ELEVATED)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(78.0, 30.0));
                        if ui.add(cancel_btn).clicked() {
                            close_modal = true;
                        }
                    });
                });
            });

        if commit_now {
            self.commit_clip_edit();
        } else if close_modal {
            self.clip_edit_modal = None;
        }
    }
}

// ── Video, Audio, Settings Tabs ─────────────────────────────────────────────────────────

impl ReplayApp {
    fn render_video_tab(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let t = tr(lang);
        page_header(ui, t.video_header, t.video_subtitle);

        card(ui, |ui| {
            card_section_title(ui, t.video_presets_title, Some(t.video_presets_desc));

            // Compact Replay Profiles bar (select, update, create, rename, delete)
            let mut switch_to_profile: Option<String> = None;
            let mut update_active_profile = false;
            let mut delete_active_profile: Option<String> = None;
            let active_name = self
                .draft
                .active_profile
                .clone()
                .or_else(|| self.draft.profiles.first().map(|p| p.name.clone()))
                .unwrap_or_default();

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new(t.profiles_title)
                        .family(semibold_family())
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
                let selected_label = self
                    .draft
                    .profiles
                    .iter()
                    .find(|p| profile_names_eq(&p.name, &active_name))
                    .map(|p| {
                        format!(
                            "{} ({} {} · {} FPS · {}{})",
                            p.name, p.bitrate_mbps, t.unit_mbps, p.fps, p.buffer_secs, t.unit_sec
                        )
                    })
                    .unwrap_or_else(|| active_name.clone());

                egui::ComboBox::from_id_salt("replay_profile_selector")
                    .selected_text(selected_label)
                    .width(270.0)
                    .show_ui(ui, |ui| {
                        for prof in &self.draft.profiles {
                            let is_sel = profile_names_eq(&prof.name, &active_name);
                            let row_text = format!(
                                "{}  ({} {} · {} FPS · {}{})",
                                prof.name,
                                prof.bitrate_mbps,
                                t.unit_mbps,
                                prof.fps,
                                prof.buffer_secs,
                                t.unit_sec
                            );
                            if ui.selectable_label(is_sel, row_text).clicked() && !is_sel {
                                switch_to_profile = Some(prof.name.clone());
                            }
                        }
                    });

                if ui
                    .add_enabled(!self.is_restarting && !active_name.is_empty(), egui::Button::new(t.profiles_update))
                    .clicked()
                {
                    update_active_profile = true;
                }
                if ui.button(t.profiles_new).clicked() {
                    self.profile_edit_mode = Some(ProfileEditMode::Create);
                    self.profile_name_input.clear();
                }
                if ui
                    .add_enabled(!active_name.is_empty(), egui::Button::new(t.profiles_rename))
                    .clicked()
                {
                    self.profile_edit_mode = Some(ProfileEditMode::Rename(active_name.clone()));
                    self.profile_name_input = active_name.clone();
                }
                if ui
                    .add_enabled(
                        self.draft.profiles.len() > 1 && !active_name.is_empty(),
                        egui::Button::new(t.profiles_delete),
                    )
                    .clicked()
                {
                    delete_active_profile = Some(active_name.clone());
                }
            });

            if let Some(mode) = self.profile_edit_mode.clone() {
                ui.add_space(6.0);
                let mut commit_profile_edit = false;
                let mut cancel_profile_edit = false;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.profile_name_input)
                            .hint_text(t.profiles_name_hint)
                            .desired_width(210.0)
                            .char_limit(40),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        commit_profile_edit = true;
                    }
                    if ui
                        .add_enabled(
                            !self.profile_name_input.trim().is_empty(),
                            egui::Button::new(t.modal_save),
                        )
                        .clicked()
                    {
                        commit_profile_edit = true;
                    }
                    if ui.button(t.modal_cancel).clicked() {
                        cancel_profile_edit = true;
                    }
                });
                if commit_profile_edit {
                    let clean_name = self.profile_name_input.trim().to_string();
                    if !clean_name.is_empty() {
                        match mode {
                            ProfileEditMode::Create => {
                                let mut unique_name = clean_name.clone();
                                if self
                                    .draft
                                    .profiles
                                    .iter()
                                    .any(|p| profile_names_eq(&p.name, &unique_name))
                                {
                                    for n in 2..=99 {
                                        let cand = format!("{clean_name} ({n})");
                                        if !self
                                            .draft
                                            .profiles
                                            .iter()
                                            .any(|p| profile_names_eq(&p.name, &cand))
                                        {
                                            unique_name = cand;
                                            break;
                                        }
                                    }
                                }
                                let prof = ReplayProfile::from_config(unique_name.clone(), &self.draft);
                                self.draft.upsert_profile(prof);
                                self.draft.active_profile = Some(unique_name);
                                self.persist_profiles_only();
                            }
                            ProfileEditMode::Rename(old) => {
                                if self.draft.rename_profile(&old, &clean_name) {
                                    self.persist_profiles_only();
                                }
                            }
                        }
                    }
                    self.profile_edit_mode = None;
                } else if cancel_profile_edit {
                    self.profile_edit_mode = None;
                }
            }

            if let Some(target_name) = switch_to_profile {
                self.switch_replay_profile(&target_name);
            } else if update_active_profile {
                let updated = ReplayProfile::from_config(active_name.clone(), &self.draft);
                self.draft.upsert_profile(updated);
                self.draft.active_profile = Some(active_name);
                self.persist_profiles_only();
                self.set_feedback(t.fb_applied, false);
            } else if let Some(del_name) = delete_active_profile {
                if self.draft.delete_profile(&del_name) {
                    self.persist_profiles_only();
                }
            }

            setting_divider(ui);

            ui.columns(3, |cols| {
                let is_compact = self.draft.rate_control == RateControlMode::Quality
                    && self.draft.quality_qp >= 28
                    && self.draft.fps == 60
                    && self.draft.output_resolution == OutputResolution::P1080;
                preset_chip(
                    &mut cols[0],
                    t.preset_compact,
                    t.preset_compact_desc,
                    is_compact,
                    || {
                        self.draft.output_resolution = OutputResolution::P1080;
                        self.draft.fps = 60;
                        self.draft.rate_control = RateControlMode::Quality;
                        self.draft.quality_qp = 29;
                        self.draft.bitrate_mbps = 10;
                        self.draft.gop_secs = 2;
                        self.draft.color_range = ColorRangeMode::Full;
                        self.draft.audio_bitrate_kbps = 192;
                    },
                );

                let is_balanced = self.draft.rate_control == RateControlMode::Quality
                    && (22..=25).contains(&self.draft.quality_qp)
                    && self.draft.fps == 60
                    && !is_compact;
                preset_chip(
                    &mut cols[1],
                    t.preset_balanced,
                    t.preset_balanced_desc,
                    is_balanced,
                    || {
                        self.draft.fps = 60;
                        self.draft.rate_control = RateControlMode::Quality;
                        self.draft.quality_qp = 23;
                        self.draft.bitrate_mbps = 18;
                        self.draft.gop_secs = 2;
                        self.draft.color_range = ColorRangeMode::Full;
                        self.draft.audio_bitrate_kbps = 192;
                    },
                );

                let is_max = self.draft.fps == 120
                    && self.draft.quality_qp <= 21
                    && self.draft.bitrate_mbps >= 32;
                preset_chip(
                    &mut cols[2],
                    t.preset_ultra,
                    t.preset_ultra_desc,
                    is_max,
                    || {
                        self.draft.fps = 120;
                        self.draft.rate_control = RateControlMode::Quality;
                        self.draft.quality_qp = 20;
                        self.draft.bitrate_mbps = 36;
                        self.draft.gop_secs = 2;
                        self.draft.color_range = ColorRangeMode::Full;
                        self.draft.audio_bitrate_kbps = 256;
                    },
                );
            });
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            card_section_title(ui, t.video_main_title, None);

            setting_row(
                ui,
                t.video_source,
                None,
                |ui| {
                    segmented_container(ui, |ui| {
                        let is_monitor =
                            matches!(self.draft.capture_source, CaptureSource::Monitor);
                        if segment_pill(ui, is_monitor, t.video_source_monitor).clicked()
                            && !is_monitor
                        {
                            self.draft.capture_source = CaptureSource::Monitor;
                        }
                        if segment_pill(ui, !is_monitor, t.video_source_window).clicked()
                            && is_monitor
                        {
                            self.available_windows = enumerate_windows();
                            let initial_target = self
                                .available_windows
                                .first()
                                .map(WindowInfo::display_label)
                                .unwrap_or_default();
                            self.draft.capture_source = CaptureSource::Window {
                                title_or_exe: initial_target,
                            };
                        }
                    });
                },
            );

            if let CaptureSource::Window {
                ref mut title_or_exe,
            } = self.draft.capture_source
            {
                setting_divider(ui);
                let win_hint = if self.draft.audio_mode == AudioModeConfig::ProcessLoopback {
                    "Звук «Только активная игра» автоматически привяжется к PID этого окна"
                } else {
                    "При сворачивании/закрытии держит кадр и сам переподключается"
                };
                setting_row(ui, "Окно приложения", Some(win_hint), |ui| {
                    if ui.button("Обновить").clicked() {
                        self.available_windows = enumerate_windows();
                    }
                    let selected_text = if title_or_exe.trim().is_empty() {
                        "Выберите окно...".to_string()
                    } else {
                        title_or_exe.clone()
                    };
                    egui::ComboBox::from_id_salt("video_window_capture_combo")
                        .selected_text(selected_text)
                        .width(300.0)
                        .show_ui(ui, |ui| {
                            if self.available_windows.is_empty() {
                                ui.label(
                                    RichText::new("Нет видимых окон — нажмите «Обновить»")
                                        .size(11.5)
                                        .color(TEXT_MUTED),
                                );
                            } else {
                                for win in &self.available_windows {
                                    let label = win.display_label();
                                    let selected = *title_or_exe == label;
                                    if ui.selectable_label(selected, &label).clicked() {
                                        *title_or_exe = label;
                                    }
                                }
                            }
                        });
                });
            }

            setting_divider(ui);

            setting_row(ui, t.video_duration, None, |ui| {
                    segmented_container(ui, |ui| {
                        for (secs, lbl) in [
                            (15u32, format!("15 {}", t.unit_sec)),
                            (30, format!("30 {}", t.unit_sec)),
                            (60, format!("1 {}", t.unit_min)),
                            (120, format!("2 {}", t.unit_min)),
                            (300, format!("5 {}", t.unit_min)),
                        ] {
                            if segment_pill(ui, self.draft.buffer_secs == secs, &lbl).clicked() {
                                self.draft.buffer_secs = secs;
                                self.duration_unit = if secs >= 60 {
                                    DurationUnit::Minutes
                                } else {
                                    DurationUnit::Seconds
                                };
                            }
                        }
                    });
                },
            );

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    segmented_container(ui, |ui| {
                        if segment_pill(
                            ui,
                            self.duration_unit == DurationUnit::Seconds,
                            t.video_unit_sec,
                        )
                        .clicked()
                        {
                            self.duration_unit = DurationUnit::Seconds;
                        }
                        if segment_pill(
                            ui,
                            self.duration_unit == DurationUnit::Minutes,
                            t.video_unit_min,
                        )
                        .clicked()
                        {
                            self.duration_unit = DurationUnit::Minutes;
                        }
                    });
                    match self.duration_unit {
                        DurationUnit::Seconds => {
                            let mut secs = self.draft.buffer_secs;
                            if ui
                                .add(
                                    egui::DragValue::new(&mut secs)
                                        .range(5..=1200)
                                        .speed(1.0)
                                        .suffix(format!(" {}", t.unit_sec)),
                                )
                                .changed()
                            {
                                self.draft.buffer_secs = secs.clamp(5, 1200);
                            }
                        }
                        DurationUnit::Minutes => {
                            let mut mins = (self.draft.buffer_secs as f32 / 60.0).clamp(0.1, 20.0);
                            if ui
                                .add(
                                    egui::DragValue::new(&mut mins)
                                        .range(0.1..=20.0)
                                        .speed(0.1)
                                        .fixed_decimals(1)
                                        .suffix(format!(" {}", t.unit_min)),
                                )
                                .changed()
                            {
                                self.draft.buffer_secs =
                                    (mins * 60.0).round().clamp(5.0, 1200.0) as u32;
                            }
                        }
                    }
                    ui.label(RichText::new(t.video_exact).size(11.5).color(TEXT_MUTED));
                });
            });

            setting_divider(ui);

            setting_row(ui, t.video_resolution, None, |ui| {
                    let current_label = resolution_label(lang, self.draft.output_resolution);
                    let custom_selected =
                        matches!(self.draft.output_resolution, OutputResolution::Custom { .. });

                    egui::ComboBox::from_id_salt("video_output_res_combo")
                        .selected_text(current_label)
                        .width(240.0)
                        .show_ui(ui, |ui| {
                            for preset in [
                                OutputResolution::Native,
                                OutputResolution::P720,
                                OutputResolution::P1080,
                                OutputResolution::P1440,
                                OutputResolution::P2160,
                            ] {
                                ui.selectable_value(
                                    &mut self.draft.output_resolution,
                                    preset,
                                    resolution_label(lang, preset),
                                );
                            }
                            let (cw, ch) =
                                OutputResolution::clamp_even(self.custom_res_w, self.custom_res_h);
                            if ui
                                .selectable_label(
                                    custom_selected,
                                    resolution_label(
                                        lang,
                                        OutputResolution::Custom {
                                            width: cw,
                                            height: ch,
                                        },
                                    ),
                                )
                                .clicked()
                            {
                                self.custom_res_w = cw;
                                self.custom_res_h = ch;
                                self.draft.output_resolution = OutputResolution::Custom {
                                    width: cw,
                                    height: ch,
                                };
                            }
                        });
                },
            );

            if let OutputResolution::Custom {
                ref mut width,
                ref mut height,
            } = self.draft.output_resolution
            {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        for (pw, ph) in [(1720u32, 1080u32), (1440, 1080), (1280, 960)] {
                            let active = *width == pw && *height == ph;
                            if segment_pill(ui, active, &format!("{pw}x{ph}")).clicked() {
                                *width = pw;
                                *height = ph;
                                self.custom_res_w = pw;
                                self.custom_res_h = ph;
                            }
                        }
                        if ui
                            .add(
                                egui::DragValue::new(height)
                                    .range(OutputResolution::MIN_H..=OutputResolution::MAX_H)
                                    .speed(2.0),
                            )
                            .changed()
                        {
                            let (w, h) = OutputResolution::clamp_even(*width, *height);
                            *width = w;
                            *height = h;
                            self.custom_res_w = w;
                            self.custom_res_h = h;
                        }
                        ui.label(RichText::new("×").size(12.0).color(TEXT_MUTED));
                        if ui
                            .add(
                                egui::DragValue::new(width)
                                    .range(OutputResolution::MIN_W..=OutputResolution::MAX_W)
                                    .speed(2.0),
                            )
                            .changed()
                        {
                            let (w, h) = OutputResolution::clamp_even(*width, *height);
                            *width = w;
                            *height = h;
                            self.custom_res_w = w;
                            self.custom_res_h = h;
                        }
                    });
                });
            }

            setting_divider(ui);

            setting_row(ui, t.video_scale_mode, None, |ui| {
                segmented_container(ui, |ui| {
                    if segment_pill(
                        ui,
                        self.draft.scale_mode == ScaleMode::Stretch,
                        scale_mode_label(lang, ScaleMode::Stretch),
                    )
                    .clicked()
                    {
                        self.draft.scale_mode = ScaleMode::Stretch;
                    }
                    if segment_pill(
                        ui,
                        self.draft.scale_mode == ScaleMode::Fit,
                        scale_mode_label(lang, ScaleMode::Fit),
                    )
                    .clicked()
                    {
                        self.draft.scale_mode = ScaleMode::Fit;
                    }
                });
            });

            setting_divider(ui);

            setting_row(ui, t.video_fps, None, |ui| {
                segmented_container(ui, |ui| {
                    for fps in [30u32, 60, 90, 120] {
                        if segment_pill(ui, self.draft.fps == fps, &format!("{fps} FPS")).clicked()
                        {
                            self.draft.fps = fps;
                        }
                    }
                });
            });

            if self.draft.rate_control == RateControlMode::Quality {
                setting_divider(ui);
                setting_row(ui, t.video_quality_qp, None, |ui| {
                    ui.add(
                        egui::Slider::new(&mut self.draft.quality_qp, 16..=35).prefix("QP "),
                    );
                });
            }

            setting_divider(ui);

            setting_row(ui, t.video_bitrate, None, |ui| {
                ui.add(egui::Slider::new(&mut self.draft.bitrate_mbps, 4..=50).suffix(" Mbps"));
            });

            setting_divider(ui);

            let hw_codecs = self.ensure_available_hw_codecs();
            let format_codec_option = |choice: CodecChoice| -> String {
                if choice != CodecChoice::Auto && !hw_codecs.supports(choice) {
                    format!("{} ({})", choice.label(), t.codec_unavailable_tag)
                } else {
                    choice.label().to_string()
                }
            };
            setting_row(ui, t.video_codec, None, |ui| {
                    egui::ComboBox::from_id_salt("video_codec_combo")
                        .selected_text(format_codec_option(self.draft.codec))
                        .width(280.0)
                        .show_ui(ui, |ui| {
                            for choice in [
                                CodecChoice::Auto,
                                CodecChoice::Av1,
                                CodecChoice::Hevc,
                                CodecChoice::H264,
                            ] {
                                ui.selectable_value(
                                    &mut self.draft.codec,
                                    choice,
                                    format_codec_option(choice),
                                );
                            }
                        });
                },
            );

            setting_divider(ui);

            let est_mb = self.draft.estimated_size_mb();
            let size_label = if est_mb >= 1024.0 {
                format!("~{:.2} ГБ ({:.0} МБ)", est_mb / 1024.0, est_mb)
            } else {
                format!("~{est_mb:.0} МБ")
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("Расчётный вес отката и RAM: {size_label}"))
                        .family(semibold_family())
                        .size(12.5)
                        .color(ACCENT_BRAND),
                );
                ui.label(
                    RichText::new("(при спокойной сцене обычно меньше)")
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
            });

            if est_mb > 1024.0 {
                ui.add_space(6.0);
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 24))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(180, 118, 22)))
                    .corner_radius(CornerRadius::same(7))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(
                                "Внимание: буфер займёт более 1 ГБ оперативной памяти. Убедитесь, что в системе достаточно свободной RAM.",
                            )
                            .size(11.5)
                            .color(Color32::from_rgb(252, 211, 77)),
                        );
                    });
            }
        });

        ui.add_space(12.0);

        // Collapsible Pro video settings
        card(ui, |ui| {
            egui::CollapsingHeader::new(
                RichText::new(t.video_pro_title)
                    .family(semibold_family())
                    .size(13.0)
                    .color(TEXT_PRIMARY),
            )
            .id_salt("video_pro_header")
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(8.0);
                setting_row(ui, t.video_capture_backend, None, |ui| {
                    segmented_container(ui, |ui| {
                        if segment_pill(
                            ui,
                            self.draft.capture_backend == CaptureBackendChoice::Dxgi,
                            capture_backend_label(lang, CaptureBackendChoice::Dxgi),
                        )
                        .clicked()
                        {
                            self.draft.capture_backend = CaptureBackendChoice::Dxgi;
                        }
                        if segment_pill(
                            ui,
                            self.draft.capture_backend == CaptureBackendChoice::Wgc,
                            capture_backend_label(lang, CaptureBackendChoice::Wgc),
                        )
                        .clicked()
                        {
                            self.draft.capture_backend = CaptureBackendChoice::Wgc;
                        }
                    });
                });
                setting_divider(ui);
                setting_row(ui, t.video_capture_cursor, None, |ui| {
                    mini_toggle(ui, &mut self.draft.capture_cursor);
                });
                setting_divider(ui);
                setting_row(ui, t.video_preview_zero_copy, None, |ui| {
                    segmented_container(ui, |ui| {
                        for mode in [
                            PreviewZeroCopyMode::Auto,
                            PreviewZeroCopyMode::Enabled,
                            PreviewZeroCopyMode::Disabled,
                        ] {
                            if segment_pill(
                                ui,
                                self.draft.preview_zero_copy == mode,
                                preview_zero_copy_label(lang, mode),
                            )
                            .clicked()
                            {
                                self.draft.preview_zero_copy = mode;
                            }
                        }
                    });
                });
                setting_divider(ui);
                setting_row(
                    ui,
                    t.video_rate_control,
                    Some(t.video_rate_control_hint),
                    |ui| {
                    segmented_container(ui, |ui| {
                        if segment_pill(
                            ui,
                            self.draft.rate_control == RateControlMode::Quality,
                            "Quality (CQP)",
                        )
                        .clicked()
                        {
                            self.draft.rate_control = RateControlMode::Quality;
                        }
                        if segment_pill(
                            ui,
                            self.draft.rate_control == RateControlMode::Vbr,
                            "VBR",
                        )
                        .clicked()
                        {
                            self.draft.rate_control = RateControlMode::Vbr;
                        }
                        if segment_pill(
                            ui,
                            self.draft.rate_control == RateControlMode::Cbr,
                            "CBR",
                        )
                        .clicked()
                        {
                            self.draft.rate_control = RateControlMode::Cbr;
                        }
                    });
                });
                setting_divider(ui);
                setting_row(ui, t.video_gop, None, |ui| {
                    segmented_container(ui, |ui| {
                        for secs in [1u32, 2, 3] {
                            if segment_pill(
                                ui,
                                self.draft.gop_secs == secs,
                                &format!("{secs} {}", t.unit_sec),
                            )
                            .clicked()
                            {
                                self.draft.gop_secs = secs;
                            }
                        }
                    });
                });
                setting_divider(ui);
                setting_row(ui, t.video_color_range, None, |ui| {
                    segmented_container(ui, |ui| {
                        if segment_pill(
                            ui,
                            self.draft.color_range == ColorRangeMode::Limited,
                            color_range_label(lang, ColorRangeMode::Limited),
                        )
                        .clicked()
                        {
                            self.draft.color_range = ColorRangeMode::Limited;
                        }
                        if segment_pill(
                            ui,
                            self.draft.color_range == ColorRangeMode::Full,
                            color_range_label(lang, ColorRangeMode::Full),
                        )
                        .clicked()
                        {
                            self.draft.color_range = ColorRangeMode::Full;
                        }
                    });
                });
                setting_divider(ui);
                setting_row(
                    ui,
                    t.video_latency_mode,
                    Some(t.video_latency_mode_hint),
                    |ui| {
                    segmented_container(ui, |ui| {
                        if segment_pill(
                            ui,
                            self.draft.latency_mode == EncoderLatencyMode::LowLatency,
                            latency_mode_label(lang, EncoderLatencyMode::LowLatency),
                        )
                        .clicked()
                        {
                            self.draft.latency_mode = EncoderLatencyMode::LowLatency;
                        }
                        if segment_pill(
                            ui,
                            self.draft.latency_mode == EncoderLatencyMode::Quality,
                            latency_mode_label(lang, EncoderLatencyMode::Quality),
                        )
                        .clicked()
                        {
                            self.draft.latency_mode = EncoderLatencyMode::Quality;
                        }
                    });
                });
            });
        });
    }

    fn render_audio_tab(&mut self, ui: &mut egui::Ui, status: &replay_core::EngineStatus) {
        let t = tr(self.lang);
        page_header(ui, t.audio_header, t.audio_subtitle);

        // Smooth VU meter interpolation (fast attack, smooth decay)
        let raw_sys = self.engine.system_audio_peak();
        let raw_mic = self.engine.mic_peak();
        self.smooth_sys_vu = if raw_sys > self.smooth_sys_vu {
            raw_sys
        } else {
            self.smooth_sys_vu * 0.78 + raw_sys * 0.22
        };
        self.smooth_mic_vu = if raw_mic > self.smooth_mic_vu {
            raw_mic
        } else {
            self.smooth_mic_vu * 0.78 + raw_mic * 0.22
        };

        let output_hands_free = self.draft.audio_mode == AudioModeConfig::SystemLoopback
            && match &self.draft.output_device_id {
                None => self.default_output_hands_free,
                Some(id) => self
                    .output_devices
                    .iter()
                    .find(|d| &d.id == id)
                    .is_some_and(|d| d.is_hands_free_low_quality()),
            };
        let mic_hands_free = self.draft.mic_enabled
            && match &self.draft.mic_device_id {
                None => self.default_mic_hands_free,
                Some(id) => self
                    .microphones
                    .iter()
                    .find(|d| &d.id == id)
                    .is_some_and(|d| d.is_hands_free_low_quality()),
            };

        if output_hands_free || mic_hands_free {
            Frame::new()
                .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 22))
                .stroke(Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(245, 158, 11, 95),
                ))
                .corner_radius(CornerRadius::same(9))
                .inner_margin(Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new(
                            "Внимание: выбран профиль гарнитуры Hands-Free (низкое качество звука). Выберите профиль Stereo или отдельный микрофон",
                        )
                        .size(12.0)
                        .color(Color32::from_rgb(252, 211, 77)),
                    );
                });
            ui.add_space(10.0);
        }

        card(ui, |ui| {
            let lang = self.lang;
            card_section_title(ui, t.audio_system_title, None);

            mode_card(
                ui,
                self.draft.audio_mode == AudioModeConfig::SystemLoopback,
                crate::i18n::audio_mode_label(lang, AudioModeConfig::SystemLoopback),
                t.audio_system_title,
                || self.draft.audio_mode = AudioModeConfig::SystemLoopback,
            );
            ui.add_space(6.0);
            mode_card(
                ui,
                self.draft.audio_mode == AudioModeConfig::ProcessLoopback,
                crate::i18n::audio_mode_label(lang, AudioModeConfig::ProcessLoopback),
                t.audio_extra_apps_desc,
                || self.draft.audio_mode = AudioModeConfig::ProcessLoopback,
            );

            if self.draft.audio_mode == AudioModeConfig::ProcessLoopback {
                ui.add_space(8.0);
                Frame::new()
                    .fill(BG_SUBBAR)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());

                        if self.active_config.audio_mode == AudioModeConfig::ProcessLoopback {
                            if let Some(pid) = status.process_loopback_pid {
                                let proc_name = status
                                    .process_loopback_name
                                    .as_deref()
                                    .unwrap_or("Приложение");
                                ui.label(
                                    RichText::new(format!(
                                        "Активный процесс: {proc_name} (PID {pid})"
                                    ))
                                    .size(11.5)
                                    .color(ACCENT_GREEN),
                                );
                            } else {
                                ui.label(
                                    RichText::new("Ожидание окна игры...")
                                        .size(11.5)
                                        .color(TEXT_SECONDARY),
                                );
                            }
                        } else {
                            ui.label(
                                RichText::new(
                                    "Нажмите «Применить изменения», чтобы включить захват активного окна игры",
                                )
                                .size(11.5)
                                .color(TEXT_SECONDARY),
                            );
                        }

                        let hint_color = if status.process_loopback_error.is_some() {
                            ACCENT_AMBER
                        } else {
                            TEXT_MUTED
                        };
                        ui.label(
                            RichText::new(
                                "Если звук не идёт из-за эквалайзера/Sonar — выберите «Вся система»",
                            )
                            .size(11.0)
                            .color(hint_color),
                        );

                        setting_divider(ui);

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(t.audio_extra_apps_title)
                                    .family(semibold_family())
                                    .size(12.0)
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button(t.audio_refresh_devices).clicked() {
                                    self.audio_session_apps = enumerate_audio_session_apps();
                                }
                            });
                        });
                        ui.add_space(6.0);

                        let mut entries: Vec<(String, String, bool, bool)> = Vec::new();
                        for app in &self.audio_session_apps {
                            let is_captured = status
                                .active_extra_audio_apps
                                .iter()
                                .any(|a| a.eq_ignore_ascii_case(&app.exe_name));
                            let label = if app.display_name.eq_ignore_ascii_case(&app.exe_name)
                                || app.display_name.is_empty()
                            {
                                app.exe_name.clone()
                            } else {
                                format!("{} ({})", app.display_name, app.exe_name)
                            };
                            entries.push((app.exe_name.clone(), label, true, is_captured));
                        }
                        for saved in &self.draft.extra_audio_apps {
                            if !entries
                                .iter()
                                .any(|(exe, _, _, _)| exe.eq_ignore_ascii_case(saved))
                            {
                                entries.push((
                                    saved.clone(),
                                    format!("{saved} (не запущено)"),
                                    false,
                                    false,
                                ));
                            }
                        }

                        if entries.is_empty() {
                            ui.label(
                                RichText::new(
                                    "Нет активных аудиосессий. Запустите Discord, браузер или музыку и нажмите «Обновить».",
                                )
                                .size(11.0)
                                .color(TEXT_MUTED),
                            );
                        } else {
                            let mut changed_extra = false;
                            for (exe, label, is_running, is_captured) in entries {
                                let mut checked = self
                                    .draft
                                    .extra_audio_apps
                                    .iter()
                                    .any(|e| e.eq_ignore_ascii_case(&exe));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    if mini_toggle(ui, &mut checked).changed() {
                                        if checked {
                                            if !self
                                                .draft
                                                .extra_audio_apps
                                                .iter()
                                                .any(|e| e.eq_ignore_ascii_case(&exe))
                                            {
                                                self.draft.extra_audio_apps.push(exe);
                                            }
                                        } else {
                                            self.draft
                                                .extra_audio_apps
                                                .retain(|e| !e.eq_ignore_ascii_case(&exe));
                                        }
                                        changed_extra = true;
                                    }
                                    let text_col = if is_running {
                                        TEXT_PRIMARY
                                    } else {
                                        TEXT_MUTED
                                    };
                                    ui.label(RichText::new(label).size(12.0).color(text_col));
                                    if is_captured {
                                        ui.label(
                                            RichText::new("• микшируется")
                                                .size(11.0)
                                                .color(ACCENT_GREEN),
                                        );
                                    }
                                });
                                ui.add_space(3.0);
                            }
                            if changed_extra {
                                self.engine
                                    .set_extra_audio_apps(self.draft.extra_audio_apps.clone());
                            }
                        }
                    });
            }

            ui.add_space(6.0);
            mode_card(
                ui,
                self.draft.audio_mode == AudioModeConfig::Off,
                crate::i18n::audio_mode_label(self.lang, AudioModeConfig::Off),
                t.audio_mode_label,
                || self.draft.audio_mode = AudioModeConfig::Off,
            );

            if self.draft.audio_mode != AudioModeConfig::Off {
                setting_divider(ui);

                if self.draft.audio_mode == AudioModeConfig::SystemLoopback {
                    setting_row(ui, t.audio_output_device, None, |ui| {
                        if ui.button(t.audio_refresh_devices).clicked() {
                            self.output_devices = enumerate_output_devices();
                            self.default_output_hands_free = default_device_is_hands_free(false);
                        }
                        let selected_name = match &self.draft.output_device_id {
                            None => t.audio_default_windows.to_string(),
                            Some(id) => self
                                .output_devices
                                .iter()
                                .find(|d| &d.id == id)
                                .map(|d| d.name.clone())
                                .unwrap_or_else(|| t.audio_default_windows.to_string()),
                        };
                        egui::ComboBox::from_id_salt("output_device_combo")
                            .selected_text(selected_name)
                            .width(260.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.draft.output_device_id,
                                    None,
                                    t.audio_default_windows,
                                );
                                for dev in &self.output_devices {
                                    ui.selectable_value(
                                        &mut self.draft.output_device_id,
                                        Some(dev.id.clone()),
                                        &dev.name,
                                    );
                                }
                            });
                    });
                    setting_divider(ui);
                }

                setting_row(ui, t.audio_system_volume, None, |ui| {
                    let pct = (self.smooth_sys_vu * 100.0).round() as u32;
                    ui.label(
                        RichText::new(format!("{pct:3}%"))
                            .monospace()
                            .size(11.5)
                            .color(TEXT_SECONDARY),
                    );
                    draw_vu_meter(ui, self.smooth_sys_vu, 0.0, 260.0, 15.0);
                });

                setting_divider(ui);

                setting_row(ui, t.audio_system_volume, None, |ui| {
                    let mut vol_pct = (self.draft.system_volume * 100.0).round() as u32;
                    if ui
                        .add(egui::Slider::new(&mut vol_pct, 0..=150).suffix("%"))
                        .changed()
                    {
                        self.draft.system_volume = (vol_pct as f32 / 100.0).clamp(0.0, 1.5);
                        self.engine.set_system_volume(self.draft.system_volume);
                    }
                });
            }
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            setting_row(
                ui,
                t.audio_mic_enable,
                Some(t.audio_mic_rnnoise_desc),
                |ui| {
                    toggle_switch(ui, &mut self.draft.mic_enabled, "", false);
                },
            );

            if self.draft.mic_enabled {
                setting_divider(ui);

                setting_row(ui, t.audio_mic_device, None, |ui| {
                    if ui.button(t.audio_refresh_devices).clicked() {
                        self.microphones = enumerate_microphones();
                        self.default_mic_hands_free = default_device_is_hands_free(true);
                    }
                    let selected_name = match &self.draft.mic_device_id {
                        None => t.audio_default_windows.to_string(),
                        Some(id) => self
                            .microphones
                            .iter()
                            .find(|d| &d.id == id)
                            .map(|d| d.name.clone())
                            .unwrap_or_else(|| t.audio_default_windows.to_string()),
                    };
                    egui::ComboBox::from_id_salt("mic_device_combo")
                        .selected_text(selected_name)
                        .width(260.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft.mic_device_id,
                                None,
                                t.audio_default_windows,
                            );
                            for dev in &self.microphones {
                                ui.selectable_value(
                                    &mut self.draft.mic_device_id,
                                    Some(dev.id.clone()),
                                    &dev.name,
                                );
                            }
                        });
                });

                setting_divider(ui);

                setting_row(ui, t.audio_mic_title, None, |ui| {
                    let pct = (self.smooth_mic_vu * 100.0).round() as u32;
                    ui.label(
                        RichText::new(format!("{pct:3}%"))
                            .monospace()
                            .size(11.5)
                            .color(TEXT_SECONDARY),
                    );
                    draw_vu_meter(ui, self.smooth_mic_vu, self.draft.mic_noise_gate, 260.0, 15.0);
                });

                setting_divider(ui);

                setting_row(ui, t.audio_mic_gain, None, |ui| {
                    let mut gain_pct = (self.draft.mic_gain * 100.0).round() as u32;
                    if ui
                        .add(egui::Slider::new(&mut gain_pct, 50..=200).suffix("%"))
                        .changed()
                    {
                        self.draft.mic_gain = gain_pct as f32 / 100.0;
                        self.engine.set_mic_gain(self.draft.mic_gain);
                    }
                });

                setting_divider(ui);

                setting_row(
                    ui,
                    t.audio_mic_rnnoise,
                    Some(t.audio_mic_rnnoise_desc),
                    |ui| {
                        let prev_ns = self.draft.mic_noise_suppression;
                        toggle_switch(ui, &mut self.draft.mic_noise_suppression, "", false);
                        if self.draft.mic_noise_suppression != prev_ns {
                            self.engine
                                .set_mic_noise_suppression(self.draft.mic_noise_suppression);
                        }
                    },
                );

                if self.draft.mic_noise_suppression {
                    setting_divider(ui);
                    setting_row(
                        ui,
                        t.audio_mic_rnnoise_strength,
                        None,
                        |ui| {
                            let mut strength_pct =
                                (self.draft.mic_noise_suppression_strength * 100.0)
                                    .round()
                                    .clamp(10.0, 100.0) as u32;
                            if ui
                                .add(egui::Slider::new(&mut strength_pct, 10..=100).suffix("%"))
                                .changed()
                            {
                                self.draft.mic_noise_suppression_strength =
                                    (strength_pct as f32 / 100.0).clamp(0.0, 1.0);
                                self.engine.set_mic_noise_suppression_strength(
                                    self.draft.mic_noise_suppression_strength,
                                );
                            }
                        },
                    );
                }

                setting_divider(ui);

                let gate_pct_val = (self.draft.mic_noise_gate * 100.0).round() as u32;
                setting_row(ui, t.audio_mic_noise_gate, None, |ui| {
                    let mut gate_pct = gate_pct_val;
                    if ui
                        .add(egui::Slider::new(&mut gate_pct, 0..=25).suffix("%"))
                        .changed()
                    {
                        self.draft.mic_noise_gate = gate_pct as f32 / 100.0;
                        self.engine.set_mic_noise_gate(self.draft.mic_noise_gate);
                    }
                });

                setting_divider(ui);

                setting_row(
                    ui,
                    t.audio_mic_separate_track,
                    Some(t.audio_mic_separate_track_desc),
                    |ui| {
                        toggle_switch(ui, &mut self.draft.mic_separate_track, "", false);
                    },
                );
            }
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            egui::CollapsingHeader::new(
                RichText::new(t.video_pro_title)
                    .family(semibold_family())
                    .size(13.0)
                    .color(TEXT_PRIMARY),
            )
            .id_salt("audio_pro_header")
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(8.0);
                setting_row(ui, t.audio_bitrate, None, |ui| {
                    segmented_container(ui, |ui| {
                        for kbps in [128u32, 192, 256, 320] {
                            if segment_pill(
                                ui,
                                self.draft.audio_bitrate_kbps == kbps,
                                &format!("{kbps} kbps"),
                            )
                            .clicked()
                            {
                                self.draft.audio_bitrate_kbps = kbps;
                            }
                        }
                    });
                });
                setting_divider(ui);
                setting_row(ui, t.audio_sync_offset, None, |ui| {
                    if self.draft.audio_offset_ms != 0 && ui.small_button(t.btn_reset).clicked() {
                        self.draft.audio_offset_ms = 0;
                        self.engine.set_audio_offset_ms(0);
                    }
                    if ui
                        .add(
                            egui::Slider::new(&mut self.draft.audio_offset_ms, -200..=200)
                                .step_by(5.0)
                                .suffix(" ms"),
                        )
                        .changed()
                    {
                        self.engine.set_audio_offset_ms(self.draft.audio_offset_ms);
                    }
                });
            });
        });
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let t = tr(lang);
        page_header(ui, t.settings_header, t.settings_subtitle);

        // Card 0: Interface Language (instant live switching, zero engine restart)
        card(ui, |ui| {
            card_section_title(ui, t.settings_lang_title, Some(t.settings_lang_desc));
            let mut chosen = self.draft.language;
            setting_row(ui, t.settings_lang_label, None, |ui| {
                egui::ComboBox::from_id_salt("app_language_combo")
                    .selected_text(app_language_option_label(chosen, lang))
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for opt in [
                            AppLanguage::Auto,
                            AppLanguage::Ru,
                            AppLanguage::En,
                            AppLanguage::Uk,
                            AppLanguage::Pl,
                        ] {
                            ui.selectable_value(
                                &mut chosen,
                                opt,
                                app_language_option_label(opt, lang),
                            );
                        }
                    });
            });
            if chosen != self.draft.language {
                self.apply_language_immediately(chosen);
            }
        });

        ui.add_space(12.0);

        // Card 1: Hotkeys (Medal keycap style)
        card(ui, |ui| {
            card_section_title(ui, t.settings_hotkeys_title, Some(t.settings_hotkeys_desc));

            setting_row(ui, t.hotkey_save, None, |ui| {
                hotkey_keycap_bind_button(
                    ui,
                    &self.draft.hotkey,
                    None,
                    self.binding_hotkey == Some(BindingTarget::SaveReplay),
                    || self.binding_hotkey = Some(BindingTarget::SaveReplay),
                );
            });

            setting_divider(ui);

            setting_row(ui, t.hotkey_record, None, |ui| {
                hotkey_keycap_bind_button(
                    ui,
                    &self.draft.record_hotkey,
                    None,
                    self.binding_hotkey == Some(BindingTarget::DirectRecord),
                    || self.binding_hotkey = Some(BindingTarget::DirectRecord),
                );
            });

            setting_divider(ui);

            setting_row(ui, t.hotkey_overlay, None, |ui| {
                hotkey_keycap_bind_button(
                    ui,
                    &self.draft.overlay_hotkey,
                    None,
                    self.binding_hotkey == Some(BindingTarget::OverlayPanel),
                    || self.binding_hotkey = Some(BindingTarget::OverlayPanel),
                );
            });

            setting_divider(ui);

            setting_row(ui, t.hotkey_mic_mute, None, |ui| {
                if !self.draft.mic_mute_hotkey.trim().is_empty()
                    && ui.small_button(t.hotkey_clear).clicked()
                {
                    self.draft.mic_mute_hotkey.clear();
                }
                hotkey_keycap_bind_button(
                    ui,
                    &self.draft.mic_mute_hotkey,
                    Some(t.hotkey_not_set),
                    self.binding_hotkey == Some(BindingTarget::MicMute),
                    || self.binding_hotkey = Some(BindingTarget::MicMute),
                );
            });
        });

        ui.add_space(12.0);

        // Card 2: Overlay
        card(ui, |ui| {
            card_section_title(ui, t.settings_overlay_title, Some(t.settings_overlay_desc));

            setting_row(ui, t.settings_toasts, Some(t.settings_toasts_desc), |ui| {
                toggle_switch(ui, &mut self.draft.overlay_toasts_enabled, "", false);
                if ui.small_button(t.settings_test_toast).clicked() {
                    if let Some(ref ov) = self.overlay {
                        ov.show_test_toast(
                            t.toast_replay_saved,
                            format!(
                                "{} • ~{:.1} {}",
                                format_duration_short_lang(lang, self.draft.buffer_secs),
                                self.draft.estimated_size_mb(),
                                t.unit_mb
                            ),
                            ToastKind::Saved,
                        );
                    }
                }
            });

            setting_divider(ui);

            setting_row(ui, t.settings_indicator, Some(t.settings_indicator_desc), |ui| {
                toggle_switch(ui, &mut self.draft.overlay_indicator_enabled, "", false);
            });

            setting_divider(ui);

            setting_row(ui, t.settings_corner, None, |ui| {
                egui::ComboBox::from_id_salt("overlay_corner_combo")
                    .selected_text(corner_label(lang, self.draft.overlay_corner))
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        for corner in [
                            OverlayCorner::TopRight,
                            OverlayCorner::TopLeft,
                            OverlayCorner::BottomRight,
                            OverlayCorner::BottomLeft,
                        ] {
                            ui.selectable_value(
                                &mut self.draft.overlay_corner,
                                corner,
                                corner_label(lang, corner),
                            );
                        }
                    });
            });
        });

        ui.add_space(12.0);

        // Card 3: Storage, Autostart & Sound
        card(ui, |ui| {
            card_section_title(ui, t.settings_storage_title, None);

            setting_row(ui, t.settings_output_dir, None, |ui| {
                if ui.button(t.top_open_folder).clicked() {
                    let p = PathBuf::from(self.output_dir_text.trim());
                    let resolved = if p.is_absolute() {
                        p
                    } else {
                        std::env::current_dir().unwrap_or_default().join(p)
                    };
                    open_folder_in_explorer(&resolved);
                }
                if ui.button(t.settings_browse).clicked() {
                    let tx = self.cmd_tx.clone();
                    let ctx_clone = self.ctx.clone();
                    thread::spawn(move || {
                        if let Some(folder) = pick_folder_dialog() {
                            let _ = tx.send(UiCommand::PickedFolder(folder));
                            ctx_clone.request_repaint();
                        }
                    });
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.output_dir_text).desired_width(230.0),
                );
            });

            setting_divider(ui);

            setting_row(
                ui,
                t.settings_max_folder,
                Some(t.settings_max_folder_unlimited),
                |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.draft.max_folder_gb)
                            .range(0..=5000)
                            .speed(1.0)
                            .suffix(format!(" {}", t.unit_gb)),
                    );
                },
            );

            setting_divider(ui);

            setting_row(
                ui,
                t.settings_sort_by_game,
                Some(t.settings_sort_by_game_desc),
                |ui| {
                    toggle_switch(ui, &mut self.draft.sort_by_game_folder, "", false);
                },
            );

            setting_divider(ui);

            setting_row(
                ui,
                t.settings_minimize_tray,
                Some(t.settings_minimize_tray_desc),
                |ui| {
                    toggle_switch(ui, &mut self.draft.minimize_to_tray_on_close, "", false);
                },
            );

            setting_divider(ui);

            setting_row(
                ui,
                t.settings_autostart,
                Some(t.settings_autostart_desc),
                |ui| {
                    toggle_switch(ui, &mut self.draft.autostart, "", false);
                },
            );

            setting_divider(ui);

            setting_row(ui, t.settings_auto_updates, None, |ui| {
                toggle_switch(ui, &mut self.draft.auto_check_updates, "", false);
            });

            setting_divider(ui);

            setting_row(ui, t.settings_sound_on_save, None, |ui| {
                toggle_switch(ui, &mut self.draft.play_sound_on_save, "", false);
            });

            if self.draft.play_sound_on_save {
                setting_divider(ui);

                setting_row(ui, t.settings_sound_preset, None, |ui| {
                    if ui.button(t.settings_sound_test).clicked() {
                        let custom = self.custom_sound_path_text.trim();
                        let custom_path = if custom.is_empty() {
                            None
                        } else {
                            Some(PathBuf::from(custom))
                        };
                        play_save_sound(
                            self.draft.save_sound_preset,
                            self.draft.save_sound_volume,
                            custom_path.as_deref(),
                        );
                    }
                    egui::ComboBox::from_id_salt("save_sound_preset_combo")
                        .selected_text(sound_preset_label(lang, self.draft.save_sound_preset))
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for preset in [
                                SaveSoundPreset::Chime,
                                SaveSoundPreset::Pop,
                                SaveSoundPreset::Shutter,
                                SaveSoundPreset::Custom,
                            ] {
                                ui.selectable_value(
                                    &mut self.draft.save_sound_preset,
                                    preset,
                                    sound_preset_label(lang, preset),
                                );
                            }
                        });
                });

                setting_divider(ui);

                setting_row(ui, t.settings_sound_volume, None, |ui| {
                    let mut vol_pct = (self.draft.save_sound_volume * 100.0).round() as u32;
                    if ui
                        .add(egui::Slider::new(&mut vol_pct, 10..=100).suffix("%"))
                        .changed()
                    {
                        self.draft.save_sound_volume = (vol_pct as f32 / 100.0).clamp(0.1, 1.0);
                    }
                });

                if self.draft.save_sound_preset == SaveSoundPreset::Custom {
                    setting_divider(ui);
                    setting_row(ui, "WAV", None, |ui| {
                        if ui.button(t.settings_browse).clicked() {
                            let tx = self.cmd_tx.clone();
                            let ctx_clone = self.ctx.clone();
                            thread::spawn(move || {
                                if let Some(wav_path) = pick_wav_dialog() {
                                    let _ = tx.send(UiCommand::PickedWav(wav_path));
                                    ctx_clone.request_repaint();
                                }
                            });
                        }
                        ui.add(
                            egui::TextEdit::singleline(&mut self.custom_sound_path_text)
                                .hint_text(".wav...")
                                .desired_width(230.0),
                        );
                    });
                }
            }

            setting_divider(ui);

            // Version, updates & diagnostics
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(format!("rust-replay v{}", env!("CARGO_PKG_VERSION")))
                        .family(semibold_family())
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
                let btn_label = if self.checking_updates {
                    "..."
                } else {
                    t.settings_check_updates
                };
                if ui
                    .add_enabled(
                        !self.checking_updates && self.downloading_update.is_none(),
                        egui::Button::new(btn_label),
                    )
                    .clicked()
                {
                    self.trigger_update_check(false);
                }

                if let Some(ref prog) = self.downloading_update {
                    let frac = prog.fraction().unwrap_or(0.0);
                    let dl_lbl = if prog.total_mb() > 0.01 {
                        format!(
                            "Скачивание {:.0}% ({:.1} / {:.1} МБ)",
                            frac * 100.0,
                            prog.downloaded_mb(),
                            prog.total_mb()
                        )
                    } else {
                        format!("Скачивание {:.1} МБ...", prog.downloaded_mb())
                    };
                    ui.label(
                        RichText::new(dl_lbl)
                            .monospace()
                            .size(11.5)
                            .color(ACCENT_BRAND),
                    );
                } else if let Some(ref upd) = self.available_update {
                    let upd_lbl = if upd.download_url.is_some() {
                        format!("Обновить до {}", upd.tag_name)
                    } else {
                        format!("Открыть {} на GitHub", upd.tag_name)
                    };
                    let upd_btn = egui::Button::new(
                        RichText::new(upd_lbl)
                            .family(semibold_family())
                            .size(12.0)
                            .color(Color32::WHITE),
                    )
                    .fill(ACCENT_BRAND)
                    .corner_radius(CornerRadius::same(6));
                    if ui.add(upd_btn).clicked() {
                        self.start_update_download();
                    }
                }

                if ui
                    .button(t.settings_open_logs_folder)
                    .on_hover_text(t.settings_open_logs_folder_tip)
                    .clicked()
                {
                    open_folder_in_explorer(&local_logs_dir());
                }

                if ui
                    .button(t.settings_copy_log_path)
                    .on_hover_text(t.settings_copy_log_path_tip)
                    .clicked()
                {
                    let log_path = current_log_path();
                    let clean = clean_win_path_string(&log_path);
                    ui.ctx().copy_text(clean.clone());
                    self.set_feedback(format!("{}: {clean}", t.fb_log_path_copied), false);
                }

                if let Some((ref msg, is_err)) = self.update_status {
                    let col = if is_err {
                        Color32::from_rgb(248, 113, 113)
                    } else {
                        ACCENT_GREEN
                    };
                    ui.label(RichText::new(msg).size(11.5).color(col));
                }
            });
        });
    }
}

// ── Library Sidebar Row & 16:9 Clip Card ────────────────────────────────────────────────

fn sidebar_filter_row(
    ui: &mut egui::Ui,
    label: &str,
    count: usize,
    selected: bool,
) -> egui::Response {
    const SIDEBAR_MUTED: Color32 = Color32::from_rgb(139, 145, 161); // #8B91A1
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 29.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let fill = if selected {
            BG_ELEVATED
        } else if resp.hovered() {
            Color32::from_rgb(28, 30, 38)
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            p.rect_filled(rect, CornerRadius::same(6), fill);
        }
        if selected {
            let bar = Rect::from_min_max(
                Pos2::new(rect.left() + 1.0, rect.top() + 5.0),
                Pos2::new(rect.left() + 3.5, rect.bottom() - 5.0),
            );
            p.rect_filled(bar, CornerRadius::same(2), ACCENT_BRAND);
        }

        let text_x = rect.left() + 11.0;
        let count_str = count.to_string();
        let count_galley = p.layout_no_wrap(
            count_str,
            FontId::monospace(10.5),
            if selected { Color32::WHITE } else { TEXT_MUTED },
        );
        let max_label_w = (rect.right() - text_x - count_galley.size().x - 14.0).max(20.0);
        let label_text = truncate_chars(label, ((max_label_w / 6.8) as usize).max(6));
        let font = if selected {
            FontId::new(12.0, semibold_family())
        } else {
            FontId::proportional(12.0)
        };
        let label_col = if selected {
            Color32::WHITE
        } else if resp.hovered() {
            TEXT_PRIMARY
        } else {
            SIDEBAR_MUTED
        };
        p.text(
            Pos2::new(text_x, rect.center().y),
            Align2::LEFT_CENTER,
            label_text,
            font,
            label_col,
        );

        p.galley(
            Pos2::new(
                rect.right() - count_galley.size().x - 8.0,
                rect.center().y - count_galley.size().y * 0.5,
            ),
            count_galley,
            if selected { Color32::WHITE } else { TEXT_MUTED },
        );
    }
    resp
}

enum ClipCardAction {
    None,
    OpenPreview,
    Edit,
    Compress,
    Copy,
    Reveal,
    Delete,
}

fn preview_toolbar_button(
    ui: &mut egui::Ui,
    icon: MiniIcon,
    label: &str,
    active: bool,
    tooltip: &str,
) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::new(12.0, semibold_family()),
        if active { Color32::WHITE } else { TEXT_PRIMARY },
    );
    let w = (galley.size().x + 34.0).ceil();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 28.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let (fill, border, fg) = if active {
            (ACCENT_BRAND_SOFT, ACCENT_BRAND, ACCENT_BRAND)
        } else if hovered {
            (BG_ELEVATED, BORDER_HOVER, TEXT_PRIMARY)
        } else {
            (BG_SUBBAR, BORDER_SUBTLE, TEXT_SECONDARY)
        };
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(7), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(7),
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        draw_mini_icon(p, Pos2::new(rect.left() + 14.0, rect.center().y), icon, fg);
        let text_col = if active || hovered {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };
        p.galley(
            Pos2::new(rect.left() + 24.0, rect.center().y - galley.size().y * 0.5),
            galley,
            text_col,
        );
    }
    resp.on_hover_text(tooltip)
}

fn render_clip_card(
    ui: &mut egui::Ui,
    clip: &LibraryClip,
    note: Option<&str>,
    card_w: f32,
    thumb_tex: Option<&egui::TextureHandle>,
    is_copied: bool,
    lang: Language,
) -> ClipCardAction {
    let t = tr(lang);
    let mut action = ClipCardAction::None;
    let card_id = ui.make_persistent_id(("clip_card", &clip.path));
    let hovered = ui.ctx().data(|d| d.get_temp::<bool>(card_id).unwrap_or(false));

    let border = if hovered {
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 77, 46, 150))
    } else {
        Stroke::new(1.0, BORDER_SUBTLE)
    };

    let frame_resp = Frame::new()
        .fill(BG_CARD)
        .stroke(border)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ui.set_width(card_w);

            // 16:9 Thumbnail Area
            let thumb_h = (card_w * 9.0 / 16.0).round();
            let (thumb_rect, thumb_resp) =
                ui.allocate_exact_size(Vec2::new(card_w, thumb_h), Sense::click());
            let p = ui.painter();
            let top_cr = CornerRadius {
                nw: 10,
                ne: 10,
                sw: 0,
                se: 0,
            };

            if let Some(tex) = thumb_tex {
                p.rect_filled(thumb_rect, top_cr, Color32::from_rgb(11, 12, 16));
                p.image(
                    tex.id(),
                    thumb_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                p.rect_filled(thumb_rect, top_cr, Color32::from_rgb(16, 18, 24));
                let cc = thumb_rect.center();
                p.circle_filled(cc, 18.0, Color32::from_rgba_unmultiplied(255, 255, 255, 10));
                let tri = vec![
                    Pos2::new(cc.x - 4.0, cc.y - 6.0),
                    Pos2::new(cc.x + 7.0, cc.y),
                    Pos2::new(cc.x - 4.0, cc.y + 6.0),
                ];
                p.add(Shape::convex_polygon(tri, TEXT_MUTED, Stroke::NONE));
            }

            // Subtle dark bottom gradient vignette for legible corner badges
            let vig_rect = Rect::from_min_max(
                Pos2::new(thumb_rect.left(), thumb_rect.bottom() - 34.0),
                thumb_rect.max,
            );
            p.rect_filled(
                vig_rect,
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(8, 9, 12, 130),
            );

            // Top-left game pill badge
            let game_col = game_accent_color(&clip.game_name);
            draw_overlay_pill(
                p,
                Pos2::new(thumb_rect.left() + 8.0, thumb_rect.top() + 8.0),
                Align2::LEFT_TOP,
                &clip.game_name,
                game_col,
                Color32::from_rgba_unmultiplied(13, 14, 18, 200),
            );

            // Bottom-left file size pill
            draw_overlay_pill(
                p,
                Pos2::new(thumb_rect.left() + 8.0, thumb_rect.bottom() - 8.0),
                Align2::LEFT_BOTTOM,
                &format_bytes_human(clip.size_bytes),
                TEXT_PRIMARY,
                Color32::from_rgba_unmultiplied(13, 14, 18, 200),
            );

            // Bottom-right duration pill
            if clip.duration_secs > 0.1 {
                draw_overlay_pill(
                    p,
                    Pos2::new(thumb_rect.right() - 8.0, thumb_rect.bottom() - 8.0),
                    Align2::RIGHT_BOTTOM,
                    &format_clip_duration(clip.duration_secs),
                    Color32::WHITE,
                    Color32::from_rgba_unmultiplied(13, 14, 18, 215),
                );
            }

            // Hover play overlay
            if thumb_resp.hovered() {
                p.rect_filled(
                    thumb_rect,
                    top_cr,
                    Color32::from_rgba_unmultiplied(14, 15, 19, 68),
                );
                let cc = thumb_rect.center();
                p.circle_filled(cc, 22.0, Color32::from_rgba_unmultiplied(255, 77, 46, 220));
                let tri = vec![
                    Pos2::new(cc.x - 5.0, cc.y - 7.5),
                    Pos2::new(cc.x + 8.5, cc.y),
                    Pos2::new(cc.x - 5.0, cc.y + 7.5),
                ];
                p.add(Shape::convex_polygon(tri, Color32::WHITE, Stroke::NONE));
            }

            if thumb_resp.on_hover_text(t.player_open_preview_tip).clicked() {
                action = ClipCardAction::OpenPreview;
            }

            // Card footer (1-line title + 1-line date/resolution + optional 1-line note; actions on hover)
            Frame::new()
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    let inner_w = (card_w - 20.0).max(40.0);
                    ui.set_min_width(inner_w);
                    ui.set_max_width(inner_w);
                    let show_actions = hovered || is_copied;
                    let text_budget = if show_actions {
                        (inner_w - 142.0).max(40.0)
                    } else {
                        inner_w
                    };
                    let max_chars = (text_budget / 6.8).max(8.0) as usize;

                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.set_max_width(text_budget);
                            let title = truncate_chars(&clip.filename, max_chars);
                            let title_resp = ui.add(
                                egui::Label::new(
                                    RichText::new(title)
                                        .family(semibold_family())
                                        .size(12.0)
                                        .color(TEXT_PRIMARY),
                                )
                                .truncate()
                                .sense(Sense::click()),
                            );
                            if title_resp.on_hover_text(&clip.filename).clicked() {
                                action = ClipCardAction::OpenPreview;
                            }
                            let sub = match &clip.meta_summary {
                                Some(m) => format!("{} • {m}", clip.timestamp_label),
                                None => clip.timestamp_label.clone(),
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(truncate_chars(&sub, max_chars + 6))
                                        .size(10.5)
                                        .color(TEXT_MUTED),
                                )
                                .truncate(),
                            );
                        });

                        if show_actions {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                if mini_icon_button(ui, MiniIcon::Trash, t.card_delete_tip)
                                    .clicked()
                                {
                                    action = ClipCardAction::Delete;
                                }
                                if mini_icon_button(ui, MiniIcon::Folder, t.card_reveal_tip)
                                    .clicked()
                                {
                                    action = ClipCardAction::Reveal;
                                }
                                if mini_icon_button(ui, MiniIcon::Compress, t.card_compress_tip)
                                    .clicked()
                                {
                                    action = ClipCardAction::Compress;
                                }
                                let copy_tip = if is_copied {
                                    t.card_copied
                                } else {
                                    t.card_copy_tip
                                };
                                if mini_icon_button(
                                    ui,
                                    MiniIcon::Copy { copied: is_copied },
                                    copy_tip,
                                )
                                .clicked()
                                {
                                    action = ClipCardAction::Copy;
                                }
                                if mini_icon_button(ui, MiniIcon::Edit, t.card_edit_tip).clicked() {
                                    action = ClipCardAction::Edit;
                                }
                            });
                        }
                    });

                    if let Some(note_text) = note {
                        ui.add_space(2.0);
                        let note_chars = (inner_w / 6.2).max(12.0) as usize;
                        let note_resp = ui.add(
                            egui::Label::new(
                                RichText::new(truncate_chars(note_text, note_chars))
                                    .size(10.5)
                                    .color(Color32::from_rgb(208, 213, 224)),
                            )
                            .truncate()
                            .sense(Sense::click()),
                        );
                        if note_resp.on_hover_text(note_text).clicked() {
                            action = ClipCardAction::Edit;
                        }
                    }
                });
        })
        .response;

    let now_hovered = ui.rect_contains_pointer(frame_resp.rect);
    if now_hovered != hovered {
        ui.ctx().data_mut(|d| d.insert_temp(card_id, now_hovered));
    }

    action
}

fn draw_overlay_pill(
    painter: &egui::Painter,
    anchor: Pos2,
    align: Align2,
    text: &str,
    fg: Color32,
    bg: Color32,
) {
    let galley = painter.layout_no_wrap(
        text.to_string(),
        FontId::new(10.5, semibold_family()),
        fg,
    );
    let size = galley.size() + Vec2::new(12.0, 5.0);
    let rect = align.anchor_size(anchor, size);
    painter.rect_filled(rect, CornerRadius::same(5), bg);
    painter.galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        fg,
    );
}

fn format_playback_speed(speed: f32) -> String {
    if (speed - 0.25).abs() < 0.01 {
        "0.25x".to_string()
    } else if (speed - 0.75).abs() < 0.01 {
        "0.75x".to_string()
    } else {
        format!("{speed:.1}x")
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}

// ── Library Scanner & Helpers ───────────────────────────────────────────────────────────

fn extract_game_name(root_dir: &Path, clip_path: &Path, filename: &str) -> String {
    // If organized into game subfolders (`<root>/<Game>/<clip>.mp4`), use subfolder name.
    if let Ok(rel) = clip_path.strip_prefix(root_dir) {
        let mut comps = rel.components();
        if let (Some(first), Some(_second)) = (comps.next(), comps.next()) {
            let folder = first.as_os_str().to_string_lossy().trim().to_string();
            if !folder.is_empty() {
                return folder;
            }
        }
    }
    let stem = filename.strip_suffix(".mp4").unwrap_or(filename);
    let raw = stem.split('_').next().unwrap_or("Desktop");
    if raw.is_empty() || raw.chars().all(|c| c.is_ascii_digit() || c == '-') {
        "Desktop".to_string()
    } else {
        raw.to_string()
    }
}

fn scan_library_clips(
    dir: &Path,
    limit: usize,
    meta_cache: &mut ClipMetaCache,
) -> (Vec<LibraryClip>, Vec<(String, usize)>, u64) {
    let mut files = collect_mp4_files(dir);
    let total_bytes: u64 = files.iter().map(|(_, sz, _)| *sz).sum();
    files.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut game_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut clips = Vec::with_capacity(files.len().min(limit));
    let mut active_keys: std::collections::HashSet<(PathBuf, u64, u64)> =
        std::collections::HashSet::with_capacity(files.len().min(limit));
    let mut cache_dirty = false;

    for (modified, size, path) in files.into_iter().take(limit) {
        let dt: DateTime<Local> = modified.into();
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let game_name = extract_game_name(dir, &path, &filename);
        *game_counts.entry(game_name.clone()).or_insert(0) += 1;

        let mtime_secs = system_time_to_unix_secs(modified);
        let cache_key = (path.clone(), size, mtime_secs);
        active_keys.insert(cache_key.clone());
        let parsed_meta = if let Some(cached) = meta_cache.entries.get(&cache_key) {
            cached.clone()
        } else {
            let parsed = peek_mp4_metadata(&path);
            if meta_cache.entries.len() > 512 {
                meta_cache.entries.clear();
            }
            meta_cache.entries.insert(cache_key, parsed.clone());
            cache_dirty = true;
            parsed
        };

        let duration_secs = parsed_meta
            .as_ref()
            .map(|m| m.duration_secs)
            .unwrap_or(0.0);
        let meta_summary = parsed_meta
            .as_ref()
            .map(Mp4ClipMeta::summary_label)
            .filter(|s| !s.is_empty());

        clips.push(LibraryClip {
            path,
            filename,
            game_name,
            timestamp_label: dt.format("%d.%m.%Y %H:%M").to_string(),
            size_bytes: size,
            modified,
            duration_secs,
            meta_summary,
        });
    }

    let before_prune = meta_cache.entries.len();
    meta_cache.entries.retain(|k, _| active_keys.contains(k));
    if meta_cache.entries.len() != before_prune {
        cache_dirty = true;
    }
    if cache_dirty {
        meta_cache.save();
    }

    let mut games: Vec<(String, usize)> = game_counts.into_iter().collect();
    games.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    (clips, games, total_bytes)
}

fn paint_waveform_bars(
    painter: &egui::Painter,
    rect: Rect,
    peaks: &[f32],
    playhead_x: Option<f32>,
    played_color: Color32,
    unplayed_color: Color32,
) {
    if peaks.is_empty() || rect.width() < 8.0 || rect.height() < 4.0 {
        return;
    }
    let max_bars = ((rect.width() / 3.0).floor() as usize).clamp(16, peaks.len());
    let step_w = rect.width() / max_bars as f32;
    let bar_w = (step_w * 0.65).clamp(1.2, 3.0);
    let mid_y = rect.center().y;
    let half_h = rect.height() * 0.5;

    for i in 0..max_bars {
        let s0 = i * peaks.len() / max_bars;
        let s1 = ((i + 1) * peaks.len() / max_bars).max(s0 + 1).min(peaks.len());
        let peak = peaks[s0..s1]
            .iter()
            .copied()
            .fold(0.0f32, f32::max)
            .clamp(0.0, 1.0);
        let h = (peak * half_h).max(1.2);
        let cx = rect.left() + (i as f32 + 0.5) * step_w;
        let col = match playhead_x {
            Some(px) if cx <= px => played_color,
            _ => unplayed_color,
        };
        let bar = Rect::from_min_max(
            Pos2::new(cx - bar_w * 0.5, mid_y - h),
            Pos2::new(cx + bar_w * 0.5, mid_y + h),
        );
        painter.rect_filled(bar, CornerRadius::same(1), col);
    }
}

fn egui_key_to_hotkey_name(key: Key) -> Option<&'static str> {
    Some(match key {
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        Key::A => "A",
        Key::B => "B",
        Key::C => "C",
        Key::D => "D",
        Key::E => "E",
        Key::F => "F",
        Key::G => "G",
        Key::H => "H",
        Key::I => "I",
        Key::J => "J",
        Key::K => "K",
        Key::L => "L",
        Key::M => "M",
        Key::N => "N",
        Key::O => "O",
        Key::P => "P",
        Key::Q => "Q",
        Key::R => "R",
        Key::S => "S",
        Key::T => "T",
        Key::U => "U",
        Key::V => "V",
        Key::W => "W",
        Key::X => "X",
        Key::Y => "Y",
        Key::Z => "Z",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::Insert => "Insert",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        _ => return None,
    })
}

fn local_logs_dir() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app_data).join("rust-replay");
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn current_log_path() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let local_log = PathBuf::from(local_app_data)
            .join("rust-replay")
            .join("rust-replay.log");
        if local_log.exists() {
            return local_log;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join("rust-replay.log");
            if beside.exists() {
                return beside;
            }
        }
    }
    local_logs_dir().join("rust-replay.log")
}

fn configure_fonts_and_theme(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    fonts.font_data.insert(
        "inter_regular".to_string(),
        Arc::new(FontData::from_static(INTER_REGULAR_TTF)),
    );
    fonts.font_data.insert(
        "inter_semibold".to_string(),
        Arc::new(FontData::from_static(INTER_SEMIBOLD_TTF)),
    );

    if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
        prop.insert(0, "inter_regular".to_string());
    }

    fonts.families.insert(
        semibold_family(),
        vec!["inter_semibold".to_string(), "inter_regular".to_string()],
    );

    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let fonts_dir = PathBuf::from(windir).join("Fonts");
    let mono_bytes = std::fs::read(fonts_dir.join("CascadiaMono.ttf"))
        .or_else(|_| std::fs::read(fonts_dir.join("consola.ttf")))
        .ok();
    if let Some(bytes) = mono_bytes {
        fonts.font_data.insert(
            "system_mono".to_string(),
            Arc::new(FontData::from_owned(bytes)),
        );
        if let Some(mono) = fonts.families.get_mut(&FontFamily::Monospace) {
            mono.insert(0, "system_mono".to_string());
            mono.push("inter_regular".to_string());
        }
    } else if let Some(mono) = fonts.families.get_mut(&FontFamily::Monospace) {
        mono.insert(0, "inter_regular".to_string());
    }

    ctx.set_fonts(fonts);

    ctx.all_styles_mut(|style| {
        use egui::TextStyle;
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::new(19.0, semibold_family()));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(13.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(12.0));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(11.5));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(11.5));
        style.spacing.button_padding = Vec2::new(10.0, 5.0);
    });

    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_BASE;
    visuals.panel_fill = BG_BASE;
    visuals.extreme_bg_color = BG_RAIL;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(44, 48, 60);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HOVER);
    visuals.widgets.active.bg_fill = ACCENT_BRAND;
    visuals.selection.bg_fill = ACCENT_BRAND;
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_BRAND);
    ctx.set_visuals(visuals);
}

#[allow(clippy::type_complexity)]
fn setup_tray(
    ctx: &egui::Context,
    cmd_tx: &mpsc::Sender<UiCommand>,
    hotkey_label: &str,
    is_running: bool,
    lang: Language,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
) -> (
    Option<TrayIcon>,
    Option<MenuItem>,
    Option<MenuItem>,
    Option<MenuItem>,
    Option<MenuItem>,
    Option<MenuItem>,
) {
    let t = tr(lang);
    let save_item = MenuItem::new(format!("{} ({hotkey_label})", t.tray_save_replay), true, None);
    let toggle_text = if is_running { t.tray_pause } else { t.tray_resume };
    let toggle_item = MenuItem::new(toggle_text, true, None);
    let settings_item = MenuItem::new(t.tray_open_app, true, None);
    let folder_item = MenuItem::new(t.tray_open_folder, true, None);
    let exit_item = MenuItem::new(t.tray_exit, true, None);

    let menu = Menu::new();
    let _ = menu.append(&save_item);
    let _ = menu.append(&toggle_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&settings_item);
    let _ = menu.append(&folder_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&exit_item);

    let save_id: MenuId = save_item.id().clone();
    let toggle_id: MenuId = toggle_item.id().clone();
    let settings_id: MenuId = settings_item.id().clone();
    let folder_id: MenuId = folder_item.id().clone();
    let exit_id: MenuId = exit_item.id().clone();

    {
        let tx = cmd_tx.clone();
        let egui_ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            let open_requested = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if open_requested {
                let _ = tx.send(UiCommand::ShowWindow);
                egui_ctx.request_repaint();
            }
        }));
    }

    {
        let tx = cmd_tx.clone();
        let egui_ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let cmd = if event.id == save_id {
                Some(UiCommand::SaveReplay)
            } else if event.id == toggle_id {
                Some(UiCommand::ToggleRecording)
            } else if event.id == settings_id {
                Some(UiCommand::ShowWindow)
            } else if event.id == folder_id {
                Some(UiCommand::OpenFolder)
            } else if event.id == exit_id {
                Some(UiCommand::Exit)
            } else {
                None
            };
            if let Some(c) = cmd {
                let _ = tx.send(c);
                egui_ctx.request_repaint();
            }
        }));
    }

    let icon = match Icon::from_rgba(rgba, width, height) {
        Ok(i) => i,
        Err(err) => {
            error!(?err, "Failed to build RGBA tray icon");
            return (None, None, None, None, None, None);
        }
    };

    match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(t.tray_tooltip)
        .with_icon(icon)
        .build()
    {
        Ok(tray) => {
            info!("System tray icon initialized");
            (
                Some(tray),
                Some(save_item),
                Some(toggle_item),
                Some(settings_item),
                Some(folder_item),
                Some(exit_item),
            )
        }
        Err(err) => {
            error!(?err, "Failed to create system tray icon");
            (None, None, None, None, None, None)
        }
    }
}

fn clean_win_path_string(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn open_folder_in_explorer(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let clean = clean_win_path_string(dir);
    if let Err(err) = Command::new("explorer").arg(&clean).spawn() {
        warn!(path = %clean, error = %err, "Failed to open folder in Explorer");
    }
}

fn open_file_with_default_app(path: &Path) {
    let clean = clean_win_path_string(path);
    if let Err(err) = Command::new("explorer").arg(&clean).spawn() {
        warn!(path = %clean, error = %err, "Failed to open replay file");
    }
}

fn reveal_file_in_explorer(path: &Path) {
    use std::os::windows::process::CommandExt;
    let clean = clean_win_path_string(path);
    let raw = format!("/select,\"{clean}\"");
    if let Err(err) = Command::new("explorer").raw_arg(&raw).spawn() {
        warn!(path = %clean, error = %err, "Failed to reveal replay in Explorer");
    }
}

fn pick_folder_dialog() -> Option<PathBuf> {
    pick_filesystem_dialog(true)
}

fn pick_wav_dialog() -> Option<PathBuf> {
    pick_filesystem_dialog(false)
}

fn pick_filesystem_dialog(pick_folders: bool) -> Option<PathBuf> {
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let com_init = hr.is_ok();

    let picked = (|| -> Option<PathBuf> {
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()? };
        unsafe {
            let mut opts = dialog.GetOptions().ok()? | FOS_FORCEFILESYSTEM;
            if pick_folders {
                opts |= FOS_PICKFOLDERS;
            }
            dialog.SetOptions(opts).ok()?;
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path_str = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path_str.map(PathBuf::from)
        }
    })();

    if com_init {
        unsafe {
            CoUninitialize();
        }
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_eta_tracker_skips_warmup_and_formats_speed_and_remaining_time() {
        let t0 = Instant::now();
        let mut tracker = CompressEtaTracker::new(120.0, t0);

        // During the first 1.5 s warm-up, ETA must stay hidden to avoid jumpy estimates.
        assert!(tracker.update(0.05, t0 + Duration::from_millis(800)).is_none());
        assert_eq!(format_compress_progress_label(0.05, None), "5%");

        // After 2.0 s at 4% of 120 s (= 4.8 s processed -> 2.4x speed, 115.2 s left -> ~48 s).
        let snap1 = tracker
            .update(0.04, t0 + Duration::from_secs(2))
            .expect("ETA should activate after warm-up");
        assert!((snap1.speed_x - 2.4).abs() < 0.05, "speed={}", snap1.speed_x);
        assert!((snap1.eta_secs - 48.0).abs() < 1.5, "eta={}", snap1.eta_secs);
        assert_eq!(
            format_compress_progress_label(0.04, Some(snap1)),
            "4% • ~48 с • 2.4x"
        );

        // Minute formatting (> 60 s) and NaN/inf resilience.
        assert_eq!(format_eta_duration(75.0), "~1 мин 15 с");
        assert_eq!(format_eta_duration(120.0), "~2 мин");
        assert_eq!(format_eta_duration(0.2), "<1 с");
        assert_eq!(format_eta_duration(f64::NAN), "—");
        assert_eq!(format_eta_duration(f64::INFINITY), "—");

        let mut inf_tracker = CompressEtaTracker::new(f64::INFINITY, t0);
        assert!(inf_tracker.update(f64::NAN, t0 + Duration::from_secs(3)).is_none());
        let ok = inf_tracker
            .update(0.5, t0 + Duration::from_secs(3))
            .expect("finite clamped duration should still compute ETA");
        assert!(ok.eta_secs.is_finite() && ok.speed_x.is_finite());
    }

    #[test]
    fn clip_meta_disk_cache_roundtrip_and_corrupt_json_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "rust-replay-meta-cache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        let cache_file = dir.join("clip_meta_cache.json");

        // 1. Roundtrip with Cyrillic/spaces path + Some(meta) + None.
        let mut cache = ClipMetaCache::load_from(cache_file.clone());
        assert!(cache.entries.is_empty());
        let p1 = PathBuf::from(r"E:\откаты\cs 2\клип_1.mp4");
        let p2 = PathBuf::from(r"E:\откаты\broken.mp4");
        cache.entries.insert(
            (p1.clone(), 12_345_678, 1_767_200_000),
            Some(Mp4ClipMeta {
                width: 2560,
                height: 1440,
                fps: 60,
                codec: "AV1".to_string(),
                duration_secs: 45.25,
                audio_track_count: 2,
            }),
        );
        cache.entries.insert((p2.clone(), 512, 1_767_200_010), None);
        cache.save();

        let reloaded = ClipMetaCache::load_from(cache_file.clone());
        assert_eq!(reloaded.entries.len(), 2);
        let m1 = reloaded
            .entries
            .get(&(p1, 12_345_678, 1_767_200_000))
            .and_then(|v| v.as_ref())
            .expect("reloaded metadata for p1");
        assert_eq!(m1.width, 2560);
        assert_eq!(m1.height, 1440);
        assert_eq!(m1.fps, 60);
        assert_eq!(m1.codec, "AV1");
        assert!((m1.duration_secs - 45.25).abs() < 0.01);
        assert_eq!(m1.audio_track_count, 2);
        assert!(
            reloaded
                .entries
                .get(&(p2, 512, 1_767_200_010))
                .is_some_and(Option::is_none)
        );

        // 2. Corrupt / truncated JSON falls back silently to empty cache without panicking.
        std::fs::write(&cache_file, b"[{\"p\":\"broken\",\"s\":123").expect("write corrupt json");
        let fallback = ClipMetaCache::load_from(cache_file);
        assert!(fallback.entries.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
