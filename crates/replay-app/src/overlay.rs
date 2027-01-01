use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use anyhow::{Context, Result};
use tracing::{info, warn};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    BLENDFUNCTION, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FF_SWISS, GdiFlush, HBITMAP,
    HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, GetSystemMetrics, HWND_MESSAGE, IDC_ARROW, KillTimer, LoadCursorW, MSG,
    PostMessageW, PostThreadMessageW, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA,
    SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow, SetTimer, SetWindowDisplayAffinity,
    SetWindowPos, ShowWindow, SystemParametersInfoW, TranslateMessage, ULW_ALPHA,
    UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WM_APP, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_QUIT, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{HSTRING, PCWSTR};

use replay_core::OverlayCorner;

use crate::i18n::{Language, tr};

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_MOUSEACTIVATE: u32 = 0x0021;
const MA_NOACTIVATE: isize = 3;
const WM_DISPLAYCHANGE: u32 = 0x007E;
const WM_OVERLAY_WAKE: u32 = WM_APP + 10;
const TIMER_TOAST_ANIM: usize = 1;
const TOAST_FADE_TICK_MS: u32 = 25;

const TOAST_W: i32 = 316;
const TOAST_H: i32 = 66;
const IND_W: i32 = 82;
const IND_H: i32 = 28;
const PANEL_W: i32 = 840;
const PANEL_H: i32 = 66;
const MARGIN: i32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Saved,
    Paused,
    Resumed,
    Info,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayAction {
    SaveReplay,
    ToggleDirectRecording,
    ToggleMicMute,
    ToggleRecording,
    OpenSettings,
}

enum OverlayCmd {
    ShowToast {
        title: String,
        subtitle: String,
        kind: ToastKind,
        force: bool,
    },
    UpdateSettings {
        toasts_enabled: bool,
        indicator_enabled: bool,
        corner: OverlayCorner,
    },
    UpdateState {
        is_recording: bool,
        is_direct_recording: bool,
        mic_muted: bool,
    },
    SetLanguage(Language),
    ToggleQuickPanel,
}

/// Safe, zero-injection native Win32 overlay manager.
/// All overlay windows set `WDA_EXCLUDEFROMCAPTURE` so they never appear in DXGI recordings,
/// and consume 0% CPU/GPU while hidden.
pub struct OverlayManager {
    win32_thread_id: u32,
    wake_hwnd: isize,
    cmd_tx: mpsc::Sender<OverlayCmd>,
    any_visible: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl OverlayManager {
    pub fn start(
        action_tx: mpsc::Sender<OverlayAction>,
        any_visible: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<OverlayCmd>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(u32, isize)>>(1);
        let visible_for_thread = Arc::clone(&any_visible);

        let handle = thread::Builder::new()
            .name("win32-overlay".to_string())
            .spawn(move || {
                run_overlay_thread(cmd_rx, action_tx, visible_for_thread, ready_tx);
            })
            .context("Failed to spawn win32-overlay thread")?;

        match ready_rx.recv() {
            Ok(Ok((tid, wake_hwnd))) => {
                info!("Safe native Win32 overlay initialized (message-only wake HWND; zero TOPMOST/LAYERED/WDA windows while hidden)");
                Ok(Self {
                    win32_thread_id: tid,
                    wake_hwnd,
                    cmd_tx,
                    any_visible,
                    join_handle: Some(handle),
                })
            }
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(anyhow::anyhow!("Overlay thread exited unexpectedly"))
            }
        }
    }

    #[allow(dead_code)]
    pub fn is_any_visible(&self) -> bool {
        self.any_visible.load(Ordering::Relaxed)
    }

    pub fn update_settings(&self, toasts_enabled: bool, indicator_enabled: bool, corner: OverlayCorner) {
        self.send(OverlayCmd::UpdateSettings {
            toasts_enabled,
            indicator_enabled,
            corner,
        });
    }

    pub fn update_state(&self, is_recording: bool, is_direct_recording: bool, mic_muted: bool) {
        self.send(OverlayCmd::UpdateState {
            is_recording,
            is_direct_recording,
            mic_muted,
        });
    }

    pub fn show_toast(&self, title: impl Into<String>, subtitle: impl Into<String>, kind: ToastKind) {
        self.send(OverlayCmd::ShowToast {
            title: title.into(),
            subtitle: subtitle.into(),
            kind,
            force: false,
        });
    }

    /// Shows a one-shot preview toast (e.g. "Test" button in Settings) without mutating
    /// `toasts_enabled` or `indicator_enabled` on the overlay thread.
    pub fn show_test_toast(
        &self,
        title: impl Into<String>,
        subtitle: impl Into<String>,
        kind: ToastKind,
    ) {
        self.send(OverlayCmd::ShowToast {
            title: title.into(),
            subtitle: subtitle.into(),
            kind,
            force: true,
        });
    }

    pub fn toggle_quick_panel(&self) {
        self.send(OverlayCmd::ToggleQuickPanel);
    }

    pub fn set_language(&self, lang: Language) {
        self.send(OverlayCmd::SetLanguage(lang));
    }

