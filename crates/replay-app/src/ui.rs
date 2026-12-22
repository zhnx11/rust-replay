use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use eframe::egui::{
    self, Align, Color32, CornerRadius, Event, FontData, FontDefinitions, FontFamily, Frame, Key,
    Layout, Margin, Pos2, Rect, RichText, Stroke, Vec2, ViewportBuilder, ViewportCommand,
};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tracing::{error, info, warn};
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
    AppConfig, AudioModeConfig, CaptureBackendChoice, CaptureSource, CodecChoice, ColorRangeMode,
    EncoderLatencyMode, OutputResolution, OverlayCorner, RateControlMode, SaveSoundPreset,
    SavedReplayInfo, ScaleMode,
};
use replay_media::{collect_mp4_files, peek_mp4_metadata};

use crate::engine::{ReplayEngine, SaveSoundSettings};
use crate::overlay::{OverlayAction, OverlayManager, ToastKind};
use crate::platform::{
    UpdateCheckResult, apply_autostart, check_github_latest_release, copy_file_to_clipboard,
    delete_file_to_recycle_bin, open_url_in_browser, parse_hotkey, play_save_sound,
};

const HOTKEY_DEBOUNCE: Duration = Duration::from_millis(450);
const SAVE_HOTKEY_DEBOUNCE: Duration = Duration::from_secs(1);
const WINDOW_W: f32 = 916.0;
const WINDOW_H: f32 = 636.0;

// ── Embedded Brand Assets & Inter Typography (zero external files needed) ────────────────
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icon_256.png");
const INTER_REGULAR_TTF: &[u8] = include_bytes!("../../../assets/fonts/Inter-Regular.ttf");
const INTER_SEMIBOLD_TTF: &[u8] = include_bytes!("../../../assets/fonts/Inter-SemiBold.ttf");

// ── Modern Dark Palette (Discord / Linear / Windows 11 Dark) ─────────────────────────────
const BG_BASE: Color32 = Color32::from_rgb(14, 17, 23); // #0E1117
const BG_SIDEBAR: Color32 = Color32::from_rgb(11, 14, 19); // #0B0E13
const BG_CARD: Color32 = Color32::from_rgb(22, 27, 34); // #161B22
const BG_ELEVATED: Color32 = Color32::from_rgb(28, 34, 43);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(38, 44, 54); // #262C36
const ACCENT_BLUE: Color32 = Color32::from_rgb(59, 130, 246); // #3B82F6
const ACCENT_BRAND: Color32 = Color32::from_rgb(249, 115, 22); // #F97316 (neon orange brand accent)
const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68); // #EF4444
const TEXT_PRIMARY: Color32 = Color32::from_rgb(240, 246, 252);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(139, 148, 158);
const TEXT_MUTED: Color32 = Color32::from_rgb(110, 118, 129);

type ClipMetaCache = HashMap<(PathBuf, u64, SystemTime), Option<String>>;

fn semibold_family() -> FontFamily {
    FontFamily::Name("semibold".into())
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
enum NavTab {
    Home,
    Video,
    Audio,
    OverlayGeneral,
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
struct RecentReplay {
    path: PathBuf,
    filename: String,
    timestamp_label: String,
    size_mb: f64,
    meta_tooltip: Option<String>,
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
    UpdateCheckFinished(Result<UpdateCheckResult, String>),
    Exit,
}

/// Manages the dedicated Win32 message-pump thread for all global hotkeys:
/// Save Replay (`Alt+F10`), Direct Recording (`Alt+F9`), Quick Overlay (`Alt+F8`),
/// and optional Mic Mute (e.g. `Ctrl+M`). Reports any registration conflicts cleanly.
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
) -> Result<()> {
    let (window_icon, tray_rgba, tray_w, tray_h, brand_logo_image) = load_embedded_brand_icons();

    let (scr_w, scr_h) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN).max(1280) as f32,
            GetSystemMetrics(SM_CYSCREEN).max(720) as f32,
        )
    };
    let pos_x = ((scr_w - WINDOW_W) * 0.5).max(40.0);
    let pos_y = ((scr_h - WINDOW_H) * 0.5).max(40.0);

    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("rust-replay")
            .with_inner_size([WINDOW_W, WINDOW_H])
            .with_min_inner_size([780.0, 520.0])
            .with_position(Pos2::new(pos_x, pos_y))
            .with_resizable(true)
            .with_maximized(false)
            .with_visible(false)
            .with_icon(window_icon),
        ..Default::default()
    };

    eframe::run_native(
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
            );
            Ok(Box::new(app))
        }),
    )
    .map_err(|err| anyhow::anyhow!("eframe::run_native failed: {err}"))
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
    microphones: Vec<AudioDeviceInfo>,
    output_devices: Vec<AudioDeviceInfo>,
    audio_session_apps: Vec<AudioSessionAppInfo>,
    default_output_hands_free: bool,
    default_mic_hands_free: bool,
    available_windows: Vec<WindowInfo>,
    recent_replays: Vec<RecentReplay>,
    clip_meta_cache: ClipMetaCache,
    brand_logo_tex: egui::TextureHandle,
    cmd_tx: mpsc::Sender<UiCommand>,
    cmd_rx: mpsc::Receiver<UiCommand>,
    hotkey_controller: Option<HotkeyController>,
    hotkey_conflicts: Vec<(String, String)>,
    overlay: Option<OverlayManager>,
    _tray_icon: Option<TrayIcon>,
    save_menu_item: Option<MenuItem>,
    toggle_menu_item: Option<MenuItem>,
    window_visible: bool,
    is_restarting: bool,
    exiting: bool,
    ui_feedback: Option<(String, bool)>,
    copied_clip_feedback: Option<(PathBuf, Instant)>,
    checking_updates: bool,
    update_status: Option<(String, bool)>,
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
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>();
        let microphones = enumerate_microphones();
        let output_devices = enumerate_output_devices();
        let audio_session_apps = enumerate_audio_session_apps();
        let default_output_hands_free = default_device_is_hands_free(false);
        let default_mic_hands_free = default_device_is_hands_free(true);
        let available_windows = enumerate_windows();
        let mut clip_meta_cache = ClipMetaCache::new();
        let recent_replays =
            scan_recent_replays(&config.resolved_output_dir(), 5, &mut clip_meta_cache);

        let (ov_action_tx, ov_action_rx) = mpsc::channel::<OverlayAction>();
        let overlay = match OverlayManager::start(ov_action_tx) {
            Ok(mgr) => {
                mgr.update_settings(
                    config.overlay_toasts_enabled,
                    config.overlay_indicator_enabled,
                    config.overlay_corner,
                );
                mgr.update_state(engine.is_running(), false, engine.is_mic_muted());
                Some(mgr)
            }
            Err(err) => {
                warn!(error = %err, "Could not start native overlay");
                None
            }
        };

        {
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
                .ok();
        }

        {
            let tx = cmd_tx.clone();
            let egui_ctx = ctx.clone();
            engine.set_on_saved_callback(Arc::new(move |info| {
                let _ = tx.send(UiCommand::ReplaySaved(info));
                egui_ctx.request_repaint();
            }));
        }

        {
            let tx = cmd_tx.clone();
            let egui_ctx = ctx.clone();
            engine.set_on_save_error_callback(Arc::new(move |err_msg| {
                let _ = tx.send(UiCommand::ReplaySaveFailed(err_msg));
                egui_ctx.request_repaint();
            }));
        }

        let (tray_icon, save_menu_item, toggle_menu_item) = setup_tray(
            &ctx,
            &cmd_tx,
            &config.hotkey,
            engine.is_running(),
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

        Self {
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
            active_tab: NavTab::Home,
            binding_hotkey: None,
            microphones,
            output_devices,
            audio_session_apps,
            default_output_hands_free,
            default_mic_hands_free,
            available_windows,
            recent_replays,
            clip_meta_cache,
            brand_logo_tex,
            cmd_tx,
            cmd_rx,
            hotkey_controller,
            hotkey_conflicts,
            overlay,
            _tray_icon: tray_icon,
            save_menu_item,
            toggle_menu_item,
            window_visible: false,
            is_restarting: false,
            exiting: false,
            ui_feedback: None,
            copied_clip_feedback: None,
            checking_updates: false,
            update_status: None,
        }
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
        let mut draft_normalized = self.draft.clone();
        let dir_trimmed = self.output_dir_text.trim();
        draft_normalized.output_dir = if dir_trimmed.is_empty() {
            PathBuf::from("replays")
        } else {
            PathBuf::from(dir_trimmed)
        };
        let wav_trimmed = self.custom_sound_path_text.trim();
        draft_normalized.save_sound_custom_path = if wav_trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(wav_trimmed))
        };
        draft_normalized != self.active_config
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
                    self.recent_replays = scan_recent_replays(
                        &self.active_config.resolved_output_dir(),
                        5,
                        &mut self.clip_meta_cache,
                    );
                    self.window_visible = true;
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    ctx.request_repaint();
                }
                UiCommand::SaveReplay => {
                    self.engine.save_replay();
                }
                UiCommand::ToggleDirectRecording => {
                    self.toggle_direct_recording();
                }
                UiCommand::ReplaySaved(info) => {
                    info!(path = %info.path.display(), "UI notified of saved clip");
                    self.recent_replays = scan_recent_replays(
                        &self.active_config.resolved_output_dir(),
                        5,
                        &mut self.clip_meta_cache,
                    );
                    self.ui_feedback = Some((
                        format!(
                            "{} ({:.1} МБ)",
                            if info.is_direct_recording {
                                "Запись сохранена"
                            } else {
                                "Откат сохранён"
                            },
                            info.size_mb
                        ),
                        false,
                    ));
                    if let Some(ref ov) = self.overlay {
                        let st = self.engine.status();
                        ov.update_state(
                            st.is_recording,
                            st.is_direct_recording,
                            self.engine.is_mic_muted(),
                        );
                        let title = if info.is_direct_recording {
                            "Запись сохранена"
                        } else {
                            "Откат сохранён"
                        };
                        let dur_label = format_duration_short(info.duration_secs.round() as u32);
                        ov.show_toast(
                            title,
                            format!("{dur_label} • {:.1} МБ", info.size_mb),
                            ToastKind::Saved,
                        );
                    }
                }
                UiCommand::ReplaySaveFailed(reason) => {
                    warn!(reason = %reason, "UI notified of replay save failure");
                    self.ui_feedback = Some((format!("Ошибка сохранения: {reason}"), true));
                    if let Some(ref ov) = self.overlay {
                        let short_reason: String = reason.chars().take(48).collect();
                        ov.show_toast("Ошибка сохранения", short_reason, ToastKind::Error);
                    }
                }
                UiCommand::ToggleRecording => {
                    self.toggle_recording();
                }
                UiCommand::ToggleMicMute => {
                    let muted = self.engine.toggle_mic_mute();
                    if let Some(ref ov) = self.overlay {
                        let st = self.engine.status();
                        ov.update_state(st.is_recording, st.is_direct_recording, muted);
                        ov.show_toast(
                            if muted {
                                "Микрофон выключен"
                            } else {
                                "Микрофон включён"
                            },
                            "Быстрая панель",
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
                    match res {
                        Ok(()) => {
                            if let Some(ref item) = self.toggle_menu_item {
                                item.set_text("Пауза записи");
                            }
                            if let Some(ref ov) = self.overlay {
                                ov.update_state(true, false, self.engine.is_mic_muted());
                            }
                            self.ui_feedback = Some(("Изменения применены".to_string(), false));
                        }
                        Err(err) => {
                            error!(error = %err, "Failed to restart ReplayEngine");
                            self.ui_feedback = Some((format!("Ошибка перезапуска: {err}"), true));
                        }
                    }
                }
                UiCommand::EngineToggleFinished { running, error } => {
                    self.is_restarting = false;
                    if let Some(err) = error {
                        error!(error = %err, "Failed to resume replay capture");
                        self.ui_feedback = Some((format!("Ошибка запуска: {err}"), true));
                    } else if running {
                        if let Some(ref item) = self.toggle_menu_item {
                            item.set_text("Пауза записи");
                        }
                        self.ui_feedback = None;
                        if let Some(ref ov) = self.overlay {
                            ov.update_state(true, false, self.engine.is_mic_muted());
                            ov.show_toast(
                                "Запись возобновлена",
                                format!(
                                    "{} • {} FPS",
                                    format_duration_short(self.active_config.buffer_secs),
                                    self.active_config.fps
                                ),
                                ToastKind::Resumed,
                            );
                        }
                    } else {
                        if let Some(ref item) = self.toggle_menu_item {
                            item.set_text("Возобновить запись");
                        }
                        if let Some(ref ov) = self.overlay {
                            ov.update_state(false, false, self.engine.is_mic_muted());
                            ov.show_toast("Запись на паузе", "Буфер остановлен", ToastKind::Paused);
                        }
                    }
                }
                UiCommand::UpdateCheckFinished(res) => {
                    self.checking_updates = false;
                    match res {
                        Ok(UpdateCheckResult::UpToDate { latest_tag }) => {
                            self.update_status =
                                Some((format!("У вас актуальная версия ({latest_tag})"), false));
                        }
                        Ok(UpdateCheckResult::UpdateAvailable {
                            latest_tag,
                            release_url,
                        }) => {
                            open_url_in_browser(&release_url);
                            self.update_status = Some((
                                format!("Доступна новая версия {latest_tag} — открыта страница релиза"),
                                false,
                            ));
                        }
                        Err(err) => {
                            self.update_status = Some((format!("Ошибка проверки: {err}"), true));
                        }
                    }
                }
                UiCommand::Exit => {
                    info!("Exit requested from system tray");
                    self.exiting = true;
                    self.hotkey_controller.take();
                    self.overlay.take();
                    self.engine.stop();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    fn toggle_direct_recording(&mut self) {
        match self.engine.toggle_direct_recording() {
            Some(true) => {
                if let Some(ref ov) = self.overlay {
                    ov.update_state(true, true, self.engine.is_mic_muted());
                    ov.show_toast(
                        "Запись начата",
                        format!("Стоп: {}", self.active_config.record_hotkey),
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
                    ov.show_toast("Запись на паузе", "Сначала возобновите движок", ToastKind::Paused);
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
            self.ui_feedback = Some((format!("Некорректный хоткей отката: {err}"), true));
            return;
        }
        if let Err(err) = parse_hotkey(&new_cfg.record_hotkey) {
            self.ui_feedback = Some((format!("Некорректный хоткей записи: {err}"), true));
            return;
        }
        if let Err(err) = parse_hotkey(&new_cfg.overlay_hotkey) {
            self.ui_feedback = Some((format!("Некорректный хоткей оверлея: {err}"), true));
            return;
        }
        if !new_cfg.mic_mute_hotkey.is_empty() {
            if let Err(err) = parse_hotkey(&new_cfg.mic_mute_hotkey) {
                self.ui_feedback = Some((format!("Некорректный хоткей микрофона: {err}"), true));
                return;
            }
        }

        if let Err(err) = new_cfg.save_to(&self.config_path) {
            self.ui_feedback = Some((format!("Ошибка сохранения config.toml: {err}"), true));
            return;
        }

        if new_cfg.autostart != self.active_config.autostart {
            if let Err(err) = apply_autostart(new_cfg.autostart) {
                warn!(error = %err, "Failed to update Windows autostart registry key");
                self.ui_feedback = Some((format!("Ошибка автозапуска: {err}"), true));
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
                item.set_text(format!("Сохранить откат ({})", new_cfg.hotkey));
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
        self.recent_replays = scan_recent_replays(
            &new_cfg.resolved_output_dir(),
            5,
            &mut self.clip_meta_cache,
        );

        let engine_running = self.engine.is_running();
        let failed_initial_start = !engine_running && self.engine.status().last_error.is_some();

        if (needs_engine_restart && engine_running) || failed_initial_start {
            // Run engine.restart() / engine.start() on a dedicated short-lived background thread so
            // the eframe/egui UI thread NEVER blocks on thread `.join()` or Win32 message pumps!
            self.is_restarting = true;
            self.ui_feedback = Some(("Применение изменений...".to_string(), false));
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
                self.ui_feedback = Some((format!("Ошибка запуска перезапуска: {err}"), true));
            }
        } else {
            self.ui_feedback = Some(("Изменения сохранены".to_string(), false));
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
}

impl eframe::App for ReplayApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_commands(ctx);

        if ctx.input(|i| i.viewport().close_requested()) && !self.exiting {
            if self.active_config.minimize_to_tray_on_close {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                self.window_visible = false;
                self.binding_hotkey = None;
                info!("Window hidden to system tray on close (X)");
            } else {
                info!("Exiting application on close (X) per user setting");
                self.exiting = true;
            }
        }

        // Never schedule periodic repaints when hidden in tray or minimized (0% CPU/GPU).
        // When open, refresh at 50 ms ONLY on the Audio tab (live VU-meters), and 250 ms on
        // Home / Video / Overlay tabs for minimal idle CPU/GPU usage.
        let is_minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if self.window_visible && !is_minimized && !self.exiting {
            let interval = if self.active_tab == NavTab::Audio {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(250)
            };
            ctx.request_repaint_after(interval);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if ctx.input(|i| i.viewport().close_requested())
            && !self.exiting
            && self.active_config.minimize_to_tray_on_close
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            self.window_visible = false;
            self.binding_hotkey = None;
        }
        self.handle_hotkey_capture(&ctx);

        let status = self.engine.status();
        let dirty = self.has_unsaved_changes();

        // ── 1. Left Navigation Sidebar ───────────────────────────────────────
        egui::Panel::left("nav_sidebar")
            .exact_size(204.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(BG_SIDEBAR)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(12, 16)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let logo_img = egui::Image::new(&self.brand_logo_tex)
                        .fit_to_exact_size(Vec2::splat(26.0))
                        .corner_radius(CornerRadius::same(6));
                    ui.add(logo_img);

                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("rust-replay")
                            .family(semibold_family())
                            .size(16.0)
                            .color(TEXT_PRIMARY),
                    );
                });

                ui.add_space(12.0);

                Frame::new()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(10, 9))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (dot, txt) = if status.is_direct_recording {
                                (ACCENT_RED, "Запись (LIVE)")
                            } else if status.is_recording {
                                (Color32::from_rgb(34, 197, 94), "Откат активен")
                            } else {
                                (Color32::from_rgb(245, 158, 11), "Пауза")
                            };
                            let (r, _) =
                                ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 4.0, dot);
                            ui.label(
                                RichText::new(txt)
                                    .family(semibold_family())
                                    .size(12.0)
                                    .color(dot),
                            );
                        });
                        ui.add_space(2.0);
                        if status.is_recording && !status.active_codec.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "{} • {} FPS • ~{:.0} МБ",
                                    status.active_codec, status.fps, status.buffer_ram_mb
                                ))
                                .monospace()
                                .size(11.0)
                                .color(TEXT_SECONDARY),
                            );
                        } else {
                            ui.label(
                                RichText::new("Буфер приостановлен")
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        }
                    });

                ui.add_space(16.0);

                nav_item(ui, &mut self.active_tab, NavTab::Home, "Главная");
                nav_item(ui, &mut self.active_tab, NavTab::Video, "Видео");
                nav_item(ui, &mut self.active_tab, NavTab::Audio, "Аудио");
                nav_item(
                    ui,
                    &mut self.active_tab,
                    NavTab::OverlayGeneral,
                    "Оверлей и Общие",
                );

                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    ui.label(
                        RichText::new(format!("v{} • Zero-Copy GPU", env!("CARGO_PKG_VERSION")))
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );
                });
            });

        // ── 2. Anchored Bottom Footer Bar (never clips on right or bottom!) ──
        egui::Panel::bottom("footer_bar")
            .exact_size(60.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(BG_SIDEBAR)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(20, 12)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    if let Some((ref msg, is_err)) = self.ui_feedback {
                        let color = if is_err {
                            Color32::from_rgb(248, 113, 113)
                        } else {
                            Color32::from_rgb(74, 222, 128)
                        };
                        ui.label(RichText::new(msg).size(12.5).color(color));
                    } else if dirty {
                        ui.label(
                            RichText::new("Есть несохранённые изменения")
                                .family(semibold_family())
                                .size(12.0)
                                .color(Color32::from_rgb(251, 191, 36)),
                        );
                    } else {
                        ui.label(
                            RichText::new(format!(
                                "Откат: {}  •  Запись: {}  •  Оверлей: {}",
                                self.active_config.hotkey,
                                self.active_config.record_hotkey,
                                self.active_config.overlay_hotkey
                            ))
                            .monospace()
                            .size(11.5)
                            .color(TEXT_MUTED),
                        );
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let can_apply = dirty && !self.is_restarting;
                        let (fill, text_col, label) = if self.is_restarting {
                            (
                                Color32::from_rgb(38, 60, 102),
                                Color32::from_rgb(191, 219, 254),
                                "Применение...",
                            )
                        } else if dirty {
                            (ACCENT_BLUE, Color32::WHITE, "Применить изменения")
                        } else {
                            (BG_ELEVATED, TEXT_MUTED, "Применить изменения")
                        };

                        let btn = egui::Button::new(
                            RichText::new(label)
                                .family(semibold_family())
                                .size(12.5)
                                .color(text_col),
                        )
                        .fill(fill)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(182.0, 34.0));

                        if ui.add_enabled(can_apply, btn).clicked() {
                            self.apply_settings();
                        }
                    });
                });
            });

        // ── 3. Main Scrollable Content Area (zero vertical/horizontal clipping!) ──
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_BASE)
                    .inner_margin(Margin::symmetric(20, 18)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        match self.active_tab {
                            NavTab::Home => self.render_home_tab(ui, &status),
                            NavTab::Video => self.render_video_tab(ui),
                            NavTab::Audio => self.render_audio_tab(ui, &status),
                            NavTab::OverlayGeneral => self.render_overlay_general_tab(ui),
                        }
                        ui.add_space(10.0);
                    });
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.hotkey_controller.take();
        self.overlay.take();
        self._tray_icon.take();
        self.engine.stop();
    }
}

// ── Tab Renderers ───────────────────────────────────────────────────────────────────────

impl ReplayApp {
    fn render_home_tab(&mut self, ui: &mut egui::Ui, status: &replay_core::EngineStatus) {
        page_header(
            ui,
            "Главная",
            "Мгновенные откаты, прямая запись и последние сохранённые клипы",
        );

        if !self.hotkey_conflicts.is_empty() {
            Frame::new()
                .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 22))
                .stroke(Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(245, 158, 11, 105),
                ))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    for (action_name, hk) in &self.hotkey_conflicts {
                        ui.label(
                            RichText::new(format!(
                                "Горячая клавиша {hk} ({action_name}) занята другой программой (например, ShadowPlay / Adrenalin) — переназначьте в разделе «Оверлей и Общие»"
                            ))
                            .size(12.0)
                            .color(Color32::from_rgb(252, 211, 77)),
                        );
                    }
                });
            ui.add_space(10.0);
        }

        card(ui, |ui| {
            let max_secs = self.active_config.buffer_secs.max(1) as f64;
            let fill_ratio = if status.is_recording {
                (status.buffered_secs / max_secs).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };

            ui.horizontal(|ui| {
                let headline = if status.is_direct_recording {
                    format!(
                        "Идёт прямая запись: {}",
                        format_mm_ss(status.direct_recording_secs as u32)
                    )
                } else if status.is_recording {
                    "Кольцевой буфер в RAM".to_string()
                } else {
                    "Запись на паузе".to_string()
                };
                ui.label(
                    RichText::new(headline)
                        .family(semibold_family())
                        .size(15.5)
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if status.is_recording {
                        ui.label(
                            RichText::new(format!(
                                "{:5.1} с / {} с  •  {:5.1} МБ RAM",
                                status.buffered_secs,
                                self.active_config.buffer_secs,
                                status.buffer_ram_mb
                            ))
                            .monospace()
                            .size(12.0)
                            .color(if status.is_direct_recording {
                                ACCENT_RED
                            } else {
                                Color32::from_rgb(147, 197, 253)
                            }),
                        );
                    }
                });
            });

            ui.add_space(8.0);
            draw_buffer_progress_bar(ui, fill_ratio, status.is_direct_recording);
            ui.add_space(8.0);

            let detail = if status.is_recording {
                let mic_desc = if !status.mic_active {
                    "Микрофон выкл"
                } else if self.engine.is_mic_muted() {
                    "Микрофон заглушён"
                } else if status.mic_mixed_into_track1 {
                    "Микрофон в 1-й дорожке"
                } else {
                    "Микрофон 2-й дорожкой"
                };
                let window_wait_suffix = if status.window_capture_waiting {
                    " • Ожидание окна игры..."
                } else {
                    ""
                };
                format!(
                    "{} • {}x{} • {} FPS • {}{}",
                    status.active_codec,
                    status.resolution.0,
                    status.resolution.1,
                    status.fps,
                    mic_desc,
                    window_wait_suffix
                )
            } else {
                "Нажмите «Возобновить», чтобы снова писать буфер в RAM".to_string()
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(detail).size(12.0).color(TEXT_SECONDARY));
                if status.is_recording && status.mic_active {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let muted = self.engine.is_mic_muted();
                        let (lbl, fill, col) = if muted {
                            (
                                "Микрофон: Выкл",
                                Color32::from_rgba_unmultiplied(239, 68, 68, 28),
                                Color32::from_rgb(248, 113, 113),
                            )
                        } else {
                            (
                                "Микрофон: Вкл",
                                Color32::from_rgba_unmultiplied(34, 197, 94, 24),
                                Color32::from_rgb(74, 222, 128),
                            )
                        };
                        let btn = egui::Button::new(RichText::new(lbl).size(11.5).strong().color(col))
                            .fill(fill)
                            .stroke(Stroke::new(1.0, col.gamma_multiply(0.45)))
                            .corner_radius(CornerRadius::same(6));
                        if ui.add(btn).clicked() {
                            let _ = self.cmd_tx.send(UiCommand::ToggleMicMute);
                        }
                    });
                }
            });

            ui.add_space(13.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;

                if icon_action_button(
                    ui,
                    ActionIcon::Replay,
                    &format!("Сохранить откат ({})", self.active_config.hotkey),
                    ACCENT_RED,
                    Color32::WHITE,
                    status.is_recording && !self.engine.is_saving(),
                    196.0,
                )
                .clicked()
                {
                    let _ = self.engine.save_replay();
                }

                let (rec_icon, rec_label, rec_fill) = if status.is_direct_recording {
                    (
                        ActionIcon::Stop,
                        format!(
                            "Стоп запись ({})",
                            format_mm_ss(status.direct_recording_secs as u32)
                        ),
                        ACCENT_RED,
                    )
                } else {
                    (
                        ActionIcon::Record,
                        format!("Начать запись ({})", self.active_config.record_hotkey),
                        BG_ELEVATED,
                    )
                };
                if icon_action_button(
                    ui,
                    rec_icon,
                    &rec_label,
                    rec_fill,
                    TEXT_PRIMARY,
                    status.is_recording,
                    174.0,
                )
                .clicked()
                {
                    self.toggle_direct_recording();
                }

                let (toggle_icon, toggle_text) = if status.is_recording {
                    (ActionIcon::Pause, "Пауза")
                } else {
                    (ActionIcon::Play, "Возобновить")
                };
                if icon_action_button(
                    ui,
                    toggle_icon,
                    toggle_text,
                    BG_ELEVATED,
                    TEXT_PRIMARY,
                    !self.is_restarting,
                    112.0,
                )
                .clicked()
                {
                    self.toggle_recording();
                }

                if icon_action_button(
                    ui,
                    ActionIcon::Folder,
                    "Папка",
                    BG_BASE,
                    TEXT_SECONDARY,
                    true,
                    92.0,
                )
                .clicked()
                {
                    open_folder_in_explorer(&self.active_config.resolved_output_dir());
                }
            });

            if let Some(ref warn_msg) = status.capture_warning {
                ui.add_space(8.0);
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 22))
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(245, 158, 11, 95),
                    ))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(warn_msg)
                                .size(12.0)
                                .color(Color32::from_rgb(252, 211, 77)),
                        );
                    });
            }

            if let Some(ref err) = status.last_error {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("Последняя ошибка: {err}"))
                        .size(12.0)
                        .color(Color32::from_rgb(248, 113, 113)),
                );
            }
        });

        ui.add_space(16.0);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Последние откаты и записи")
                    .family(semibold_family())
                    .size(15.0)
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let refresh_btn = egui::Button::new(
                    RichText::new("Обновить").size(12.0).color(TEXT_SECONDARY),
                )
                .fill(BG_CARD)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(7))
                .min_size(Vec2::new(78.0, 28.0));
                if ui.add(refresh_btn).clicked() {
                    self.recent_replays = scan_recent_replays(
                        &self.active_config.resolved_output_dir(),
                        5,
                        &mut self.clip_meta_cache,
                    );
                }

                if let Some(latest) = self.recent_replays.first() {
                    let latest_path = latest.path.clone();
                    let latest_tip = match &latest.meta_tooltip {
                        Some(m) => format!("{} ({m})", latest.filename),
                        None => latest.filename.clone(),
                    };
                    let open_latest_btn = egui::Button::new(
                        RichText::new("Открыть последний клип")
                            .family(semibold_family())
                            .size(12.0)
                            .color(Color32::from_rgb(219, 234, 254)),
                    )
                    .fill(Color32::from_rgba_unmultiplied(59, 130, 246, 36))
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(59, 130, 246, 130),
                    ))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(172.0, 28.0));
                    if ui
                        .add(open_latest_btn)
                        .on_hover_text(latest_tip)
                        .clicked()
                    {
                        open_file_with_default_app(&latest_path);
                    }
                }
            });
        });
        ui.add_space(8.0);

        if self.recent_replays.is_empty() {
            card(ui, |ui| {
                ui.label(
                    RichText::new(format!(
                        "Клипов пока нет. Нажмите {} (откат) или {} (запись) во время игры.",
                        self.active_config.hotkey, self.active_config.record_hotkey
                    ))
                    .size(12.5)
                    .color(TEXT_SECONDARY),
                );
            });
        } else {
            let items = self.recent_replays.clone();
            for (idx, clip) in items.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(6.0);
                }
                let game_tag = extract_game_badge(&clip.filename);
                let row_id = ui.make_persistent_id(("clip_row", &clip.path));
                let row_hovered = ui.ctx().data(|d| d.get_temp::<bool>(row_id).unwrap_or(false));
                let row_fill = if row_hovered { BG_ELEVATED } else { BG_CARD };
                let row_stroke = if row_hovered {
                    Stroke::new(1.0, Color32::from_rgb(56, 66, 82))
                } else {
                    Stroke::new(1.0, BORDER_SUBTLE)
                };

                let frame_resp = Frame::new()
                    .fill(row_fill)
                    .stroke(row_stroke)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(13, 10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    draw_game_badge(ui, game_tag);
                                    ui.add_space(5.0);
                                    ui.label(
                                        RichText::new(&clip.filename)
                                            .family(semibold_family())
                                            .size(13.0)
                                            .color(TEXT_PRIMARY),
                                    );
                                });
                                ui.add_space(3.0);
                                let sub_text = if let Some(ref meta) = clip.meta_tooltip {
                                    format!(
                                        "{}  •  {:.1} МБ  •  {}",
                                        clip.timestamp_label, clip.size_mb, meta
                                    )
                                } else {
                                    format!(
                                        "{}  •  {:.1} МБ",
                                        clip.timestamp_label, clip.size_mb
                                    )
                                };
                                let lbl_resp = ui.label(
                                    RichText::new(sub_text)
                                        .monospace()
                                        .size(11.0)
                                        .color(TEXT_SECONDARY),
                                );
                                if let Some(ref meta) = clip.meta_tooltip {
                                    lbl_resp.on_hover_text(meta);
                                }
                            });

                            let is_copied = self
                                .copied_clip_feedback
                                .as_ref()
                                .is_some_and(|(p, t)| {
                                    p == &clip.path && t.elapsed() < Duration::from_secs(2)
                                });

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;

                                if clip_trash_button(ui)
                                    .on_hover_text("Удалить в корзину Windows")
                                    .clicked()
                                {
                                    match delete_file_to_recycle_bin(&clip.path) {
                                        Ok(()) => {
                                            self.recent_replays = scan_recent_replays(
                                                &self.active_config.resolved_output_dir(),
                                                5,
                                                &mut self.clip_meta_cache,
                                            );
                                            self.ui_feedback = Some((
                                                "Клип перемещён в корзину".to_string(),
                                                false,
                                            ));
                                        }
                                        Err(err) => {
                                            warn!(
                                                error = %err,
                                                "Failed to move clip to Recycle Bin"
                                            );
                                            self.ui_feedback = Some((
                                                format!("Ошибка удаления: {err}"),
                                                true,
                                            ));
                                        }
                                    }
                                }

                                if clip_copy_button(ui, is_copied)
                                    .on_hover_text(
                                        "Копировать файл в буфер (Ctrl+V в Discord / Telegram)",
                                    )
                                    .clicked()
                                {
                                    match copy_file_to_clipboard(&clip.path) {
                                        Ok(()) => {
                                            self.copied_clip_feedback =
                                                Some((clip.path.clone(), Instant::now()));
                                            self.ui_feedback = Some((
                                                "Скопировано! Нажмите Ctrl+V в Discord или Telegram"
                                                    .to_string(),
                                                false,
                                            ));
                                        }
                                        Err(err) => {
                                            warn!(
                                                error = %err,
                                                "Failed to copy clip file to clipboard"
                                            );
                                            self.ui_feedback = Some((
                                                format!("Ошибка копирования: {err}"),
                                                true,
                                            ));
                                        }
                                    }
                                }

                                if clip_subtle_button(ui, "Папка", 58.0)
                                    .on_hover_text("Показать файл в проводнике")
                                    .clicked()
                                {
                                    reveal_file_in_explorer(&clip.path);
                                }
                                if clip_subtle_button(ui, "Открыть", 68.0).clicked() {
                                    open_file_with_default_app(&clip.path);
                                }
                            });
                        });
                    })
                    .response;

                let is_now_hovered = ui.rect_contains_pointer(frame_resp.rect);
                if is_now_hovered != row_hovered {
                    ui.ctx().data_mut(|d| d.insert_temp(row_id, is_now_hovered));
                }
            }
        }
    }

    fn render_video_tab(&mut self, ui: &mut egui::Ui) {
        page_header(ui, "Видео", "Качество записи, частота кадров и длительность отката");

        // Adaptive 3-column quality presets using egui's exact column splitter (guaranteed zero clipping!)
        card(ui, |ui| {
            ui.label(
                RichText::new("Пресеты качества")
                    .size(13.0)
                    .strong()
                    .color(Color32::from_rgb(214, 222, 235)),
            );
            ui.add_space(6.0);

            ui.columns(3, |cols| {
                let is_compact = self.draft.rate_control == RateControlMode::Quality
                    && self.draft.quality_qp >= 28
                    && self.draft.fps == 60
                    && self.draft.output_resolution == OutputResolution::P1080;
                preset_chip(
                    &mut cols[0],
                    "Компактный",
                    "Discord • 1080p • 60 FPS • QP 29",
                    is_compact,
                    || {
                        self.draft.output_resolution = OutputResolution::P1080;
                        self.draft.fps = 60;
                        self.draft.rate_control = RateControlMode::Quality;
                        self.draft.quality_qp = 29;
                        self.draft.bitrate_mbps = 10;
                        self.draft.gop_secs = 2;
                        self.draft.audio_bitrate_kbps = 192;
                    },
                );

                let is_balanced = self.draft.rate_control == RateControlMode::Quality
                    && (23..=27).contains(&self.draft.quality_qp)
                    && self.draft.fps == 60
                    && !is_compact;
                preset_chip(
                    &mut cols[1],
                    "Баланс (рекомендуется)",
                    "60 FPS • QP 25 • оптим. вес",
                    is_balanced,
                    || {
                        self.draft.fps = 60;
                        self.draft.rate_control = RateControlMode::Quality;
                        self.draft.quality_qp = 25;
                        self.draft.bitrate_mbps = 18;
                        self.draft.gop_secs = 2;
                        self.draft.audio_bitrate_kbps = 192;
                    },
                );

                let is_max = self.draft.fps == 120
                    && self.draft.quality_qp <= 21
                    && self.draft.bitrate_mbps >= 32;
                preset_chip(
                    &mut cols[2],
                    "Максимум",
                    "120 FPS • QP 20 • 256 кбит/с",
                    is_max,
                    || {
                        self.draft.fps = 120;
                        self.draft.rate_control = RateControlMode::Quality;
                        self.draft.quality_qp = 20;
                        self.draft.bitrate_mbps = 36;
                        self.draft.gop_secs = 2;
                        self.draft.audio_bitrate_kbps = 256;
                    },
                );
            });
        });

        ui.add_space(12.0);

        // Manual parameters + capture source + custom duration (5s .. 20m)
        card(ui, |ui| {
            egui::Grid::new("video_settings_grid")
                .num_columns(2)
                .spacing([18.0, 12.0])
                .min_col_width(155.0)
                .show(ui, |ui| {
                    ui.label("Источник захвата");
                    segmented_container(ui, |ui| {
                        let is_monitor = matches!(self.draft.capture_source, CaptureSource::Monitor);
                        if segment_pill(ui, is_monitor, "Весь экран").clicked() && !is_monitor {
                            self.draft.capture_source = CaptureSource::Monitor;
                        }
                        if segment_pill(ui, !is_monitor, "Конкретное окно").clicked() && is_monitor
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
                    ui.end_row();

                    if let CaptureSource::Window {
                        ref mut title_or_exe,
                    } = self.draft.capture_source
                    {
                        ui.label("Окно приложения");
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                let selected_text = if title_or_exe.trim().is_empty() {
                                    "Выберите окно...".to_string()
                                } else {
                                    title_or_exe.clone()
                                };
                                egui::ComboBox::from_id_salt("video_window_capture_combo")
                                    .selected_text(selected_text)
                                    .width(340.0)
                                    .show_ui(ui, |ui| {
                                        if self.available_windows.is_empty() {
                                            ui.label(
                                                RichText::new("Нет видимых окон — нажмите «Обновить»")
                                                    .size(11.5)
                                                    .color(Color32::from_rgb(148, 163, 184)),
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

                                if ui.button("Обновить").clicked() {
                                    self.available_windows = enumerate_windows();
                                }
                            });

                            let hint = if self.draft.audio_mode == AudioModeConfig::ProcessLoopback
                            {
                                "WGC захват окна • звук «Только активная игра» привязан к PID этого окна (даже при Alt-Tab)"
                            } else {
                                "WGC захват окна • при сворачивании/закрытии держит кадр и сам переподключается"
                            };
                            ui.label(
                                RichText::new(hint)
                                    .size(11.0)
                                    .color(Color32::from_rgb(130, 144, 166)),
                            );
                        });
                        ui.end_row();
                    }

                    ui.label("Длительность отката");
                    ui.vertical(|ui| {
                        // Segmented quick preset bar
                        segmented_container(ui, |ui| {
                            for (secs, lbl) in [
                                (15u32, "15 с"),
                                (30, "30 с"),
                                (60, "1 мин"),
                                (120, "2 мин"),
                                (300, "5 мин"),
                            ] {
                                if segment_pill(ui, self.draft.buffer_secs == secs, lbl).clicked() {
                                    self.draft.buffer_secs = secs;
                                    self.duration_unit = if secs >= 60 {
                                        DurationUnit::Minutes
                                    } else {
                                        DurationUnit::Seconds
                                    };
                                }
                            }
                        });

                        ui.add_space(6.0);

                        // Manual DragValue + unit toggle (сек / мин) covering 5s .. 20m
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Вручную:").size(12.0).color(TEXT_SECONDARY));
                            match self.duration_unit {
                                DurationUnit::Seconds => {
                                    let mut secs = self.draft.buffer_secs;
                                    let resp = ui.add(
                                        egui::DragValue::new(&mut secs)
                                            .range(5..=1200)
                                            .speed(1.0)
                                            .suffix(" с"),
                                    );
                                    if resp.changed() {
                                        self.draft.buffer_secs = secs.clamp(5, 1200);
                                    }
                                }
                                DurationUnit::Minutes => {
                                    let mut mins = (self.draft.buffer_secs as f32 / 60.0).clamp(0.1, 20.0);
                                    let resp = ui.add(
                                        egui::DragValue::new(&mut mins)
                                            .range(0.1..=20.0)
                                            .speed(0.1)
                                            .fixed_decimals(1)
                                            .suffix(" мин"),
                                    );
                                    if resp.changed() {
                                        let s = (mins * 60.0).round() as u32;
                                        self.draft.buffer_secs = s.clamp(5, 1200);
                                    }
                                }
                            }

                            segmented_container(ui, |ui| {
                                if segment_pill(
                                    ui,
                                    self.duration_unit == DurationUnit::Seconds,
                                    "сек",
                                )
                                .clicked()
                                {
                                    self.duration_unit = DurationUnit::Seconds;
                                }
                                if segment_pill(
                                    ui,
                                    self.duration_unit == DurationUnit::Minutes,
                                    "мин",
                                )
                                .clicked()
                                {
                                    self.duration_unit = DurationUnit::Minutes;
                                }
                            });
                            ui.label(
                                RichText::new("(5 с – 20 мин)")
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                    });
                    ui.end_row();

                    ui.label("Разрешение записи");
                    ui.vertical(|ui| {
                        let current_label = self.draft.output_resolution.label();
                        let custom_selected =
                            matches!(self.draft.output_resolution, OutputResolution::Custom { .. });

                        egui::ComboBox::from_id_salt("video_output_res_combo")
                            .selected_text(current_label)
                            .width(260.0)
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
                                        preset.label(),
                                    );
                                }
                                let (cw, ch) = OutputResolution::clamp_even(
                                    self.custom_res_w,
                                    self.custom_res_h,
                                );
                                if ui
                                    .selectable_label(custom_selected, format!("Своё (Custom — {cw}x{ch})"))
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

                        if let OutputResolution::Custom {
                            ref mut width,
                            ref mut height,
                        } = self.draft.output_resolution
                        {
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("Ширина:").size(12.0).color(TEXT_SECONDARY));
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
                                ui.label(RichText::new("×  Высота:").size(12.0).color(TEXT_SECONDARY));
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
                            });
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("4:3 / пресеты:").size(11.0).color(TEXT_MUTED));
                                for (pw, ph) in [(1280u32, 960u32), (1440, 1080), (1720, 1080)] {
                                    let active = *width == pw && *height == ph;
                                    if segment_pill(ui, active, &format!("{pw}x{ph}")).clicked() {
                                        *width = pw;
                                        *height = ph;
                                        self.custom_res_w = pw;
                                        self.custom_res_h = ph;
                                    }
                                }
                            });
                        }
                    });
                    ui.end_row();

                    ui.label("Масштабирование");
                    ui.horizontal(|ui| {
                        segmented_container(ui, |ui| {
                            if segment_pill(
                                ui,
                                self.draft.scale_mode == ScaleMode::Stretch,
                                ScaleMode::Stretch.label(),
                            )
                            .clicked()
                            {
                                self.draft.scale_mode = ScaleMode::Stretch;
                            }
                            if segment_pill(
                                ui,
                                self.draft.scale_mode == ScaleMode::Fit,
                                ScaleMode::Fit.label(),
                            )
                            .clicked()
                            {
                                self.draft.scale_mode = ScaleMode::Fit;
                            }
                        });
                        let mode_hint = match self.draft.scale_mode {
                            ScaleMode::Stretch => "для 4:3 stretched (CS2 / Rust)",
                            ScaleMode::Fit => "сохранять пропорции (чёрные полосы)",
                        };
                        ui.label(RichText::new(mode_hint).size(11.0).color(TEXT_MUTED));
                    });
                    ui.end_row();

                    ui.label("Частота кадров");
                    segmented_container(ui, |ui| {
                        for fps in [30u32, 60, 90, 120] {
                            if segment_pill(ui, self.draft.fps == fps, &format!("{fps} FPS"))
                                .clicked()
                            {
                                self.draft.fps = fps;
                            }
                        }
                    });
                    ui.end_row();

                    if self.draft.rate_control == RateControlMode::Quality {
                        ui.label("Качество сжатия (QP)");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Slider::new(&mut self.draft.quality_qp, 16..=35)
                                    .prefix("QP "),
                            );
                            let qp_hint = match self.draft.quality_qp {
                                16..=21 => "Максимум чёткости",
                                22..=26 => "Баланс (рекомендуется)",
                                _ => "Компактный (малый вес)",
                            };
                            ui.label(RichText::new(qp_hint).size(11.5).color(TEXT_MUTED));
                        });
                        ui.end_row();
                    }

                    let br_label = if self.draft.rate_control == RateControlMode::Quality {
                        "Потолок битрейта"
                    } else {
                        "Битрейт видео"
                    };
                    ui.label(br_label);
                    ui.add(
                        egui::Slider::new(&mut self.draft.bitrate_mbps, 4..=50)
                            .suffix(" Мбит/с"),
                    );
                    ui.end_row();

                    ui.label("Аппаратный кодек");
                    egui::ComboBox::from_id_salt("video_codec_combo")
                        .selected_text(self.draft.codec.label())
                        .width(260.0)
                        .show_ui(ui, |ui| {
                            for choice in [
                                CodecChoice::Auto,
                                CodecChoice::Av1,
                                CodecChoice::Hevc,
                                CodecChoice::H264,
                            ] {
                                ui.selectable_value(&mut self.draft.codec, choice, choice.label());
                            }
                        });
                    ui.end_row();
                });

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(8.0);

            let est_mb = self.draft.estimated_size_mb();
            let size_label = if est_mb >= 1024.0 {
                format!("~{:.2} ГБ ({:.0} МБ)", est_mb / 1024.0, est_mb)
            } else {
                format!("~{est_mb:.0} МБ")
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("Расчётный вес отката и RAM: {size_label}"))
                        .size(13.0)
                        .strong()
                        .color(Color32::from_rgb(96, 165, 250)),
                );
                ui.label(
                    RichText::new("(при статичной сцене обычно меньше)")
                        .size(11.5)
                        .color(Color32::from_rgb(130, 142, 162)),
                );
            });

            if est_mb > 1024.0 {
                ui.add_space(6.0);
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 24))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(180, 118, 22)))
                    .corner_radius(CornerRadius::same(6))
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

        // Collapsible Pro video settings (collapsed by default to keep UI clean)
        card(ui, |ui| {
            egui::CollapsingHeader::new(
                RichText::new("Расширенные настройки (Pro)")
                    .size(13.0)
                    .strong()
                    .color(Color32::from_rgb(196, 206, 224)),
            )
            .id_salt("video_pro_header")
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(8.0);
                egui::Grid::new("video_pro_grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .min_col_width(175.0)
                    .show(ui, |ui| {
                        ui.label("Метод захвата");
                        segmented_container(ui, |ui| {
                            if segment_pill(
                                ui,
                                self.draft.capture_backend == CaptureBackendChoice::Dxgi,
                                CaptureBackendChoice::Dxgi.label(),
                            )
                            .clicked()
                            {
                                self.draft.capture_backend = CaptureBackendChoice::Dxgi;
                            }
                            if segment_pill(
                                ui,
                                self.draft.capture_backend == CaptureBackendChoice::Wgc,
                                CaptureBackendChoice::Wgc.label(),
                            )
                            .clicked()
                            {
                                self.draft.capture_backend = CaptureBackendChoice::Wgc;
                            }
                        });
                        ui.end_row();

                        ui.label("Управление битрейтом");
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
                        ui.end_row();

                        ui.label("Интервал ключевых кадров (GOP)");
                        segmented_container(ui, |ui| {
                            for secs in [1u32, 2, 3] {
                                if segment_pill(
                                    ui,
                                    self.draft.gop_secs == secs,
                                    &format!("{secs} с"),
                                )
                                .clicked()
                                {
                                    self.draft.gop_secs = secs;
                                }
                            }
                        });
                        ui.end_row();

                        ui.label("Цветовой диапазон");
                        segmented_container(ui, |ui| {
                            if segment_pill(
                                ui,
                                self.draft.color_range == ColorRangeMode::Limited,
                                ColorRangeMode::Limited.label(),
                            )
                            .clicked()
                            {
                                self.draft.color_range = ColorRangeMode::Limited;
                            }
                            if segment_pill(
                                ui,
                                self.draft.color_range == ColorRangeMode::Full,
                                ColorRangeMode::Full.label(),
                            )
                            .clicked()
                            {
                                self.draft.color_range = ColorRangeMode::Full;
                            }
                        });
                        ui.end_row();

                        ui.label("Режим задержки энкодера");
                        segmented_container(ui, |ui| {
                            if segment_pill(
                                ui,
                                self.draft.latency_mode == EncoderLatencyMode::LowLatency,
                                EncoderLatencyMode::LowLatency.label(),
                            )
                            .clicked()
                            {
                                self.draft.latency_mode = EncoderLatencyMode::LowLatency;
                            }
                            if segment_pill(
                                ui,
                                self.draft.latency_mode == EncoderLatencyMode::Quality,
                                EncoderLatencyMode::Quality.label(),
                            )
                            .clicked()
                            {
                                self.draft.latency_mode = EncoderLatencyMode::Quality;
                            }
                        });
                        ui.end_row();
                    });
            });
        });
    }

    fn render_audio_tab(&mut self, ui: &mut egui::Ui, status: &replay_core::EngineStatus) {
        page_header(ui, "Аудио", "Звук игры, микрофон, Noise Gate и схема дорожек");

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
                .corner_radius(CornerRadius::same(10))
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
            ui.label(
                RichText::new("Источник звука игры")
                    .size(13.0)
                    .strong()
                    .color(Color32::from_rgb(214, 222, 235)),
            );
            ui.add_space(8.0);

            mode_card(
                ui,
                self.draft.audio_mode == AudioModeConfig::SystemLoopback,
                "Вся система",
                "Записывает весь звук ПК: игры, Discord, браузер",
                || self.draft.audio_mode = AudioModeConfig::SystemLoopback,
            );
            ui.add_space(6.0);
            mode_card(
                ui,
                self.draft.audio_mode == AudioModeConfig::ProcessLoopback,
                "Только активная игра",
                "Захват звука только активного окна игры без Discord и музыки",
                || self.draft.audio_mode = AudioModeConfig::ProcessLoopback,
            );
            if self.draft.audio_mode == AudioModeConfig::ProcessLoopback {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    ui.vertical(|ui| {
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
                                    .color(Color32::from_rgb(74, 222, 128)),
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
                            Color32::from_rgb(251, 191, 36)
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

                        ui.add_space(8.0);
                        Frame::new()
                            .fill(BG_BASE)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(
                                            "Дополнительные приложения (Discord, музыка и др.)",
                                        )
                                        .size(12.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui.small_button("Обновить").clicked() {
                                            self.audio_session_apps =
                                                enumerate_audio_session_apps();
                                        }
                                    });
                                });
                                ui.add_space(4.0);

                                // Merge live audio sessions with saved exe names so offline persisted apps can be unchecked too.
                                let mut entries: Vec<(String, String, bool, bool)> = Vec::new();
                                for app in &self.audio_session_apps {
                                    let is_captured = status
                                        .active_extra_audio_apps
                                        .iter()
                                        .any(|a| a.eq_ignore_ascii_case(&app.exe_name));
                                    let label = if app
                                        .display_name
                                        .eq_ignore_ascii_case(&app.exe_name)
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
                                            let text_col = if is_running {
                                                TEXT_PRIMARY
                                            } else {
                                                TEXT_MUTED
                                            };
                                            if ui
                                                .checkbox(
                                                    &mut checked,
                                                    RichText::new(label)
                                                        .size(12.0)
                                                        .color(text_col),
                                                )
                                                .changed()
                                            {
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
                                            if is_captured {
                                                ui.label(
                                                    RichText::new("• микшируется")
                                                        .size(11.0)
                                                        .color(Color32::from_rgb(74, 222, 128)),
                                                );
                                            }
                                        });
                                    }
                                    if changed_extra {
                                        self.engine.set_extra_audio_apps(
                                            self.draft.extra_audio_apps.clone(),
                                        );
                                    }
                                }
                            });
                    });
                });
            }
            ui.add_space(6.0);
            mode_card(
                ui,
                self.draft.audio_mode == AudioModeConfig::Off,
                "Без звука игры",
                "Захват системного звука отключён",
                || self.draft.audio_mode = AudioModeConfig::Off,
            );

            if self.draft.audio_mode != AudioModeConfig::Off {
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);

                egui::Grid::new("system_audio_grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .min_col_width(155.0)
                    .show(ui, |ui| {
                        if self.draft.audio_mode == AudioModeConfig::SystemLoopback {
                            ui.label("Устройство вывода");
                            ui.horizontal(|ui| {
                                let selected_name = match &self.draft.output_device_id {
                                    None => "По умолчанию (Windows)".to_string(),
                                    Some(id) => self
                                        .output_devices
                                        .iter()
                                        .find(|d| &d.id == id)
                                        .map(|d| d.name.clone())
                                        .unwrap_or_else(|| "Устройство не найдено".to_string()),
                                };
                                egui::ComboBox::from_id_salt("output_device_combo")
                                    .selected_text(selected_name)
                                    .width(280.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.draft.output_device_id,
                                            None,
                                            "По умолчанию (Windows)",
                                        );
                                        for dev in &self.output_devices {
                                            ui.selectable_value(
                                                &mut self.draft.output_device_id,
                                                Some(dev.id.clone()),
                                                &dev.name,
                                            );
                                        }
                                    });
                                if ui.button("Обновить").clicked() {
                                    self.output_devices = enumerate_output_devices();
                                    self.default_output_hands_free =
                                        default_device_is_hands_free(false);
                                }
                            });
                            ui.end_row();
                        }

                        ui.label("Уровень звука");
                        ui.horizontal(|ui| {
                            let peak = self.engine.system_audio_peak();
                            draw_vu_meter(ui, peak, 0.0, 280.0, 16.0);
                            let pct = (peak * 100.0).round() as u32;
                            ui.label(
                                RichText::new(format!("{pct}%"))
                                    .size(11.5)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                        });
                        ui.end_row();

                        ui.label("Громкость игры");
                        let mut vol_pct = (self.draft.system_volume * 100.0).round() as u32;
                        if ui
                            .add(egui::Slider::new(&mut vol_pct, 0..=150).suffix("%"))
                            .changed()
                        {
                            self.draft.system_volume = (vol_pct as f32 / 100.0).clamp(0.0, 1.5);
                            self.engine.set_system_volume(self.draft.system_volume);
                        }
                        ui.end_row();
                    });
            }
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            toggle_switch(ui, &mut self.draft.mic_enabled, "Записывать микрофон", true);

            if self.draft.mic_enabled {
                ui.add_space(10.0);

                egui::Grid::new("mic_settings_grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .min_col_width(155.0)
                    .show(ui, |ui| {
                        ui.label("Устройство");
                        ui.horizontal(|ui| {
                            let selected_name = match &self.draft.mic_device_id {
                                None => "По умолчанию (гарнитура / система)".to_string(),
                                Some(id) => self
                                    .microphones
                                    .iter()
                                    .find(|d| &d.id == id)
                                    .map(|d| d.name.clone())
                                    .unwrap_or_else(|| "Устройство не найдено".to_string()),
                            };
                            egui::ComboBox::from_id_salt("mic_device_combo")
                                .selected_text(selected_name)
                                .width(280.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.draft.mic_device_id,
                                        None,
                                        "По умолчанию (гарнитура / система)",
                                    );
                                    for dev in &self.microphones {
                                        ui.selectable_value(
                                            &mut self.draft.mic_device_id,
                                            Some(dev.id.clone()),
                                            &dev.name,
                                        );
                                    }
                                });
                            if ui.button("Обновить").clicked() {
                                self.microphones = enumerate_microphones();
                                self.default_mic_hands_free = default_device_is_hands_free(true);
                            }
                        });
                        ui.end_row();

                        ui.label("Уровень сигнала");
                        ui.horizontal(|ui| {
                            let peak = self.engine.mic_peak();
                            draw_vu_meter(ui, peak, self.draft.mic_noise_gate, 280.0, 16.0);
                            let pct = (peak * 100.0).round() as u32;
                            ui.label(
                                RichText::new(format!("{pct}%"))
                                    .size(11.5)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                        });
                        ui.end_row();

                        ui.label("Усиление микрофона");
                        let mut gain_pct = (self.draft.mic_gain * 100.0).round() as u32;
                        let resp = ui.add(egui::Slider::new(&mut gain_pct, 50..=200).suffix("%"));
                        if resp.changed() {
                            self.draft.mic_gain = gain_pct as f32 / 100.0;
                            self.engine.set_mic_gain(self.draft.mic_gain);
                        }
                        ui.end_row();

                        ui.label("Шумоподавление (RNNoise)");
                        let prev_ns = self.draft.mic_noise_suppression;
                        toggle_switch(ui, &mut self.draft.mic_noise_suppression, "", false);
                        if self.draft.mic_noise_suppression != prev_ns {
                            self.engine
                                .set_mic_noise_suppression(self.draft.mic_noise_suppression);
                        }
                        ui.end_row();

                        if self.draft.mic_noise_suppression {
                            ui.label("Сила подавления");
                            ui.vertical(|ui| {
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
                                ui.label(
                                    RichText::new(
                                        "60–75% убирает клавиатуру и сохраняет живой голос",
                                    )
                                    .size(11.0)
                                    .color(Color32::from_rgb(130, 142, 162)),
                                );
                            });
                            ui.end_row();
                        }

                        ui.label("Порог шума (Noise Gate)");
                        ui.horizontal(|ui| {
                            let mut gate_pct = (self.draft.mic_noise_gate * 100.0).round() as u32;
                            let resp =
                                ui.add(egui::Slider::new(&mut gate_pct, 0..=25).suffix("%"));
                            if resp.changed() {
                                self.draft.mic_noise_gate = gate_pct as f32 / 100.0;
                                self.engine.set_mic_noise_gate(self.draft.mic_noise_gate);
                            }
                            let hint = if gate_pct == 0 {
                                "выкл"
                            } else {
                                "отсекает фон"
                            };
                            ui.label(
                                RichText::new(hint)
                                    .size(11.5)
                                    .color(Color32::from_rgb(130, 142, 162)),
                            );
                        });
                        ui.end_row();

                        ui.label("Режим дорожки");
                        ui.vertical(|ui| {
                            ui.radio_value(
                                &mut self.draft.mic_separate_track,
                                false,
                                "Смешивать с игрой (слышно везде — Discord, плеер Windows)",
                            );
                            ui.radio_value(
                                &mut self.draft.mic_separate_track,
                                true,
                                "Отдельная 2-я дорожка (для монтажа в Premiere / DaVinci)",
                            );
                        });
                        ui.end_row();
                    });
            }
        });

        ui.add_space(12.0);

        // Collapsible Pro audio settings (AAC bitrate)
        card(ui, |ui| {
            egui::CollapsingHeader::new(
                RichText::new("Расширенные настройки (Pro)")
                    .size(13.0)
                    .strong()
                    .color(Color32::from_rgb(196, 206, 224)),
            )
            .id_salt("audio_pro_header")
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(8.0);
                egui::Grid::new("audio_pro_grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .min_col_width(155.0)
                    .show(ui, |ui| {
                        ui.label("Битрейт аудио (AAC)");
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
                        ui.end_row();

                        ui.label("Сдвиг синхронизации (мс)");
                        ui.horizontal(|ui| {
                            let resp = ui.add(
                                egui::Slider::new(&mut self.draft.audio_offset_ms, -200..=200)
                                    .step_by(5.0)
                                    .suffix(" мс"),
                            );
                            if resp.changed() {
                                self.engine.set_audio_offset_ms(self.draft.audio_offset_ms);
                            }
                            if self.draft.audio_offset_ms != 0 && ui.small_button("Сброс").clicked()
                            {
                                self.draft.audio_offset_ms = 0;
                                self.engine.set_audio_offset_ms(0);
                            }
                            ui.label(
                                RichText::new("для Bluetooth-наушников")
                                    .size(11.5)
                                    .color(Color32::from_rgb(130, 142, 162)),
                            );
                        });
                        ui.end_row();
                    });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Если системный Windows AAC-энкодер не поддерживает 256/320 kbps, автоматически применится 192 kbps.",
                    )
                    .size(11.0)
                    .color(Color32::from_rgb(130, 142, 162)),
                );
            });
        });
    }

    fn render_overlay_general_tab(&mut self, ui: &mut egui::Ui) {
        page_header(
            ui,
            "Оверлей и Общие",
            "Безопасный оверлей без инжекта, горячие клавиши, сортировка и квота папки",
        );

        card(ui, |ui| {
            ui.label(
                RichText::new("Оверлей (скрыт от записи)")
                    .size(13.0)
                    .strong()
                    .color(Color32::from_rgb(214, 222, 235)),
            );
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                toggle_switch(
                    ui,
                    &mut self.draft.overlay_toasts_enabled,
                    "Toast-уведомления при сохранении и паузе",
                    false,
                );
                ui.add_space(12.0);
                if ui.small_button("Проверить Toast").clicked() {
                    if let Some(ref ov) = self.overlay {
                        ov.update_settings(
                            true,
                            self.draft.overlay_indicator_enabled,
                            self.draft.overlay_corner,
                        );
                        ov.show_toast(
                            "Откат сохранён",
                            format!(
                                "{} • ~{:.1} МБ",
                                format_duration_short(self.draft.buffer_secs),
                                self.draft.estimated_size_mb()
                            ),
                            ToastKind::Saved,
                        );
                    }
                }
            });

            ui.add_space(6.0);
            toggle_switch(
                ui,
                &mut self.draft.overlay_indicator_enabled,
                "Мини-индикатор REC / LIVE в углу экрана во время записи",
                false,
            );

            ui.add_space(10.0);
            egui::Grid::new("overlay_grid")
                .num_columns(2)
                .spacing([18.0, 10.0])
                .min_col_width(175.0)
                .show(ui, |ui| {
                    ui.label("Угол экрана");
                    egui::ComboBox::from_id_salt("overlay_corner_combo")
                        .selected_text(self.draft.overlay_corner.label())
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
                                    corner.label(),
                                );
                            }
                        });
                    ui.end_row();

                    ui.label("Быстрая панель оверлея");
                    hotkey_bind_button(
                        ui,
                        &self.draft.overlay_hotkey,
                        self.binding_hotkey == Some(BindingTarget::OverlayPanel),
                        || self.binding_hotkey = Some(BindingTarget::OverlayPanel),
                    );
                    ui.end_row();
                });
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            ui.label(
                RichText::new("Горячие клавиши и хранение")
                    .size(13.0)
                    .strong()
                    .color(Color32::from_rgb(214, 222, 235)),
            );
            ui.add_space(8.0);

            egui::Grid::new("general_settings_grid")
                .num_columns(2)
                .spacing([18.0, 10.0])
                .min_col_width(175.0)
                .show(ui, |ui| {
                    ui.label("Сохранить откат");
                    hotkey_bind_button(
                        ui,
                        &self.draft.hotkey,
                        self.binding_hotkey == Some(BindingTarget::SaveReplay),
                        || self.binding_hotkey = Some(BindingTarget::SaveReplay),
                    );
                    ui.end_row();

                    ui.label("Обычная запись (Старт/Стоп)");
                    hotkey_bind_button(
                        ui,
                        &self.draft.record_hotkey,
                        self.binding_hotkey == Some(BindingTarget::DirectRecord),
                        || self.binding_hotkey = Some(BindingTarget::DirectRecord),
                    );
                    ui.end_row();

                    ui.label("Микрофон (Вкл/Выкл)");
                    ui.horizontal(|ui| {
                        let label = if self.draft.mic_mute_hotkey.trim().is_empty() {
                            "Не назначен (напр. Ctrl+M)"
                        } else {
                            self.draft.mic_mute_hotkey.as_str()
                        };
                        hotkey_bind_button(
                            ui,
                            label,
                            self.binding_hotkey == Some(BindingTarget::MicMute),
                            || self.binding_hotkey = Some(BindingTarget::MicMute),
                        );
                        if !self.draft.mic_mute_hotkey.trim().is_empty()
                            && ui.small_button("Сброс").clicked()
                        {
                            self.draft.mic_mute_hotkey.clear();
                        }
                    });
                    ui.end_row();

                    ui.label("Папка для откатов");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.output_dir_text)
                                .desired_width(240.0),
                        );
                        if ui.button("Выбрать...").clicked() {
                            let tx = self.cmd_tx.clone();
                            let ctx_clone = self.ctx.clone();
                            thread::spawn(move || {
                                if let Some(folder) = pick_folder_dialog() {
                                    let _ = tx.send(UiCommand::PickedFolder(folder));
                                    ctx_clone.request_repaint();
                                }
                            });
                        }
                        if ui.button("Открыть").clicked() {
                            let p = PathBuf::from(self.output_dir_text.trim());
                            let resolved = if p.is_absolute() {
                                p
                            } else {
                                std::env::current_dir().unwrap_or_default().join(p)
                            };
                            open_folder_in_explorer(&resolved);
                        }
                    });
                    ui.end_row();

                    ui.label("Лимит папки откатов");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::DragValue::new(&mut self.draft.max_folder_gb)
                                .range(0..=5000)
                                .speed(1.0)
                                .suffix(" ГБ"),
                        );
                        let lbl = if self.draft.max_folder_gb == 0 {
                            "0 = без лимита"
                        } else {
                            "старые клипы удаляются автоматически"
                        };
                        ui.label(
                            RichText::new(lbl)
                                .size(11.5)
                                .color(Color32::from_rgb(130, 142, 162)),
                        );
                    });
                    ui.end_row();
                });

            ui.add_space(12.0);
            toggle_switch(
                ui,
                &mut self.draft.minimize_to_tray_on_close,
                "Сворачивать в трей при закрытии окна (X)",
                false,
            );
            ui.add_space(6.0);
            toggle_switch(
                ui,
                &mut self.draft.sort_by_game_folder,
                "Сортировать откаты по подпапкам игр (<Папка>/<Игра>/...)",
                false,
            );
            ui.add_space(6.0);
            toggle_switch(
                ui,
                &mut self.draft.autostart,
                "Запускать вместе с Windows",
                false,
            );
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);

            toggle_switch(
                ui,
                &mut self.draft.play_sound_on_save,
                "Звуковой сигнал при сохранении отката",
                true,
            );

            if self.draft.play_sound_on_save {
                ui.add_space(8.0);
                egui::Grid::new("save_sound_grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .min_col_width(175.0)
                    .show(ui, |ui| {
                        ui.label("Пресет звука");
                        ui.horizontal(|ui| {
                            egui::ComboBox::from_id_salt("save_sound_preset_combo")
                                .selected_text(self.draft.save_sound_preset.label())
                                .width(235.0)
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
                                            preset.label(),
                                        );
                                    }
                                });

                            if ui.button("Проверить").clicked() {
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
                        });
                        ui.end_row();

                        ui.label("Громкость сигнала");
                        let mut vol_pct = (self.draft.save_sound_volume * 100.0).round() as u32;
                        if ui
                            .add(egui::Slider::new(&mut vol_pct, 10..=100).suffix("%"))
                            .changed()
                        {
                            self.draft.save_sound_volume = (vol_pct as f32 / 100.0).clamp(0.1, 1.0);
                        }
                        ui.end_row();

                        if self.draft.save_sound_preset == SaveSoundPreset::Custom {
                            ui.label("Файл звука (.wav)");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.custom_sound_path_text)
                                        .hint_text("Путь к .wav файлу...")
                                        .desired_width(240.0),
                                );
                                if ui.button("Выбрать...").clicked() {
                                    let tx = self.cmd_tx.clone();
                                    let ctx_clone = self.ctx.clone();
                                    thread::spawn(move || {
                                        if let Some(wav_path) = pick_wav_dialog() {
                                            let _ = tx.send(UiCommand::PickedWav(wav_path));
                                            ctx_clone.request_repaint();
                                        }
                                    });
                                }
                            });
                            ui.end_row();
                        }
                    });
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("Версия rust-replay: v{}", env!("CARGO_PKG_VERSION")))
                        .size(12.5)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(8.0);
                let btn_label = if self.checking_updates {
                    "Проверка..."
                } else {
                    "Проверить обновления"
                };
                if ui
                    .add_enabled(!self.checking_updates, egui::Button::new(btn_label))
                    .clicked()
                {
                    self.checking_updates = true;
                    self.update_status = None;
                    let tx = self.cmd_tx.clone();
                    let ctx_clone = self.ctx.clone();
                    let current_ver = env!("CARGO_PKG_VERSION").to_string();
                    let _ = thread::Builder::new()
                        .name("github-update-check".to_string())
                        .spawn(move || {
                            let res = check_github_latest_release(&current_ver)
                                .map_err(|e| format!("{e:#}"));
                            let _ = tx.send(UiCommand::UpdateCheckFinished(res));
                            ctx_clone.request_repaint();
                        });
                }

                if ui
                    .button("Скопировать лог")
                    .on_hover_text("Копировать rust-replay.log в буфер (Ctrl+V в Discord / Telegram)")
                    .clicked()
                {
                    let log_path = current_log_path();
                    if log_path.exists() {
                        match copy_file_to_clipboard(&log_path) {
                            Ok(()) => {
                                self.ui_feedback = Some((
                                    "rust-replay.log скопирован! Нажмите Ctrl+V в Discord или Telegram"
                                        .to_string(),
                                    false,
                                ));
                            }
                            Err(err) => {
                                self.ui_feedback =
                                    Some((format!("Ошибка копирования лога: {err}"), true));
                            }
                        }
                    } else {
                        self.ui_feedback = Some(("Файл rust-replay.log не найден".to_string(), true));
                    }
                }

                if ui
                    .button("Папка лога")
                    .on_hover_text("Показать rust-replay.log в проводнике")
                    .clicked()
                {
                    let log_path = current_log_path();
                    if log_path.exists() {
                        reveal_file_in_explorer(&log_path);
                    } else if let Some(parent) = log_path.parent() {
                        open_folder_in_explorer(parent);
                    }
                }

                if let Some((ref msg, is_err)) = self.update_status {
                    ui.add_space(6.0);
                    let col = if is_err {
                        Color32::from_rgb(248, 113, 113)
                    } else {
                        Color32::from_rgb(74, 222, 128)
                    };
                    ui.label(RichText::new(msg).size(11.5).color(col));
                }
            });
        });
    }
}