    fn send(&self, cmd: OverlayCmd) {
        if self.cmd_tx.send(cmd).is_ok() {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.wake_hwnd as *mut _)),
                    WM_OVERLAY_WAKE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

impl Drop for OverlayManager {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.win32_thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Cached GDI `HDC` + `HBITMAP` (`CreateDIBSection`) kept alive for the lifetime of an active
/// toast so fade-in / fade-out ticks only invoke `UpdateLayeredWindow` with a new
/// `SourceConstantAlpha` (zero repeated `CreateCompatibleDC` / `CreateDIBSection` / `memcpy`).
/// Deterministically freed on `hide_toast()` and `Drop` exclusively on the overlay UI thread.
struct CachedLayeredSurface {
    mem_dc: HDC,
    hbmp: HBITMAP,
    old_bmp: HGDIOBJ,
    width: i32,
    height: i32,
    canvas_version: u64,
}

impl CachedLayeredSurface {
    fn from_bgra_premul(
        bgra_premul: &[u8],
        width: i32,
        height: i32,
        canvas_version: u64,
    ) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let expected_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))?;
        if bgra_premul.len() < expected_len {
            return None;
        }

        unsafe {
            let mem_dc: HDC = CreateCompatibleDC(None);
            if mem_dc.is_invalid() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(hbmp) =
                CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
            else {
                let _ = DeleteDC(mem_dc);
                return None;
            };
            if !bits_ptr.is_null() {
                std::ptr::copy_nonoverlapping(
                    bgra_premul.as_ptr(),
                    bits_ptr as *mut u8,
                    expected_len,
                );
            }
            let old_bmp = SelectObject(mem_dc, hbmp.into());
            Some(Self {
                mem_dc,
                hbmp,
                old_bmp,
                width,
                height,
                canvas_version,
            })
        }
    }

    fn present(&self, hwnd: HWND, screen_x: i32, screen_y: i32, const_alpha: u8) {
        let dst_pt = POINT {
            x: screen_x,
            y: screen_y,
        };
        let src_pt = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: const_alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&dst_pt),
                Some(&size),
                Some(self.mem_dc),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }
}

impl Drop for CachedLayeredSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old_bmp);
            let _ = DeleteObject(self.hbmp.into());
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

// Thread-local state accessed exclusively from the `"win32-overlay"` thread WndProc.
struct OverlayRuntime {
    hinstance: HINSTANCE,
    wake_hwnd: HWND,
    toast_hwnd: Option<HWND>,
    indicator_hwnd: Option<HWND>,
    panel_hwnd: Option<HWND>,
    cmd_rx: mpsc::Receiver<OverlayCmd>,
    action_tx: mpsc::Sender<OverlayAction>,
    toasts_enabled: bool,
    indicator_enabled: bool,
    corner: OverlayCorner,
    is_recording: bool,
    is_direct_recording: bool,
    mic_muted: bool,
    lang: Language,
    /// Cached desktop work area (`SPI_GETWORKAREA`), invalidated on `WM_DISPLAYCHANGE`.
    cached_work_area: Option<RECT>,
    // Toast animation state
    toast_active: bool,
    toast_visible: bool,
    toast_started: Instant,
    toast_last_alpha: Option<u8>,
    toast_hold_timer_set: bool,
    toast_title: String,
    toast_subtitle: String,
    toast_kind: ToastKind,
    toast_canvas: Vec<u8>, // cached premultiplied BGRA bitmap for fast alpha fades
    toast_canvas_version: u64,
    toast_surface: Option<CachedLayeredSurface>,
    toast_rendered_key: Option<(String, String, ToastKind)>,
    // Corner indicator state
    indicator_visible: bool,
    indicator_rendered_state: Option<(bool, OverlayCorner)>,
    // Quick panel state
    panel_visible: bool,
    hovered_button: Option<usize>,
    mouse_tracked: bool,
    // Shared visibility flag for pipeline telemetry (true iff any HWND is currently shown).
    any_visible: Arc<AtomicBool>,
}

impl OverlayRuntime {
    fn sync_visible_flag(&self) {
        self.any_visible.store(
            self.toast_visible || self.indicator_visible || self.panel_visible,
            Ordering::Relaxed,
        );
    }

    fn work_area(&mut self) -> RECT {
        if let Some(wa) = self.cached_work_area {
            return wa;
        }
        let wa = query_work_area();
        self.cached_work_area = Some(wa);
        wa
    }
}

static PANEL_BUTTON_RECTS: [(i32, i32, i32, i32); 6] = [
    (12, 13, 164, 53),  // 0: Save Replay (152 px)
    (172, 13, 298, 53), // 1: Record / Stop (126 px)
    (306, 13, 458, 53), // 2: Mic On/Off (152 px)
    (466, 13, 592, 53), // 3: Pause / Resume (126 px)
    (600, 13, 726, 53), // 4: Settings (126 px — fits UK "Налаштування" cleanly)
    (734, 13, 828, 53), // 5: Close (94 px)
];

// Single-threaded pointer storage safe because ONLY the overlay thread reads/writes it.
static OVERLAY_STATE: Mutex<Option<usize>> = Mutex::new(None);