// ── UI Building Blocks ──────────────────────────────────────────────────────────────────

/// Muted-by-default compact action button for recent clip cards (brightens cleanly on hover).
fn clip_subtle_button(ui: &mut egui::Ui, label: &str, min_w: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(min_w, 24.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if hovered {
            Color32::from_rgb(40, 48, 62)
        } else {
            Color32::from_rgba_unmultiplied(28, 34, 43, 175)
        };
        let border = if hovered {
            Color32::from_rgb(71, 85, 105)
        } else {
            Color32::from_rgba_unmultiplied(56, 65, 80, 120)
        };
        let text_col = if hovered { TEXT_PRIMARY } else { TEXT_SECONDARY };

        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(11.5),
            text_col,
        );
    }
    resp
}

/// Compact vector-icon button for copying a clip file (`CF_HDROP`) directly into Discord/Telegram.
fn clip_copy_button(ui: &mut egui::Ui, copied: bool) -> egui::Response {
    let label = if copied { "Скопировано!" } else { "Копировать" };
    let desired = Vec2::new(if copied { 108.0 } else { 98.0 }, 24.0);
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if copied {
            Color32::from_rgb(22, 68, 44)
        } else if hovered {
            Color32::from_rgb(40, 48, 62)
        } else {
            Color32::from_rgba_unmultiplied(28, 34, 43, 175)
        };
        let stroke_col = if copied {
            Color32::from_rgb(74, 222, 128)
        } else if hovered {
            Color32::from_rgb(71, 85, 105)
        } else {
            Color32::from_rgba_unmultiplied(56, 65, 80, 120)
        };
        let text_col = if copied {
            Color32::from_rgb(134, 239, 172)
        } else if hovered {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };

        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, stroke_col),
            egui::StrokeKind::Inside,
        );

        // Minimalist clipboard / checkmark vector icon (12x12)
        let ic = Pos2::new(rect.left() + 13.0, rect.center().y);
        let stroke = Stroke::new(1.3, text_col);
        if copied {
            p.line_segment([Pos2::new(ic.x - 4.0, ic.y), Pos2::new(ic.x - 1.0, ic.y + 3.0)], stroke);
            p.line_segment([Pos2::new(ic.x - 1.0, ic.y + 3.0), Pos2::new(ic.x + 4.5, ic.y - 3.5)], stroke);
        } else {
            let board = Rect::from_center_size(Pos2::new(ic.x, ic.y + 1.0), Vec2::new(8.5, 10.0));
            p.rect_stroke(board, CornerRadius::same(1), stroke, egui::StrokeKind::Inside);
            let clip_top = Rect::from_center_size(Pos2::new(ic.x, ic.y - 4.0), Vec2::new(4.5, 2.5));
            p.rect_filled(clip_top, CornerRadius::same(1), text_col);
        }

        p.text(
            Pos2::new(rect.left() + 23.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(11.5),
            text_col,
        );
    }
    resp
}

/// Compact vector trash-can button that moves an unwanted clip to the Windows Recycle Bin.
fn clip_trash_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(26.0, 24.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if hovered {
            Color32::from_rgb(76, 29, 36)
        } else {
            Color32::from_rgba_unmultiplied(28, 34, 43, 140)
        };
        let border = if hovered {
            ACCENT_RED
        } else {
            Color32::from_rgba_unmultiplied(56, 65, 80, 110)
        };
        let icon_col = if hovered {
            Color32::from_rgb(252, 165, 165)
        } else {
            TEXT_MUTED
        };
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );

        let c = rect.center();
        let st = Stroke::new(1.3, icon_col);
        // Lid + handle
        p.line_segment([Pos2::new(c.x - 5.0, c.y - 3.5), Pos2::new(c.x + 5.0, c.y - 3.5)], st);
        p.line_segment([Pos2::new(c.x - 2.0, c.y - 5.5), Pos2::new(c.x + 2.0, c.y - 5.5)], st);
        // Bin body
        let body = Rect::from_min_max(
            Pos2::new(c.x - 4.0, c.y - 3.0),
            Pos2::new(c.x + 4.0, c.y + 5.5),
        );
        p.rect_stroke(body, CornerRadius::same(1), st, egui::StrokeKind::Inside);
        // Inner ribs
        p.line_segment([Pos2::new(c.x - 1.3, c.y - 1.0), Pos2::new(c.x - 1.3, c.y + 3.5)], st);
        p.line_segment([Pos2::new(c.x + 1.3, c.y - 1.0), Pos2::new(c.x + 1.3, c.y + 3.5)], st);
    }
    resp
}