fn run_overlay_thread(
    cmd_rx: mpsc::Receiver<OverlayCmd>,
    action_tx: mpsc::Sender<OverlayAction>,
    any_visible: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(u32, isize)>>,
) {
    let init_res = create_overlay_wake_window();
    let (hinstance, wake_hwnd) = match init_res {
        Ok(v) => v,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    any_visible.store(false, Ordering::Relaxed);

    let mut state = Box::new(OverlayRuntime {
        hinstance,
        wake_hwnd,
        toast_hwnd: None,
        indicator_hwnd: None,
        panel_hwnd: None,
        cmd_rx,
        action_tx,
        toasts_enabled: true,
        indicator_enabled: false,
        corner: OverlayCorner::TopRight,
        is_recording: true,
        is_direct_recording: false,
        mic_muted: false,
        lang: Language::Ru,
        cached_work_area: None,
        toast_active: false,
        toast_visible: false,
        toast_started: Instant::now(),
        toast_last_alpha: None,
        toast_hold_timer_set: false,
        toast_title: String::new(),
        toast_subtitle: String::new(),
        toast_kind: ToastKind::Saved,
        toast_canvas: Vec::new(),
        toast_canvas_version: 0,
        toast_surface: None,
        toast_rendered_key: None,
        indicator_visible: false,
        indicator_rendered_state: None,
        panel_visible: false,
        hovered_button: None,
        mouse_tracked: false,
        any_visible,
    });

    let raw_ptr = (&mut *state as *mut OverlayRuntime) as usize;
    *OVERLAY_STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(raw_ptr);

    let tid = unsafe { GetCurrentThreadId() };
    let _ = ready_tx.send(Ok((tid, wake_hwnd.0 as isize)));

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
    }

    *OVERLAY_STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    state.any_visible.store(false, Ordering::Relaxed);
    // Release any active cached GDI HDC/HBITMAP cleanly BEFORE destroying HWNDs.
    state.toast_surface = None;
    unsafe {
        if let Some(hwnd) = state.toast_hwnd.take() {
            if state.toast_active {
                let _ = KillTimer(Some(hwnd), TIMER_TOAST_ANIM);
            }
            let _ = DestroyWindow(hwnd);
        }
        if let Some(hwnd) = state.indicator_hwnd.take() {
            let _ = DestroyWindow(hwnd);
        }
        if let Some(hwnd) = state.panel_hwnd.take() {
            let _ = DestroyWindow(hwnd);
        }
        let _ = DestroyWindow(state.wake_hwnd);
    }
}

const OVERLAY_CLASS_NAME: &str = "RustReplaySafeOverlayClass";

/// Creates ONLY a lightweight message-only `HWND_MESSAGE` wake window (outside DWM composition
/// and desktop Z-order, with NO `WS_EX_TOPMOST`, `WS_EX_LAYERED`, or `WDA_EXCLUDEFROMCAPTURE`).
/// Actual layered overlay HWNDs are created lazily only while visible and destroyed on hide so
/// fullscreen games never see any dormant TOPMOST/LAYERED/WDA surface from `rust-replay`.
fn create_overlay_wake_window() -> Result<(HINSTANCE, HWND)> {
    let hmodule = unsafe { GetModuleHandleW(None).context("GetModuleHandleW failed")? };
    let hinstance = HINSTANCE(hmodule.0);
    let class_name = HSTRING::from(OVERLAY_CLASS_NAME);

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(overlay_wnd_proc),
        hInstance: hinstance,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let wake_hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            &class_name,
            &HSTRING::from("rust-replay wake"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        )
        .context("CreateWindowExW(message-only wake) failed")?
    };

    Ok((hinstance, wake_hwnd))
}

fn create_layered_overlay_window(
    hinstance: HINSTANCE,
    title: &str,
    ex_style: WINDOW_EX_STYLE,
    w: i32,
    h: i32,
) -> Option<HWND> {
    let class_name = HSTRING::from(OVERLAY_CLASS_NAME);
    let hwnd = match unsafe {
        CreateWindowExW(
            ex_style,
            &class_name,
            &HSTRING::from(title),
            WS_POPUP,
            0,
            0,
            w,
            h,
            None,
            None,
            Some(hinstance),
            None,
        )
    } {
        Ok(h) => h,
        Err(err) => {
            warn!(?err, title, "CreateWindowExW(overlay) failed");
            return None;
        }
    };
    // Exclude active overlay window from DXGI/WGC capture.
    if let Err(err) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
        warn!(?err, title, "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed");
    }
    Some(hwnd)
}

fn clickthrough_ex_style() -> WINDOW_EX_STYLE {
    WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW
}