fn format_duration_short(total_secs: u32) -> String {
    if total_secs >= 60 && total_secs.is_multiple_of(60) {
        format!("{} мин", total_secs / 60)
    } else if total_secs >= 60 {
        format!("{} мин {} с", total_secs / 60, total_secs % 60)
    } else {
        format!("{total_secs} с")
    }
}

fn format_mm_ss(total_secs: u32) -> String {
    format!("{:02}:{:02}", total_secs / 60, total_secs % 60)
}

fn page_header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(
        RichText::new(title)
            .family(semibold_family())
            .size(20.0)
            .color(Color32::from_rgb(241, 245, 249)),
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new(subtitle)
            .size(12.5)
            .color(Color32::from_rgb(136, 148, 168)),
    );
    ui.add_space(14.0);
}

fn card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            add_contents(ui);
        });
}

fn toggle_switch(ui: &mut egui::Ui, on: &mut bool, label: &str, strong_label: bool) -> egui::Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let desired_size = Vec2::new(36.0, 20.0);
        let (rect, mut resp) = ui.allocate_exact_size(desired_size, egui::Sense::click());
        if resp.clicked() {
            *on = !*on;
            resp.mark_changed();
        }
        let painter = ui.painter();
        let radius = rect.height() * 0.5;
        let track_fill = if *on {
            ACCENT_BLUE
        } else if resp.hovered() {
            Color32::from_rgb(48, 56, 70)
        } else {
            BORDER_SUBTLE
        };
        painter.rect_filled(rect, CornerRadius::same(radius as u8), track_fill);
        painter.rect_stroke(
            rect,
            CornerRadius::same(radius as u8),
            Stroke::new(
                1.0,
                if *on {
                    Color32::from_rgb(96, 165, 250)
                } else {
                    Color32::from_rgb(56, 65, 80)
                },
            ),
            egui::StrokeKind::Inside,
        );
        let knob_r = rect.height() * 0.5 - 3.0;
        let knob_x = if *on {
            rect.right() - radius
        } else {
            rect.left() + radius
        };
        painter.circle_filled(Pos2::new(knob_x, rect.center().y), knob_r, TEXT_PRIMARY);

        if !label.is_empty() {
            let mut txt = RichText::new(label)
                .size(if strong_label { 13.5 } else { 12.5 })
                .color(if strong_label {
                    TEXT_PRIMARY
                } else {
                    Color32::from_rgb(214, 222, 235)
                });
            if strong_label {
                txt = txt.strong();
            }
            let lbl_resp = ui.add(egui::Label::new(txt).sense(egui::Sense::click()));
            if lbl_resp.clicked() {
                *on = !*on;
                resp.mark_changed();
            }
        }
        resp
    })
    .inner
}

fn segmented_container(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(BG_BASE)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(3.0, 3.0);
                add_contents(ui);
            });
        });
}

fn segment_pill(ui: &mut egui::Ui, selected: bool, label: &str) -> egui::Response {
    let (fill, text_col, stroke) = if selected {
        (
            ACCENT_BLUE,
            Color32::WHITE,
            Stroke::new(1.0, Color32::from_rgb(96, 165, 250)),
        )
    } else {
        (Color32::TRANSPARENT, TEXT_SECONDARY, Stroke::NONE)
    };
    let mut text = RichText::new(label).size(12.0).color(text_col);
    if selected {
        text = text.strong();
    }
    let btn = egui::Button::new(text)
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(0.0, 26.0));
    ui.add(btn)
}

fn draw_buffer_progress_bar(ui: &mut egui::Ui, ratio: f32, is_live_recording: bool) {
    let width = ui.available_width().max(120.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 9.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(5), BG_BASE);
    painter.rect_stroke(
        rect,
        CornerRadius::same(5),
        Stroke::new(1.0, BORDER_SUBTLE),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink(1.0);
    let filled_w = (inner.width() * ratio.clamp(0.0, 1.0)).max(0.0);
    if filled_w >= 3.0 {
        // Render a smooth horizontal gradient pill via layered slices (zero texture overhead).
        let (c_start, c_end) = if is_live_recording {
            (ACCENT_BRAND, ACCENT_RED)
        } else {
            (Color32::from_rgb(37, 99, 235), Color32::from_rgb(96, 165, 250))
        };
        let steps = 20usize;
        let slice_w = filled_w / steps as f32;
        for i in 0..steps {
            let t = i as f32 / (steps - 1) as f32;
            let col = Color32::from_rgb(
                (c_start.r() as f32 + (c_end.r() as f32 - c_start.r() as f32) * t).round() as u8,
                (c_start.g() as f32 + (c_end.g() as f32 - c_start.g() as f32) * t).round() as u8,
                (c_start.b() as f32 + (c_end.b() as f32 - c_start.b() as f32) * t).round() as u8,
            );
            let x0 = inner.left() + i as f32 * slice_w;
            let x1 = if i + 1 == steps {
                inner.left() + filled_w
            } else {
                x0 + slice_w + 0.7
            };
            let seg = Rect::from_min_max(Pos2::new(x0, inner.top()), Pos2::new(x1, inner.bottom()));
            let cr = CornerRadius {
                nw: if i == 0 { 4 } else { 0 },
                sw: if i == 0 { 4 } else { 0 },
                ne: if i + 1 == steps { 4 } else { 0 },
                se: if i + 1 == steps { 4 } else { 0 },
            };
            painter.rect_filled(seg, cr, col);
        }
    }
}

#[derive(Clone, Copy)]
enum ActionIcon {
    Replay,
    Record,
    Stop,
    Pause,
    Play,
    Folder,
}

fn icon_action_button(
    ui: &mut egui::Ui,
    icon: ActionIcon,
    label: &str,
    fill: Color32,
    text_col: Color32,
    enabled: bool,
    min_width: f32,
) -> egui::Response {
    let height = 36.0;
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(12.5),
        if enabled { text_col } else { TEXT_MUTED },
    );
    let content_w = 16.0 + 7.0 + galley.size().x + 24.0;
    let size = Vec2::new(content_w.max(min_width), height);

    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let painter = ui.painter();

    let bg = if !enabled {
        Color32::from_rgb(24, 28, 36)
    } else if resp.is_pointer_button_down_on() {
        fill.linear_multiply(0.88)
    } else if resp.hovered() {
        if fill == BG_ELEVATED || fill == BG_BASE {
            Color32::from_rgb(38, 46, 58)
        } else {
            fill.linear_multiply(1.08)
        }
    } else {
        fill
    };

    painter.rect_filled(rect, CornerRadius::same(8), bg);
    if fill == BG_ELEVATED || fill == BG_BASE || !enabled {
        painter.rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(1.0, BORDER_SUBTLE),
            egui::StrokeKind::Inside,
        );
    }

    let fg = if enabled { text_col } else { TEXT_MUTED };
    let total_inner_w = 16.0 + 7.0 + galley.size().x;
    let start_x = rect.center().x - total_inner_w * 0.5;
    let icon_rect = Rect::from_center_size(
        Pos2::new(start_x + 8.0, rect.center().y),
        Vec2::splat(15.0),
    );
    draw_action_icon(painter, icon_rect, icon, fg);
    let text_pos = Pos2::new(start_x + 23.0, rect.center().y - galley.size().y * 0.5);
    painter.galley(text_pos, galley, fg);

    resp
}