fn panel_ex_style() -> WINDOW_EX_STYLE {
    WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Fast-path unhandled messages BEFORE dereferencing OVERLAY_STATE into `&mut OverlayRuntime`.
    // Win32 APIs like ShowWindow/SetWindowPos/SetForegroundWindow synchronously re-enter this
    // WndProc with WM_WINDOWPOSCHANGING/WM_SHOWWINDOW/WM_ACTIVATE on the same thread; forwarding
    // them directly avoids creating an aliasing `&mut OverlayRuntime` while an outer handler holds it.
    let handled = matches!(
        msg,
        WM_OVERLAY_WAKE
            | WM_TIMER
            | WM_DISPLAYCHANGE
            | WM_MOUSEACTIVATE
            | WM_MOUSEMOVE
            | WM_MOUSELEAVE
            | WM_LBUTTONDOWN
            | WM_KEYDOWN
    );
    if !handled {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    // Never allow a Rust panic to unwind across the Win32 `extern "system"` WndProc boundary
    // (unwinding across FFI aborts the process with `Unknown Hard Error`).
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ptr_opt = OVERLAY_STATE.lock().ok().and_then(|g| *g);
        let Some(raw) = ptr_opt else {
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        };
        let st = unsafe { &mut *(raw as *mut OverlayRuntime) };

        match msg {
            WM_OVERLAY_WAKE => {
                process_overlay_commands(st);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TIMER_TOAST_ANIM => {
                step_toast_animation(st);
                LRESULT(0)
            }
            WM_MOUSEACTIVATE if st.panel_hwnd != Some(hwnd) => {
                // Guarantee non-interactive toast/indicator windows never steal activation or
                // disrupt fullscreen game cursors.
                LRESULT(MA_NOACTIVATE)
            }
            WM_DISPLAYCHANGE => {
                // Fullscreen resolution switch / Alt-Tab (e.g. CS2 1920x1080 <-> 1280x960):
                // refresh cached desktop work area, hide transient quick panel, and ONLY
                // re-anchor overlay HWNDs that are genuinely enabled & visible.
                st.cached_work_area = None;
                if st.panel_visible {
                    hide_quick_panel(st);
                }
                if st.indicator_visible && st.indicator_enabled && st.is_recording {
                    st.indicator_rendered_state = None;
                    refresh_indicator(st);
                }
                if st.toast_visible && st.toast_active {
                    if let Some(toast_hwnd) = st.toast_hwnd {
                        let wa = st.work_area();
                        let (x, y) = toast_position_in_rect(
                            wa,
                            st.corner,
                            st.indicator_enabled && st.is_recording,
                        );
                        unsafe {
                            let _ = SetWindowPos(
                                toast_hwnd,
                                None,
                                x,
                                y,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                    }
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_MOUSEMOVE if st.panel_hwnd == Some(hwnd) => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if !st.mouse_tracked {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    st.mouse_tracked = true;
                }
                let new_hover = hit_test_panel_button(x, y);
                if new_hover != st.hovered_button {
                    st.hovered_button = new_hover;
                    render_quick_panel(st);
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE if st.panel_hwnd == Some(hwnd) => {
                st.mouse_tracked = false;
                if st.hovered_button.is_some() {
                    st.hovered_button = None;
                    render_quick_panel(st);
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN if st.panel_hwnd == Some(hwnd) => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if let Some(btn_idx) = hit_test_panel_button(x, y) {
                    match btn_idx {
                        0 => {
                            let _ = st.action_tx.send(OverlayAction::SaveReplay);
                            hide_quick_panel(st);
                        }
                        1 => {
                            st.is_direct_recording = !st.is_direct_recording;
                            let _ = st.action_tx.send(OverlayAction::ToggleDirectRecording);
                            render_quick_panel(st);
                            refresh_indicator(st);
                        }
                        2 => {
                            st.mic_muted = !st.mic_muted;
                            let _ = st.action_tx.send(OverlayAction::ToggleMicMute);
                            render_quick_panel(st);
                        }
                        3 => {
                            st.is_recording = !st.is_recording;
                            let _ = st.action_tx.send(OverlayAction::ToggleRecording);
                            render_quick_panel(st);
                            refresh_indicator(st);
                        }
                        4 => {
                            let _ = st.action_tx.send(OverlayAction::OpenSettings);
                            hide_quick_panel(st);
                        }
                        5 => {
                            hide_quick_panel(st);
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_KEYDOWN if st.panel_hwnd == Some(hwnd) => {
                if wparam.0 == VK_ESCAPE.0 as usize {
                    hide_quick_panel(st);
                    return LRESULT(0);
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }))
    .unwrap_or_else(|_| LRESULT(0))
}

fn process_overlay_commands(st: &mut OverlayRuntime) {
    let mut cmds = Vec::new();
    while let Ok(c) = st.cmd_rx.try_recv() {
        cmds.push(c);
    }

    for cmd in cmds {
        match cmd {
            OverlayCmd::UpdateSettings {
                toasts_enabled,
                indicator_enabled,
                corner,
            } => {
                st.toasts_enabled = toasts_enabled;
                st.indicator_enabled = indicator_enabled;
                st.corner = corner;
                refresh_indicator(st);
                if !st.toasts_enabled && (st.toast_active || st.toast_visible) {
                    hide_toast(st);
                }
            }
            OverlayCmd::UpdateState {
                is_recording,
                is_direct_recording,
                mic_muted,
            } => {
                let changed = st.is_recording != is_recording
                    || st.is_direct_recording != is_direct_recording
                    || st.mic_muted != mic_muted;
                st.is_recording = is_recording;
                st.is_direct_recording = is_direct_recording;
                st.mic_muted = mic_muted;
                refresh_indicator(st);
                if changed && st.panel_visible {
                    render_quick_panel(st);
                }
            }
            OverlayCmd::ShowToast {
                title,
                subtitle,
                kind,
                force,
            } => {
                if !st.toasts_enabled && !force {
                    continue;
                }
                let need_rebuild = st
                    .toast_rendered_key
                    .as_ref()
                    .is_none_or(|(t, s, k)| *t != title || *s != subtitle || *k != kind);
                let Some(toast_hwnd) = st.toast_hwnd.or_else(|| {
                    let h = create_layered_overlay_window(
                        st.hinstance,
                        "rust-replay toast",
                        clickthrough_ex_style(),
                        TOAST_W,
                        TOAST_H,
                    );
                    st.toast_hwnd = h;
                    h
                }) else {
                    continue;
                };

                st.toast_title = title;
                st.toast_subtitle = subtitle;
                st.toast_kind = kind;
                st.toast_started = Instant::now();
                st.toast_active = true;
                st.toast_visible = true;
                st.toast_last_alpha = None;
                st.toast_hold_timer_set = false;
                if need_rebuild || st.toast_canvas.is_empty() {
                    st.toast_canvas =
                        build_toast_bitmap(&st.toast_title, &st.toast_subtitle, st.toast_kind);
                    st.toast_canvas_version = st.toast_canvas_version.wrapping_add(1);
                    st.toast_surface = None;
                    st.toast_rendered_key = Some((
                        st.toast_title.clone(),
                        st.toast_subtitle.clone(),
                        st.toast_kind,
                    ));
                }

                // Commit initial layered bitmap & position BEFORE ShowWindow so a newly created
                // or re-triggered toast never flashes a stale frame/position.
                step_toast_animation(st);
                let wa = st.work_area();
                let (x, y) = toast_position_in_rect(
                    wa,
                    st.corner,
                    st.indicator_enabled && st.is_recording,
                );
                unsafe {
                    let _ = SetWindowPos(
                        toast_hwnd,
                        None,
                        x,
                        y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    let _ = ShowWindow(toast_hwnd, SW_SHOWNOACTIVATE);
                    let _ = SetTimer(Some(toast_hwnd), TIMER_TOAST_ANIM, TOAST_FADE_TICK_MS, None);
                }
                st.sync_visible_flag();
            }
            OverlayCmd::SetLanguage(lang) => {
                if st.lang != lang {
                    st.lang = lang;
                    // Invalidate cached toast bitmap so subsequent toasts render in the new
                    // language, without blanking an actively animating toast canvas mid-fade.
                    st.toast_rendered_key = None;
                    if !st.toast_active {
                        st.toast_canvas.clear();
                    }
                    if st.panel_visible {
                        render_quick_panel(st);
                    }
                }
            }
            OverlayCmd::ToggleQuickPanel => {
                if st.panel_visible {
                    hide_quick_panel(st);
                } else {
                    show_quick_panel(st);
                }
            }
        }
    }
}

fn step_toast_animation(st: &mut OverlayRuntime) {
    if !st.toast_active {
        return;
    }
    let Some(toast_hwnd) = st.toast_hwnd else {
        hide_toast(st);
        return;
    };
    let elapsed_ms = st.toast_started.elapsed().as_secs_f32() * 1000.0;
    // Short, lightweight fade-in (120 ms) + single-wakeup static hold (2.4 s, 0 redraws)
    // + short fade-out (180 ms) -> ~12 total UpdateLayeredWindow calls per toast.
    let fade_in = 120.0;
    let hold_end = 2520.0;
    let total_end = 2700.0;

    let alpha_f = if elapsed_ms < fade_in {
        (elapsed_ms / fade_in).clamp(0.0, 1.0)
    } else if elapsed_ms < hold_end {
        if !st.toast_hold_timer_set {
            let wait_ms = ((hold_end - elapsed_ms).ceil() as u32).max(TOAST_FADE_TICK_MS);
            unsafe {
                let _ = SetTimer(Some(toast_hwnd), TIMER_TOAST_ANIM, wait_ms, None);
            }
            st.toast_hold_timer_set = true;
        }
        1.0
    } else if elapsed_ms < total_end {
        if st.toast_hold_timer_set {
            unsafe {
                let _ = SetTimer(Some(toast_hwnd), TIMER_TOAST_ANIM, TOAST_FADE_TICK_MS, None);
            }
            st.toast_hold_timer_set = false;
        }
        (1.0 - (elapsed_ms - hold_end) / (total_end - hold_end)).clamp(0.0, 1.0)
    } else {
        hide_toast(st);
        return;
    };

    let const_alpha = (alpha_f * 255.0).round() as u8;
    if st.toast_last_alpha == Some(const_alpha) {
        return;
    }
    st.toast_last_alpha = Some(const_alpha);
    let wa = st.work_area();
    let (x, y) = toast_position_in_rect(wa, st.corner, st.indicator_enabled && st.is_recording);
    let need_surface = st
        .toast_surface
        .as_ref()
        .is_none_or(|surf| surf.canvas_version != st.toast_canvas_version);
    if need_surface {
        st.toast_surface = CachedLayeredSurface::from_bgra_premul(
            &st.toast_canvas,
            TOAST_W,
            TOAST_H,
            st.toast_canvas_version,
        );
    }
    if let Some(ref surf) = st.toast_surface {
        surf.present(toast_hwnd, x, y, const_alpha);
    }
}

fn hide_toast(st: &mut OverlayRuntime) {
    st.toast_active = false;
    st.toast_visible = false;
    st.toast_last_alpha = None;
    st.toast_hold_timer_set = false;
    // Deterministically release cached GDI HDC + HBITMAP as soon as the toast hides.
    st.toast_surface = None;
    if let Some(hwnd) = st.toast_hwnd.take() {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_TOAST_ANIM);
            let _ = ShowWindow(hwnd, SW_HIDE);
            let _ = DestroyWindow(hwnd);
        }
    }
    st.sync_visible_flag();
}

fn refresh_indicator(st: &mut OverlayRuntime) {
    if st.indicator_enabled && st.is_recording {
        let desired = (st.is_direct_recording, st.corner);
        if st.indicator_visible
            && st.indicator_hwnd.is_some()
            && st.indicator_rendered_state == Some(desired)
        {
            return;
        }
        let Some(hwnd) = st.indicator_hwnd.or_else(|| {
            let h = create_layered_overlay_window(
                st.hinstance,
                "rust-replay indicator",
                clickthrough_ex_style(),
                IND_W,
                IND_H,
            );
            st.indicator_hwnd = h;
            h
        }) else {
            return;
        };
        let pixels = build_indicator_bitmap(st.is_direct_recording);
        let wa = st.work_area();
        let (x, y) = indicator_position_in_rect(wa, st.corner);
        commit_layered_surface(hwnd, &pixels, IND_W, IND_H, x, y, 235);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        st.indicator_visible = true;
        st.indicator_rendered_state = Some(desired);
        st.sync_visible_flag();
    } else if st.indicator_visible
        || st.indicator_rendered_state.is_some()
        || st.indicator_hwnd.is_some()
    {
        if let Some(hwnd) = st.indicator_hwnd.take() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
                let _ = DestroyWindow(hwnd);
            }
        }
        st.indicator_visible = false;
        st.indicator_rendered_state = None;
        st.sync_visible_flag();
    }
}

fn show_quick_panel(st: &mut OverlayRuntime) {
    let Some(hwnd) = st.panel_hwnd.or_else(|| {
        let h = create_layered_overlay_window(
            st.hinstance,
            "rust-replay overlay",
            panel_ex_style(),
            PANEL_W,
            PANEL_H,
        );
        st.panel_hwnd = h;
        h
    }) else {
        return;
    };
    st.panel_visible = true;
    st.hovered_button = None;
    render_quick_panel(st);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    st.sync_visible_flag();
}

fn hide_quick_panel(st: &mut OverlayRuntime) {
    st.panel_visible = false;
    st.hovered_button = None;
    st.mouse_tracked = false;
    if let Some(hwnd) = st.panel_hwnd.take() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
            let _ = DestroyWindow(hwnd);
        }
    }
    st.sync_visible_flag();
}

fn render_quick_panel(st: &mut OverlayRuntime) {
    let Some(hwnd) = st.panel_hwnd else {
        return;
    };
    let pixels = build_quick_panel_bitmap(
        st.lang,
        st.is_recording,
        st.is_direct_recording,
        st.mic_muted,
        st.hovered_button,
    );
    let wa = st.work_area();
    let x = wa.left + ((wa.right - wa.left) - PANEL_W) / 2;
    let y = wa.top + 28;
    commit_layered_surface(hwnd, &pixels, PANEL_W, PANEL_H, x, y, 255);
}

fn hit_test_panel_button(x: i32, y: i32) -> Option<usize> {
    for (idx, &(l, t, r, b)) in PANEL_BUTTON_RECTS.iter().enumerate() {
        if x >= l && x <= r && y >= t && y <= b {
            return Some(idx);
        }
    }
    None
}

fn query_work_area() -> RECT {
    let mut rect = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rect as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if ok && rect.right > rect.left && rect.bottom > rect.top {
        rect
    } else {
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        RECT {
            left: 0,
            top: 0,
            right: w.max(1280),
            bottom: h.max(720),
        }
    }
}

fn indicator_position_in_rect(wa: RECT, corner: OverlayCorner) -> (i32, i32) {
    match corner {
        OverlayCorner::TopRight => (wa.right - IND_W - MARGIN, wa.top + MARGIN),
        OverlayCorner::TopLeft => (wa.left + MARGIN, wa.top + MARGIN),
        OverlayCorner::BottomRight => (wa.right - IND_W - MARGIN, wa.bottom - IND_H - MARGIN),
        OverlayCorner::BottomLeft => (wa.left + MARGIN, wa.bottom - IND_H - MARGIN),
    }
}

fn toast_position_in_rect(wa: RECT, corner: OverlayCorner, indicator_visible: bool) -> (i32, i32) {
    let extra_y = if indicator_visible { IND_H + 10 } else { 0 };
    match corner {
        OverlayCorner::TopRight => (wa.right - TOAST_W - MARGIN, wa.top + MARGIN + extra_y),
        OverlayCorner::TopLeft => (wa.left + MARGIN, wa.top + MARGIN + extra_y),
        OverlayCorner::BottomRight => (
            wa.right - TOAST_W - MARGIN,
            wa.bottom - TOAST_H - MARGIN - extra_y,
        ),
        OverlayCorner::BottomLeft => (
            wa.left + MARGIN,
            wa.bottom - TOAST_H - MARGIN - extra_y,
        ),
    }
}

// ── Software Premultiplied ARGB Drawing + Antialiased Segoe UI Text ────────────────────

fn build_toast_bitmap(title: &str, subtitle: &str, kind: ToastKind) -> Vec<u8> {
    let mut buf = vec![0u8; (TOAST_W * TOAST_H * 4) as usize];
    let border = if kind == ToastKind::Error {
        Some([220, 68, 68, 235])
    } else {
        Some([52, 60, 78, 220])
    };
    draw_rounded_rect(
        &mut buf,
        TOAST_W,
        TOAST_H,
        0,
        0,
        TOAST_W,
        TOAST_H,
        12.0,
        [20, 23, 31, 236],
        border,
    );

    let accent = match kind {
        ToastKind::Saved => [34, 197, 94, 255],
        ToastKind::Paused => [245, 158, 11, 255],
        ToastKind::Resumed => [59, 130, 246, 255],
        ToastKind::Info => [96, 165, 250, 255],
        ToastKind::Error => [239, 68, 68, 255],
    };

    // Left accent glow pill + circular icon badge.
    draw_rounded_rect(&mut buf, TOAST_W, TOAST_H, 10, 14, 14, TOAST_H - 14, 2.0, accent, None);
    draw_circle(&mut buf, TOAST_W, TOAST_H, 34.0, 33.0, 11.0, [accent[0], accent[1], accent[2], 42]);
    draw_circle(&mut buf, TOAST_W, TOAST_H, 34.0, 33.0, 5.2, accent);

    draw_text_alpha(
        &mut buf,
        TOAST_W,
        TOAST_H,
        title,
        56,
        12,
        TOAST_W - 14,
        36,
        17,
        700,
        [241, 245, 249, 255],
        false,
    );
    draw_text_alpha(
        &mut buf,
        TOAST_W,
        TOAST_H,
        subtitle,
        56,
        35,
        TOAST_W - 14,
        56,
        14,
        400,
        [156, 168, 188, 255],
        false,
    );
    buf
}

fn build_indicator_bitmap(is_direct_recording: bool) -> Vec<u8> {
    let mut buf = vec![0u8; (IND_W * IND_H * 4) as usize];
    draw_rounded_rect(
        &mut buf,
        IND_W,
        IND_H,
        0,
        0,
        IND_W,
        IND_H,
        14.0,
        [18, 21, 28, 195],
        Some([55, 64, 82, 180]),
    );
    // Vivid crimson dot during direct disk recording, emerald green during RAM replay buffer.
    let (halo, dot) = if is_direct_recording {
        ([239, 68, 68, 75], [239, 68, 68, 255])
    } else {
        ([34, 197, 94, 65], [34, 197, 94, 255])
    };
    draw_circle(&mut buf, IND_W, IND_H, 16.0, 14.0, 7.5, halo);
    draw_circle(&mut buf, IND_W, IND_H, 16.0, 14.0, 4.3, dot);
    draw_text_alpha(
        &mut buf,
        IND_W,
        IND_H,
        if is_direct_recording { "LIVE" } else { "REC" },
        28,
        4,
        IND_W - 8,
        IND_H - 4,
        14,
        700,
        [236, 242, 248, 245],
        false,
    );
    buf
}

fn build_quick_panel_bitmap(
    lang: Language,
    is_recording: bool,
    is_direct_recording: bool,
    mic_muted: bool,
    hovered: Option<usize>,
) -> Vec<u8> {
    let mut buf = vec![0u8; (PANEL_W * PANEL_H * 4) as usize];
    draw_rounded_rect(
        &mut buf,
        PANEL_W,
        PANEL_H,
        0,
        0,
        PANEL_W,
        PANEL_H,
        14.0,
        [18, 20, 28, 240],
        Some([60, 70, 92, 225]),
    );

    let t = tr(lang);
    let labels = [
        t.overlay_save,
        if is_direct_recording {
            t.overlay_stop_rec
        } else {
            t.overlay_rec
        },
        if mic_muted {
            t.overlay_mic_off
        } else {
            t.overlay_mic_on
        },
        if is_recording {
            t.overlay_pause
        } else {
            t.overlay_resume
        },
        t.overlay_settings,
        t.overlay_close,
    ];

    for (idx, &(l, t, r, b)) in PANEL_BUTTON_RECTS.iter().enumerate() {
        let is_hov = hovered == Some(idx);
        let fill = match idx {
            0 => {
                if is_hov {
                    [239, 68, 68, 255]
                } else {
                    [210, 38, 48, 245]
                }
            }
            1 => {
                if is_direct_recording {
                    if is_hov { [234, 88, 12, 255] } else { [194, 65, 12, 240] }
                } else if is_hov {
                    [56, 65, 84, 245]
                } else {
                    [36, 42, 56, 230]
                }
            }
            2 => {
                if mic_muted {
                    if is_hov { [62, 68, 84, 245] } else { [42, 47, 60, 230] }
                } else if is_hov {
                    [30, 142, 82, 245]
                } else {
                    [24, 114, 66, 230]
                }
            }
            _ => {
                if is_hov {
                    [56, 65, 84, 245]
                } else {
                    [36, 42, 56, 230]
                }
            }
        };

        draw_rounded_rect(&mut buf, PANEL_W, PANEL_H, l, t, r, b, 8.0, fill, None);
        draw_text_alpha(
            &mut buf,
            PANEL_W,
            PANEL_H,
            labels[idx],
            l,
            t,
            r,
            b,
            14,
            if idx == 0 { 700 } else { 600 },
            [244, 247, 252, 255],
            true,
        );
    }

    buf
}

#[allow(clippy::too_many_arguments)]
fn draw_rounded_rect(
    buf: &mut [u8],
    cw: i32,
    ch: i32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    radius: f32,
    fill: [u8; 4],
    border: Option<[u8; 4]>,
) {
    let cx = (x0 + x1) as f32 * 0.5;
    let cy = (y0 + y1) as f32 * 0.5;
    let hw = (x1 - x0) as f32 * 0.5 - radius;
    let hh = (y1 - y0) as f32 * 0.5 - radius;

    for y in y0.max(0)..y1.min(ch) {
        for x in x0.max(0)..x1.min(cw) {
            let px = (x as f32 + 0.5 - cx).abs() - hw;
            let py = (y as f32 + 0.5 - cy).abs() - hh;
            let dist =
                (px.max(0.0).powi(2) + py.max(0.0).powi(2)).sqrt() + px.max(py).min(0.0) - radius;

            let coverage = (0.5 - dist).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }

            let mut color = fill;
            if let Some(bcol) = border {
                if dist > -1.35 {
                    let bt = ((dist + 1.35) / 1.35).clamp(0.0, 1.0);
                    for i in 0..4 {
                        color[i] =
                            (fill[i] as f32 * (1.0 - bt) + bcol[i] as f32 * bt).round() as u8;
                    }
                }
            }

            let a = (color[3] as f32 * coverage).round() as u8;
            blend_premul_pixel(buf, cw, x, y, [color[0], color[1], color[2], a]);
        }
    }
}

fn draw_circle(
    buf: &mut [u8],
    cw: i32,
    ch: i32,
    cx: f32,
    cy: f32,
    r: f32,
    color: [u8; 4],
) {
    let min_x = ((cx - r - 1.0).floor() as i32).max(0);
    let max_x = ((cx + r + 1.0).ceil() as i32).min(cw);
    let min_y = ((cy - r - 1.0).floor() as i32).max(0);
    let max_y = ((cy + r + 1.0).ceil() as i32).min(ch);

    for y in min_y..max_y {
        for x in min_x..max_x {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt() - r;
            let coverage = (0.5 - dist).clamp(0.0, 1.0);
            if coverage > 0.0 {
                let a = (color[3] as f32 * coverage).round() as u8;
                blend_premul_pixel(buf, cw, x, y, [color[0], color[1], color[2], a]);
            }
        }
    }
}

/// Renders crisp antialiased Segoe UI text onto a temporary black mask DIB and alpha-composites
/// it into the premultiplied BGRA surface (works cleanly with Cyrillic and UpdateLayeredWindow).
#[allow(clippy::too_many_arguments)]
fn draw_text_alpha(
    buf: &mut [u8],
    cw: i32,
    ch: i32,
    text: &str,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    font_px: i32,
    weight: i32,
    color: [u8; 4],
    centered: bool,
) {
    let tw = (right - left).max(1);
    let th = (bottom - top).max(1);

    unsafe {
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: tw,
                biHeight: -th, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
        else {
            let _ = DeleteDC(hdc);
            return;
        };

        let old_bmp = SelectObject(hdc, hbmp.into());
        let font_name = HSTRING::from("Segoe UI");
        let hfont: HFONT = CreateFontW(
            -font_px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            &font_name,
        );
        if hfont.is_invalid() {
            SelectObject(hdc, old_bmp);
            let _ = DeleteObject(hbmp.into());
            let _ = DeleteDC(hdc);
            return;
        }
        let old_font = SelectObject(hdc, hfont.into());

        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(0x00FF_FFFF));

        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: tw,
            bottom: th,
        };
        let align = if centered { DT_CENTER } else { DT_LEFT };
        let _ = DrawTextW(
            hdc,
            &mut wide,
            &mut rc,
            align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        let _ = GdiFlush();

        if !bits_ptr.is_null() {
            let mask = std::slice::from_raw_parts(bits_ptr as *const u8, (tw * th * 4) as usize);
            for y in 0..th {
                let dy = top + y;
                if dy < 0 || dy >= ch {
                    continue;
                }
                for x in 0..tw {
                    let dx = left + x;
                    if dx < 0 || dx >= cw {
                        continue;
                    }
                    let mi = ((y * tw + x) * 4) as usize;
                    let cov = ((mask[mi] as u32 + mask[mi + 1] as u32 + mask[mi + 2] as u32) / 3) as u8;
                    if cov > 0 {
                        let a = ((color[3] as u32 * cov as u32) / 255) as u8;
                        blend_premul_pixel(buf, cw, dx, dy, [color[0], color[1], color[2], a]);
                    }
                }
            }
        }

        SelectObject(hdc, old_font);
        SelectObject(hdc, old_bmp);
        let _ = DeleteObject(hfont.into());
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(hdc);
    }
}

#[inline]
fn blend_premul_pixel(buf: &mut [u8], stride_w: i32, x: i32, y: i32, rgba: [u8; 4]) {
    let idx = ((y * stride_w + x) * 4) as usize;
    let sa = rgba[3] as f32 / 255.0;
    let inv_sa = 1.0 - sa;

    // Buffer stores premultiplied BGRA (required by UpdateLayeredWindow with AC_SRC_ALPHA).
    let sr = rgba[0] as f32 * sa;
    let sg = rgba[1] as f32 * sa;
    let sb = rgba[2] as f32 * sa;

    let db = buf[idx] as f32;
    let dg = buf[idx + 1] as f32;
    let dr = buf[idx + 2] as f32;
    let da = buf[idx + 3] as f32;

    buf[idx] = (sb + db * inv_sa).round().clamp(0.0, 255.0) as u8;
    buf[idx + 1] = (sg + dg * inv_sa).round().clamp(0.0, 255.0) as u8;
    buf[idx + 2] = (sr + dr * inv_sa).round().clamp(0.0, 255.0) as u8;
    buf[idx + 3] = (sa * 255.0 + da * inv_sa).round().clamp(0.0, 255.0) as u8;
}

fn commit_layered_surface(
    hwnd: HWND,
    bgra_premul: &[u8],
    width: i32,
    height: i32,
    screen_x: i32,
    screen_y: i32,
    const_alpha: u8,
) {
    if width <= 0 || height <= 0 {
        return;
    }
    let Some(expected_len) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return;
    };
    if bgra_premul.len() < expected_len {
        return;
    }

    unsafe {
        let mem_dc: HDC = CreateCompatibleDC(None);
        if mem_dc.is_invalid() {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
        else {
            let _ = DeleteDC(mem_dc);
            return;
        };

        if !bits_ptr.is_null() {
            std::ptr::copy_nonoverlapping(
                bgra_premul.as_ptr(),
                bits_ptr as *mut u8,
                expected_len,
            );
        }

        let old_bmp = SelectObject(mem_dc, hbmp.into());
        let dst_pt = POINT {
            x: screen_x,
            y: screen_y,
        };
        let src_pt = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: width,
            cy: height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: const_alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            Some(&dst_pt),
            Some(&size),
            Some(mem_dc),
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(mem_dc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_layered_surface_ignores_empty_or_short_canvas_safely() {
        // Must return early before touching GDI/DIB pointers when canvas is empty or undersized.
        commit_layered_surface(HWND::default(), &[], TOAST_W, TOAST_H, 0, 0, 255);
        commit_layered_surface(HWND::default(), &[0u8; 16], TOAST_W, TOAST_H, 0, 0, 255);
        commit_layered_surface(HWND::default(), &[0u8; 16], 0, TOAST_H, 0, 0, 255);
        commit_layered_surface(HWND::default(), &[0u8; 16], -10, 10, 0, 0, 255);
    }
}