fn draw_action_icon(painter: &egui::Painter, rect: Rect, icon: ActionIcon, color: Color32) {
    let c = rect.center();
    let s = Stroke::new(1.6, color);
    match icon {
        ActionIcon::Replay => {
            // Circular counter-clockwise replay arc + crisp arrowhead
            let r = 5.4;
            let pts: Vec<Pos2> = (0..=14)
                .map(|i| {
                    let ang = -2.2 + (i as f32 / 14.0) * 4.7;
                    Pos2::new(c.x + r * ang.cos(), c.y + r * ang.sin())
                })
                .collect();
            painter.add(egui::Shape::line(pts, s));
            let tip = Pos2::new(c.x + r * (-2.2f32).cos(), c.y + r * (-2.2f32).sin());
            painter.line_segment([tip, Pos2::new(tip.x + 3.6, tip.y - 0.6)], s);
            painter.line_segment([tip, Pos2::new(tip.x + 0.5, tip.y + 3.6)], s);
        }
        ActionIcon::Record => {
            painter.circle_stroke(c, 5.5, Stroke::new(1.4, color));
            painter.circle_filled(c, 2.7, ACCENT_RED);
        }
        ActionIcon::Stop => {
            painter.rect_filled(
                Rect::from_center_size(c, Vec2::splat(8.5)),
                CornerRadius::same(2),
                color,
            );
        }
        ActionIcon::Pause => {
            painter.rect_filled(
                Rect::from_center_size(Pos2::new(c.x - 2.6, c.y), Vec2::new(2.6, 9.5)),
                CornerRadius::same(1),
                color,
            );
            painter.rect_filled(
                Rect::from_center_size(Pos2::new(c.x + 2.6, c.y), Vec2::new(2.6, 9.5)),
                CornerRadius::same(1),
                color,
            );
        }
        ActionIcon::Play => {
            let tri = vec![
                Pos2::new(c.x - 3.2, c.y - 4.8),
                Pos2::new(c.x + 4.8, c.y),
                Pos2::new(c.x - 3.2, c.y + 4.8),
            ];
            painter.add(egui::Shape::convex_polygon(tri, color, Stroke::NONE));
        }
        ActionIcon::Folder => {
            let body = Rect::from_min_max(
                Pos2::new(c.x - 6.0, c.y - 3.0),
                Pos2::new(c.x + 6.0, c.y + 5.0),
            );
            painter.rect_stroke(body, CornerRadius::same(2), s, egui::StrokeKind::Middle);
            painter.line_segment(
                [Pos2::new(c.x - 6.0, c.y - 3.0), Pos2::new(c.x - 4.5, c.y - 5.2)],
                s,
            );
            painter.line_segment(
                [Pos2::new(c.x - 4.5, c.y - 5.2), Pos2::new(c.x - 0.5, c.y - 5.2)],
                s,
            );
            painter.line_segment(
                [Pos2::new(c.x - 0.5, c.y - 5.2), Pos2::new(c.x + 1.0, c.y - 3.0)],
                s,
            );
        }
    }
}

fn draw_nav_icon(painter: &egui::Painter, rect: Rect, tab: NavTab, color: Color32) {
    let c = rect.center();
    let s = Stroke::new(1.5, color);
    match tab {
        NavTab::Home => {
            // Minimalist house outline
            let roof = vec![
                Pos2::new(c.x - 6.0, c.y - 0.5),
                Pos2::new(c.x, c.y - 5.8),
                Pos2::new(c.x + 6.0, c.y - 0.5),
            ];
            painter.add(egui::Shape::line(roof, s));
            let walls = vec![
                Pos2::new(c.x - 4.4, c.y - 1.2),
                Pos2::new(c.x - 4.4, c.y + 5.2),
                Pos2::new(c.x + 4.4, c.y + 5.2),
                Pos2::new(c.x + 4.4, c.y - 1.2),
            ];
            painter.add(egui::Shape::line(walls, s));
        }
        NavTab::Video => {
            // Crisp video camera outline
            let body = Rect::from_min_max(
                Pos2::new(c.x - 6.2, c.y - 4.0),
                Pos2::new(c.x + 2.4, c.y + 4.0),
            );
            painter.rect_stroke(body, CornerRadius::same(2), s, egui::StrokeKind::Middle);
            let lens = vec![
                Pos2::new(c.x + 2.4, c.y - 1.5),
                Pos2::new(c.x + 6.2, c.y - 3.6),
                Pos2::new(c.x + 6.2, c.y + 3.6),
                Pos2::new(c.x + 2.4, c.y + 1.5),
            ];
            painter.add(egui::Shape::line(lens, s));
        }
        NavTab::Audio => {
            // Minimalist microphone capsule + cradle + stand
            let cap = Rect::from_min_max(
                Pos2::new(c.x - 2.6, c.y - 6.0),
                Pos2::new(c.x + 2.6, c.y + 1.0),
            );
            painter.rect_stroke(cap, CornerRadius::same(3), s, egui::StrokeKind::Middle);
            let arc: Vec<Pos2> = (0..=8)
                .map(|i| {
                    let ang = 0.0 + (i as f32 / 8.0) * std::f32::consts::PI;
                    Pos2::new(c.x + 4.6 * ang.cos(), c.y - 0.5 + 4.2 * ang.sin())
                })
                .collect();
            painter.add(egui::Shape::line(arc, s));
            painter.line_segment([Pos2::new(c.x, c.y + 3.7), Pos2::new(c.x, c.y + 6.0)], s);
            painter.line_segment(
                [Pos2::new(c.x - 2.8, c.y + 6.0), Pos2::new(c.x + 2.8, c.y + 6.0)],
                s,
            );
        }
        NavTab::OverlayGeneral => {
            // Three clean horizontal sliders
            for (dy, knob_x) in [(-4.2f32, c.x - 2.2), (0.0, c.x + 2.4), (4.2, c.x - 1.0)] {
                painter.line_segment(
                    [Pos2::new(c.x - 6.0, c.y + dy), Pos2::new(c.x + 6.0, c.y + dy)],
                    Stroke::new(1.3, color),
                );
                painter.circle_filled(Pos2::new(knob_x, c.y + dy), 1.9, color);
            }
        }
    }
}

fn nav_item(ui: &mut egui::Ui, current: &mut NavTab, tab: NavTab, label: &str) {
    let selected = *current == tab;
    let size = Vec2::new(ui.available_width(), 36.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());

    let fill = if selected {
        Color32::from_rgb(27, 34, 52) // #1b2234 soft modern active fill
    } else if resp.hovered() {
        Color32::from_rgb(20, 25, 35)
    } else {
        Color32::TRANSPARENT
    };
    let text_col = if selected {
        TEXT_PRIMARY
    } else if resp.hovered() {
        Color32::from_rgb(214, 222, 235)
    } else {
        TEXT_SECONDARY
    };
    let icon_col = if selected { ACCENT_BRAND } else { text_col };

    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), fill);
    if selected {
        // Sleek 3 px vertical neon-orange accent indicator bar on the left edge (Win11 / Linear style)
        let accent_bar = Rect::from_min_max(
            Pos2::new(rect.left() + 3.0, rect.top() + 7.0),
            Pos2::new(rect.left() + 6.0, rect.bottom() - 7.0),
        );
        painter.rect_filled(accent_bar, CornerRadius::same(2), ACCENT_BRAND);
    }

    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 21.0, rect.center().y),
        Vec2::splat(15.0),
    );
    draw_nav_icon(painter, icon_rect, tab, icon_col);

    let font_id = if selected {
        egui::FontId::new(13.0, semibold_family())
    } else {
        egui::FontId::proportional(13.0)
    };
    let galley = painter.layout_no_wrap(label.to_string(), font_id, text_col);
    let text_pos = Pos2::new(rect.left() + 36.0, rect.center().y - galley.size().y * 0.5);
    painter.galley(text_pos, galley, text_col);

    if resp.clicked() {
        *current = tab;
    }
    ui.add_space(4.0);
}

fn extract_game_badge(filename: &str) -> &str {
    let stem = filename.strip_suffix(".mp4").unwrap_or(filename);
    let raw = stem.split('_').next().unwrap_or("Clip");
    if raw.is_empty() || raw.chars().all(|c| c.is_ascii_digit() || c == '-') {
        "Clip"
    } else {
        raw
    }
}

fn draw_game_badge(ui: &mut egui::Ui, game: &str) {
    let lower = game.to_ascii_lowercase();
    let (bg, border, fg) = if lower == "desktop" || lower == "clip" {
        (
            Color32::from_rgb(33, 39, 50),
            Color32::from_rgb(56, 65, 80),
            TEXT_SECONDARY,
        )
    } else {
        // Deterministic pleasing accent tint per game name.
        let hash: usize = lower
            .bytes()
            .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
        match hash % 5 {
            0 => (
                Color32::from_rgba_unmultiplied(59, 130, 246, 38),
                Color32::from_rgb(59, 130, 246),
                Color32::from_rgb(147, 197, 253),
            ),
            1 => (
                Color32::from_rgba_unmultiplied(16, 185, 129, 36),
                Color32::from_rgb(16, 185, 129),
                Color32::from_rgb(110, 231, 183),
            ),
            2 => (
                Color32::from_rgba_unmultiplied(168, 85, 247, 36),
                Color32::from_rgb(168, 85, 247),
                Color32::from_rgb(216, 180, 254),
            ),
            3 => (
                Color32::from_rgba_unmultiplied(245, 158, 11, 36),
                Color32::from_rgb(217, 119, 6),
                Color32::from_rgb(252, 211, 77),
            ),
            _ => (
                Color32::from_rgba_unmultiplied(236, 72, 153, 36),
                Color32::from_rgb(219, 39, 119),
                Color32::from_rgb(249, 168, 212),
            ),
        }
    };

    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(game).size(11.0).strong().color(fg));
        });
}

fn preset_chip(
    ui: &mut egui::Ui,
    title: &str,
    sub: &str,
    selected: bool,
    on_click: impl FnOnce(),
) {
    let fill = if selected {
        Color32::from_rgba_unmultiplied(59, 130, 246, 30)
    } else {
        BG_BASE
    };
    let stroke = if selected {
        Stroke::new(1.5, ACCENT_BLUE)
    } else {
        Stroke::new(1.0, BORDER_SUBTLE)
    };

    let resp = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(11, 9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new(title).size(13.0).strong().color(TEXT_PRIMARY));
            ui.label(RichText::new(sub).size(11.5).color(TEXT_SECONDARY));
        })
        .response
        .interact(egui::Sense::click());

    if resp.clicked() {
        on_click();
    }
}

fn mode_card(
    ui: &mut egui::Ui,
    selected: bool,
    title: &str,
    description: &str,
    on_click: impl FnOnce(),
) {
    let fill = if selected {
        Color32::from_rgba_unmultiplied(59, 130, 246, 28)
    } else {
        BG_BASE
    };
    let stroke = if selected {
        Stroke::new(1.5, ACCENT_BLUE)
    } else {
        Stroke::new(1.0, BORDER_SUBTLE)
    };

    let resp = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let (dot_rect, _) =
                    ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
                let p = ui.painter();
                p.circle_stroke(
                    dot_rect.center(),
                    6.0,
                    Stroke::new(
                        1.5,
                        if selected {
                            ACCENT_BLUE
                        } else {
                            TEXT_MUTED
                        },
                    ),
                );
                if selected {
                    p.circle_filled(dot_rect.center(), 3.2, ACCENT_BLUE);
                }

                ui.vertical(|ui| {
                    ui.label(RichText::new(title).size(13.0).strong().color(TEXT_PRIMARY));
                    ui.label(RichText::new(description).size(11.5).color(TEXT_SECONDARY));
                });
            });
        })
        .response
        .interact(egui::Sense::click());

    if resp.clicked() {
        on_click();
    }
}

/// Draws a 24-segment VU-meter with a crisp vertical marker showing the current Noise Gate threshold.
fn draw_vu_meter(ui: &mut egui::Ui, level: f32, noise_gate: f32, width: f32, height: f32) {
    let level = level.clamp(0.0, 1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(rect, CornerRadius::same(4), Color32::from_rgb(16, 19, 26));
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0, Color32::from_rgb(44, 52, 68)),
        egui::StrokeKind::Inside,
    );

    let segments = 24;
    let gap = 2.0;
    let inner = rect.shrink(2.0);
    let seg_w = (inner.width() - gap * (segments - 1) as f32) / segments as f32;
    let gated_out = noise_gate > 0.0001 && level < noise_gate;

    for i in 0..segments {
        let frac = (i as f32 + 0.5) / segments as f32;
        if frac <= level {
            let color = if gated_out {
                // Dimmed blue-gray when signal is below Noise Gate threshold (muted).
                Color32::from_rgb(76, 88, 110)
            } else if frac < 0.65 {
                Color32::from_rgb(34, 197, 94)
            } else if frac < 0.85 {
                Color32::from_rgb(245, 158, 11)
            } else {
                Color32::from_rgb(239, 68, 68)
            };
            let x0 = inner.left() + i as f32 * (seg_w + gap);
            let seg_rect =
                Rect::from_min_size(Pos2::new(x0, inner.top()), Vec2::new(seg_w, inner.height()));
            painter.rect_filled(seg_rect, CornerRadius::same(2), color);
        }
    }

    // Draw vertical Noise Gate threshold tick mark on the VU bar.
    if noise_gate > 0.0001 {
        let gx = inner.left() + inner.width() * noise_gate.clamp(0.0, 1.0);
        painter.line_segment(
            [Pos2::new(gx, rect.top()), Pos2::new(gx, rect.bottom())],
            Stroke::new(2.0, Color32::from_rgb(250, 204, 21)),
        );
    }
}

fn hotkey_bind_button(
    ui: &mut egui::Ui,
    current_hotkey: &str,
    is_recording: bool,
    on_start: impl FnOnce(),
) {
    let (label, fill, stroke) = if is_recording {
        (
            "Нажмите комбинацию... (Esc)".to_string(),
            Color32::from_rgb(45, 62, 98),
            Stroke::new(1.5, Color32::from_rgb(96, 165, 250)),
        )
    } else {
        (
            current_hotkey.to_string(),
            Color32::from_rgb(30, 35, 47),
            Stroke::new(1.0, Color32::from_rgb(56, 66, 86)),
        )
    };

    let btn = egui::Button::new(
        RichText::new(label)
            .size(12.5)
            .strong()
            .color(Color32::from_rgb(236, 242, 248)),
    )
    .fill(fill)
    .stroke(stroke)
    .corner_radius(CornerRadius::same(6))
    .min_size(Vec2::new(190.0, 28.0));

    if ui.add(btn).clicked() {
        on_start();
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

fn current_log_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("rust-replay.log")))
        .unwrap_or_else(|| PathBuf::from("rust-replay.log"))
}

fn scan_recent_replays(
    dir: &Path,
    limit: usize,
    meta_cache: &mut ClipMetaCache,
) -> Vec<RecentReplay> {
    let mut files = collect_mp4_files(dir);
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let recent: Vec<RecentReplay> = files
        .into_iter()
        .take(limit)
        .map(|(modified, size, path)| {
            let dt: DateTime<Local> = modified.into();
            let filename = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let cache_key = (path.clone(), size, modified);
            let meta_tooltip = if let Some(cached) = meta_cache.get(&cache_key) {
                cached.clone()
            } else {
                let parsed = peek_mp4_metadata(&path)
                    .map(|m| m.summary_label())
                    .filter(|s| !s.is_empty());
                if meta_cache.len() > 128 {
                    meta_cache.clear();
                }
                meta_cache.insert(cache_key, parsed.clone());
                parsed
            };
            RecentReplay {
                path,
                filename,
                timestamp_label: dt.format("%d.%m.%Y %H:%M:%S").to_string(),
                size_mb: size as f64 / (1024.0 * 1024.0),
                meta_tooltip,
            }
        })
        .collect();
    recent
}

fn configure_fonts_and_theme(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    // Embed Inter Regular & SemiBold (full Latin + Cyrillic) directly into the binary.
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

    // Dedicated SemiBold family for crisp headings, brand title, and primary controls.
    fonts.families.insert(
        semibold_family(),
        vec![
            "inter_semibold".to_string(),
            "inter_regular".to_string(),
        ],
    );

    // Monospace font with Cyrillic + crisp fixed-width tabular digits for live counters/timers.
    let mono_bytes = std::fs::read(r"C:\Windows\Fonts\CascadiaMono.ttf")
        .or_else(|_| std::fs::read(r"C:\Windows\Fonts\consola.ttf"))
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

    // Clean typographic scale & comfortable spacing.
    ctx.all_styles_mut(|style| {
        use egui::{FontId, TextStyle};
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::new(20.0, semibold_family()));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(13.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(12.5));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(11.5));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(12.0));
        style.spacing.button_padding = Vec2::new(10.0, 5.0);
    });

    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_BASE;
    visuals.panel_fill = BG_BASE;
    visuals.extreme_bg_color = BG_SIDEBAR;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 46, 58);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(56, 66, 82));
    visuals.widgets.active.bg_fill = ACCENT_BLUE;
    visuals.selection.bg_fill = ACCENT_BLUE;
    visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(147, 197, 253));
    ctx.set_visuals(visuals);
}

fn setup_tray(
    ctx: &egui::Context,
    cmd_tx: &mpsc::Sender<UiCommand>,
    hotkey_label: &str,
    is_running: bool,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
) -> (Option<TrayIcon>, Option<MenuItem>, Option<MenuItem>) {
    let save_item = MenuItem::new(format!("Сохранить откат ({hotkey_label})"), true, None);
    let toggle_text = if is_running {
        "Пауза записи"
    } else {
        "Возобновить запись"
    };
    let toggle_item = MenuItem::new(toggle_text, true, None);
    let settings_item = MenuItem::new("Настройки", true, None);
    let folder_item = MenuItem::new("Открыть папку откатов", true, None);
    let exit_item = MenuItem::new("Выход", true, None);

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
            return (None, None, None);
        }
    };

    match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("rust-replay — игровой откат")
        .with_icon(icon)
        .build()
    {
        Ok(tray) => {
            info!("System tray icon initialized");
            (Some(tray), Some(save_item), Some(toggle_item))
        }
        Err(err) => {
            error!(?err, "Failed to create system tray icon");
            (None, None, None)
        }
    }
}

fn open_folder_in_explorer(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    if let Err(err) = Command::new("explorer").arg(dir).spawn() {
        warn!(path = %dir.display(), error = %err, "Failed to open folder in Explorer");
    }
}

fn open_file_with_default_app(path: &Path) {
    if let Err(err) = Command::new("explorer").arg(path).spawn() {
        warn!(path = %path.display(), error = %err, "Failed to open replay file");
    }
}

fn reveal_file_in_explorer(path: &Path) {
    let arg = format!("/select,{}", path.display());
    if let Err(err) = Command::new("explorer").arg(arg).spawn() {
        warn!(path = %path.display(), error = %err, "Failed to reveal replay in Explorer");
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
