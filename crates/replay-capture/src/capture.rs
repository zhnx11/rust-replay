use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use replay_core::{CaptureBackendChoice, CaptureSource};
use tracing::{debug, info, warn};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, E_FAIL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_MORE_DATA,
    DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    IDXGIAdapter, IDXGIDevice, IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication,
    IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetMonitorInfoW, GetObjectW, HBITMAP, HGDIOBJ,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, EnumWindows, GWL_EXSTYLE, GetCursorInfo, GetCursorPos,
    GetIconInfo, GetSystemMetrics, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, HCURSOR, ICONINFO, IsIconic, IsWindow, IsWindowVisible, SM_CXSCREEN,
    SM_CYSCREEN, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, IInspectable, Interface, PWSTR};

/// Standard backoff between DXGI Desktop Duplication retries during isolated mode switches.
const REINIT_BACKOFF: Duration = Duration::from_millis(65);
/// Longer backoff when `DXGI_ERROR_DEVICE_REMOVED` / `DEVICE_RESET` / `DEVICE_HUNG` is reported.
const DEVICE_LOST_REINIT_BACKOFF: Duration = Duration::from_millis(300);
/// Sliding window duration used to detect sustained `DXGI_ERROR_ACCESS_LOST` storms.
const ACCESS_LOST_STORM_WINDOW: Duration = Duration::from_secs(5);
/// Unified storm threshold for all GPUs (AMD, NVIDIA, Intel): normal exclusive-fullscreen
/// launches & Alt-Tabs (3-5 rapid `ACCESS_LOST` events) stay on DXGI without jumping into WGC.
const ACCESS_LOST_STORM_THRESHOLD: usize = 8;
/// Minimum sustained storm duration before considering automatic WGC fallback.
const STORM_WGC_MIN_DURATION: Duration = Duration::from_secs(4);
/// Quiet settle period after the latest `ACCESS_LOST` before trying `WgcCapturer::new`.
const STORM_WGC_SETTLE_DELAY: Duration = Duration::from_millis(1000);
/// Maximum age of the latest `ACCESS_LOST` for WGC fallback: if no error occurred for longer
/// than this window, DXGI has already recovered and must NOT jump into WGC on the desktop.
const STORM_WGC_MAX_ERROR_AGE: Duration = Duration::from_millis(2500);
/// Consecutive clean DXGI frames (NewFrame / WAIT_TIMEOUT) without `ACCESS_LOST` that immediately
/// exit storm state (~200 ms at 60 FPS).
const STORM_EXIT_CLEAN_FRAMES: u32 = 12;
/// Quiet period without `ACCESS_LOST` that exits storm state (1.5 s).
const STORM_EXIT_QUIET_DURATION: Duration = Duration::from_millis(1500);
/// Cooldown before retrying an automatic DXGI -> WGC fallback if WGC creation failed once.
const WGC_FALLBACK_RETRY_COOLDOWN: Duration = Duration::from_secs(20);
/// Watchdog threshold for WGC stall detection: if no new WGC frame arrives for >= 5 s,
/// attempt to recreate the WGC session or return to DXGI.
const WGC_STALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Minimum cooldown between WGC stall recovery attempts (prevents loops and log spam).
const WGC_STALL_RECOVERY_COOLDOWN: Duration = Duration::from_secs(15);
/// Reconnect polling interval for WGC Window Capture when the target window is minimized or closed.
const WINDOW_RECONNECT_INTERVAL: Duration = Duration::from_millis(1000);

/// Number of frame buffers in the WGC `Direct3D11CaptureFramePool`.
/// 3 buffers + asynchronous `FrameArrived` draining ensures DWM never throttles delivery
/// even when the captured game runs at 800+ FPS.
const WGC_FRAME_POOL_BUFFERS: i32 = 3;

/// Metadata for a visible top-level application window suitable for WGC Window Capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub exe_name: String,
    pub title: String,
}

impl WindowInfo {
    pub fn display_label(&self) -> String {
        if self.exe_name.is_empty() {
            self.title.clone()
        } else {
            format!("{} — {}", self.exe_name, self.title)
        }
    }

    pub fn exe_stem(&self) -> String {
        Path::new(&self.exe_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Game")
            .to_string()
    }

    fn match_score(&self, query: &str) -> Option<u8> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        let q_lower = q.to_lowercase();
        let label_lower = self.display_label().to_lowercase();
        let exe_lower = self.exe_name.to_lowercase();
        let title_lower = self.title.to_lowercase();

        if label_lower == q_lower {
            return Some(4);
        }
        if !exe_lower.is_empty() && exe_lower == q_lower {
            return Some(3);
        }
        if let Some((q_exe, q_title)) = q_lower.split_once(" — ") {
            let q_exe = q_exe.trim();
            let q_title = q_title.trim();
            if !exe_lower.is_empty() && exe_lower == q_exe {
                if !q_title.is_empty() && title_lower.contains(q_title) {
                    return Some(4);
                }
                return Some(3);
            }
            if !q_title.is_empty() && title_lower == q_title {
                return Some(2);
            }
        }
        if title_lower == q_lower {
            return Some(2);
        }
        if title_lower.contains(&q_lower) || (!exe_lower.is_empty() && exe_lower.contains(&q_lower))
        {
            return Some(1);
        }
        None
    }
}

/// Enumerates visible top-level application windows via `EnumWindows` + `IsWindowVisible` +
/// `GetWindowTextW` + `QueryFullProcessImageNameW`, excluding hidden/system/tool windows and
/// `rust-replay` itself.
pub fn enumerate_windows() -> Vec<WindowInfo> {
    let mut windows_list: Vec<WindowInfo> = Vec::new();
    let ptr = &mut windows_list as *mut Vec<WindowInfo> as isize;
    unsafe {
        let _ = EnumWindows(Some(enum_windows_proc), LPARAM(ptr));
    }
    windows_list.sort_by(|a, b| {
        a.exe_name
            .to_ascii_lowercase()
            .cmp(&b.exe_name.to_ascii_lowercase())
            .then_with(|| a.title.to_ascii_lowercase().cmp(&b.title.to_ascii_lowercase()))
    });
    windows_list
}

/// Extracts the executable filename (e.g. `"cs2.exe"`) from a saved Window Capture query
/// such as `"cs2.exe — Counter-Strike 2"` or `"cs2.exe"`.
pub fn extract_exe_from_window_query(query: &str) -> Option<&str> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    if let Some((left, _)) = q.split_once(" — ") {
        let left = left.trim();
        if left.to_ascii_lowercase().ends_with(".exe") {
            return Some(left);
        }
    }
    if q.to_ascii_lowercase().ends_with(".exe") {
        return Some(q);
    }
    None
}

/// Resolves the live `(pid, exe_name)` directly from a `CaptureSource::Window` query via
/// `find_matching_window` + `GetWindowThreadProcessId(hwnd)`, without waiting for any video frame.
pub fn resolve_window_target_pid(query: &str) -> Option<(u32, String)> {
    let win = find_matching_window(query)?;
    let hwnd = HWND(win.hwnd as *mut _);
    let mut live_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut live_pid));
    }
    let pid = if live_pid != 0 { live_pid } else { win.pid };
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    let exe_name = if !win.exe_name.is_empty() {
        win.exe_name
    } else {
        query_process_exe_name(pid).unwrap_or_default()
    };
    Some((pid, exe_name))
}

/// Finds the best-matching currently open window for `query` (e.g. `"cs2.exe — Counter-Strike 2"`
/// or `"cs2.exe"`), preferring exact label matches and non-minimized windows.
pub fn find_matching_window(query: &str) -> Option<WindowInfo> {
    if query.trim().is_empty() {
        return None;
    }
    let all = enumerate_windows();
    all.into_iter()
        .filter_map(|w| {
            let score = w.match_score(query)?;
            let not_minimized = !unsafe { IsIconic(HWND(w.hwnd as *mut _)) }.as_bool();
            Some(((score, not_minimized), w))
        })
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, w)| w)
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if lparam.0 == 0 {
        return BOOL(0);
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // CRITICAL: Check PID *before* calling GetWindowTextLengthW/GetWindowTextW!
        // Calling GetWindowText* on a window belonging to our own process sends a synchronous
        // WM_GETTEXT message to the UI thread, which deadlocks if the UI thread is busy.
        let mut pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 || pid == std::process::id() {
            return BOOL(1);
        }

        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }

        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }

        let title_len = unsafe { GetWindowTextLengthW(hwnd) };
        if title_len <= 0 {
            return BOOL(1);
        }

        let mut title_buf = vec![0u16; (title_len as usize).saturating_add(1)];
        let copied = unsafe { GetWindowTextW(hwnd, &mut title_buf) };
        if copied <= 0 {
            return BOOL(1);
        }
        let copied_len = (copied as usize).min(title_buf.len());
        let raw_title = String::from_utf16_lossy(&title_buf[..copied_len]);
        let title = sanitize_window_title(&raw_title);
        if title.is_empty() {
            return BOOL(1);
        }

        let exe_name = query_process_exe_name(pid).unwrap_or_default();
        if is_excluded_system_window(&exe_name, &title) {
            return BOOL(1);
        }

        let list = unsafe { &mut *(lparam.0 as *mut Vec<WindowInfo>) };
        list.push(WindowInfo {
            hwnd: hwnd.0 as isize,
            pid,
            exe_name,
            title,
        });
        BOOL(1)
    }))
    .unwrap_or(BOOL(1))
}

fn query_process_exe_name(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut wide_buf = vec![0u16; 1024];
    let mut size = wide_buf.len() as u32;
    let ok = unsafe {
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
    if !ok || size == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&wide_buf[..size as usize]);
    Path::new(&full)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
}

fn sanitize_window_title(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        let cp = ch as u32;
        // Filter non-BMP emoji, variation selectors, ZWJ, and misc dingbats/symbols that render
        // as missing-glyph squares (`□□`) in lightweight UI fonts.
        let is_unrenderable_symbol = cp > 0xFFFF
            || (0xFE00..=0xFE0F).contains(&cp)
            || cp == 0x200D
            || cp == 0x200B
            || (0x2600..=0x27BF).contains(&cp)
            || ch.is_control();
        if is_unrenderable_symbol {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn is_excluded_system_window(exe_name: &str, title: &str) -> bool {
    let exe_l = exe_name.to_ascii_lowercase();
    let title_l = title.to_ascii_lowercase();
    matches!(
        exe_l.as_str(),
        "rust-replay.exe"
            | "textinputhost.exe"
            | "shellexperiencehost.exe"
            | "searchhost.exe"
            | "startmenuexperiencehost.exe"
            | "lockapp.exe"
            | "applicationframehost.exe"
            | "systemsettings.exe"
            | "dwm.exe"
    ) || matches!(
        title_l.as_str(),
        "program manager" | "windows input experience" | "settings" | "microsoft text input application"
    )
}

/// Hardware mouse cursor overlay extracted from DXGI Desktop Duplication (`PointerPosition` +
/// `GetFramePointerShape`) and uploaded to a tiny VRAM `BGRA8` texture for zero-readback GPU
/// compositing in `GpuConverter`.
#[derive(Clone, Copy)]
pub struct CursorOverlay<'a> {
    pub texture: &'a ID3D11Texture2D,
    /// Top-left cursor X coordinate in source desktop pixels (already hotspot-adjusted by DXGI).
    pub x: i32,
    /// Top-left cursor Y coordinate in source desktop pixels (already hotspot-adjusted by DXGI).
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub src_width: u32,
    pub src_height: u32,
}

/// Outcome of a single capture attempt.
pub enum CaptureOutcome<'a> {
    /// A fresh desktop/game frame (or DXGI cursor update) was copied into the GPU-resident VRAM texture.
    NewFrame {
        texture: &'a ID3D11Texture2D,
        cursor: Option<CursorOverlay<'a>>,
        cursor_only_skipped: u32,
    },
    /// No new visual image arrived since the last tick (sample-and-hold).
    /// Contains the last valid GPU-resident VRAM texture if at least one frame has been captured.
    Timeout {
        cached: Option<&'a ID3D11Texture2D>,
    },
    /// DXGI returned only mouse cursor update(s) (`LastPresentTime == 0`) with no new rendered
    /// desktop/game frame; texture was NOT overwritten.
    CursorOnly {
        cached: Option<&'a ID3D11Texture2D>,
        cursor_only_skipped: u32,
    },
    /// Duplication was lost (DXGI fallback mode switch / Alt-Tab / UAC) and is reinitializing.
    /// Caller must NOT reset encoder or RingBuffer.
    Reinitializing,
}

enum CaptureBackend {
    Wgc(WgcCapturer),
    WgcWindow(WgcWindowCapturer),
    Dxgi(DxgiCapturer),
}

/// Zero-copy screen / window capturer.
/// - `CaptureSource::Monitor`: defaults to **DXGI Desktop Duplication** (Exclusive Fullscreen / 4:3),
///   with **Windows.Graphics.Capture (WGC)** selectable in Pro settings and automatic fallback.
/// - `CaptureSource::Window`: uses **Windows.Graphics.Capture** (`CreateForWindow`) with automatic
///   reconnect on minimize/close/reopen and PID tracking for Process Loopback audio.
pub struct DesktopCapturer {
    backend: CaptureBackend,
    preferred_backend: CaptureBackendChoice,
    capture_cursor: bool,
    last_wgc_fallback_attempt: Option<Instant>,
}

impl DesktopCapturer {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        source: &CaptureSource,
        preferred: CaptureBackendChoice,
        capture_cursor: bool,
    ) -> Result<Self> {
        if let CaptureSource::Window { title_or_exe } = source {
            let win_cap =
                WgcWindowCapturer::new(device, context, title_or_exe.clone(), capture_cursor)?;
            return Ok(Self {
                backend: CaptureBackend::WgcWindow(win_cap),
                preferred_backend: preferred,
                capture_cursor,
                last_wgc_fallback_attempt: None,
            });
        }

        match preferred {
            CaptureBackendChoice::Dxgi => {
                // Retry briefly on startup (e.g. Windows logon autostart while DWM/desktop is
                // still initializing) so transient E_ACCESSDENIED never silently traps the user
                // on WGC (which cannot capture exclusive Fullscreen CS2 4:3).
                let mut last_err: Option<anyhow::Error> = None;
                for attempt in 0..3u32 {
                    match DxgiCapturer::new(device.clone(), context.clone(), capture_cursor) {
                        Ok(dxgi) => {
                            return Ok(Self {
                                backend: CaptureBackend::Dxgi(dxgi),
                                preferred_backend: preferred,
                                capture_cursor,
                                last_wgc_fallback_attempt: None,
                            });
                        }
                        Err(err) => {
                            last_err = Some(err);
                            if attempt < 2 {
                                std::thread::sleep(Duration::from_millis(200));
                            }
                        }
                    }
                }
                let Some(err) = last_err else {
                    bail!("DXGI Desktop Duplication initialization failed without error details");
                };
                if err
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<windows::core::Error>())
                    .is_some_and(|we| is_access_lost_error(we.code()))
                {
                    warn!(
                        error = %err,
                        "DXGI Desktop Duplication temporarily blocked (Windows logon / UAC / Lock screen); keeping DXGI active in deferred auto-reinit mode"
                    );
                    let dxgi = DxgiCapturer::new_deferred(device, context, capture_cursor)?;
                    return Ok(Self {
                        backend: CaptureBackend::Dxgi(dxgi),
                        preferred_backend: preferred,
                        capture_cursor,
                        last_wgc_fallback_attempt: None,
                    });
                }
                warn!(
                    error = %err,
                    "DXGI Desktop Duplication unsupported on this adapter; falling back to Windows.Graphics.Capture"
                );
                let wgc = WgcCapturer::new(device, context, capture_cursor)?;
                Ok(Self {
                    backend: CaptureBackend::Wgc(wgc),
                    preferred_backend: preferred,
                    capture_cursor,
                    last_wgc_fallback_attempt: None,
                })
            }
            CaptureBackendChoice::Wgc => {
                match WgcCapturer::new(device.clone(), context.clone(), capture_cursor) {
                    Ok(wgc) => Ok(Self {
                        backend: CaptureBackend::Wgc(wgc),
                        preferred_backend: preferred,
                        capture_cursor,
                        last_wgc_fallback_attempt: None,
                    }),
                    Err(err) => {
                        warn!(
                            error = %err,
                            "Windows.Graphics.Capture unavailable; falling back to DXGI Desktop Duplication"
                        );
                        let dxgi = DxgiCapturer::new(device, context, capture_cursor)?;
                        Ok(Self {
                            backend: CaptureBackend::Dxgi(dxgi),
                            preferred_backend: preferred,
                            capture_cursor,
                            last_wgc_fallback_attempt: None,
                        })
                    }
                }
            }
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self.backend {
            CaptureBackend::Wgc(_) => "WGC",
            CaptureBackend::WgcWindow(_) => "WGC-Window",
            CaptureBackend::Dxgi(_) => "DXGI",
        }
    }

    pub fn width(&self) -> u32 {
        match &self.backend {
            CaptureBackend::Wgc(w) => w.width,
            CaptureBackend::WgcWindow(w) => w.width,
            CaptureBackend::Dxgi(d) => d.width,
        }
    }

    pub fn height(&self) -> u32 {
        match &self.backend {
            CaptureBackend::Wgc(w) => w.height,
            CaptureBackend::WgcWindow(w) => w.height,
            CaptureBackend::Dxgi(d) => d.height,
        }
    }

    pub fn format_id(&self) -> i32 {
        match &self.backend {
            CaptureBackend::Wgc(w) => w.format.0,
            CaptureBackend::WgcWindow(w) => w.format.0,
            CaptureBackend::Dxgi(d) => d.format.0,
        }
    }

    /// Returns the PID of the target window in `CaptureSource::Window` mode (stays alive even when
    /// minimized / Alt-Tabbed so WASAPI Process Loopback keeps recording game audio cleanly).
    pub fn target_window_pid(&mut self) -> Option<u32> {
        match &mut self.backend {
            CaptureBackend::WgcWindow(w) => w.target_pid(),
            _ => None,
        }
    }

    /// Returns the executable stem (e.g. `"cs2"`) of the captured window if in Window mode.
    pub fn target_window_exe_stem(&self) -> Option<String> {
        match &self.backend {
            CaptureBackend::WgcWindow(w) => w.target_exe_stem(),
            _ => None,
        }
    }

    /// Returns the executable filename (e.g. `"cs2.exe"`) of the target window if in Window mode.
    pub fn target_window_exe_name(&self) -> Option<String> {
        match &self.backend {
            CaptureBackend::WgcWindow(w) => w.target_exe_name(),
            _ => None,
        }
    }

    /// Returns `true` in Window Capture mode when the selected application window is closed or
    /// minimized and the capturer is quietly waiting for it to reopen.
    pub fn is_window_waiting(&self) -> bool {
        match &self.backend {
            CaptureBackend::WgcWindow(w) => w.active.is_none(),
            _ => false,
        }
    }

    pub fn take_access_lost_events(&mut self) -> u64 {
        match &mut self.backend {
            CaptureBackend::Wgc(_) | CaptureBackend::WgcWindow(_) => 0,
            CaptureBackend::Dxgi(d) => d.take_access_lost_events(),
        }
    }

    /// Returns `(capture_cursor_enabled, cursor_drawn_frames_since_last_call, has_pointer_shape, cursor_src)`
    /// for periodic `Pipeline telemetry` diagnostics (`cursor_src` is `"dxgi"`, `"win32"`, `"wgc"`, or `"none"`).
    pub fn take_cursor_diagnostics(&mut self) -> (bool, u64, bool, &'static str) {
        match &mut self.backend {
            CaptureBackend::Dxgi(d) => {
                let drawn = d.pointer.take_drawn_frames();
                (
                    d.pointer.capture_cursor,
                    drawn,
                    d.pointer.has_shape(),
                    d.pointer.active_source_label(),
                )
            }
            CaptureBackend::Wgc(w) => (
                w.capture_cursor,
                0,
                w.capture_cursor,
                if w.capture_cursor { "wgc" } else { "none" },
            ),
            CaptureBackend::WgcWindow(w) => (
                w.capture_cursor,
                0,
                w.capture_cursor,
                if w.capture_cursor { "wgc" } else { "none" },
            ),
        }
    }

    pub fn acquire_frame(&mut self, timeout_ms: u32) -> Result<CaptureOutcome<'_>> {
        // Automatic safe DXGI -> WGC failover when DXGI hits repeated `DXGI_ERROR_ACCESS_LOST` /
        // `E_FAIL` / `DEVICE_RESET` events during fullscreen mode switches (e.g. CS2 4:3 Alt-Tab
        // on NVIDIA) or repeated `DuplicateOutput` failures.
        // Switching in-place preserves HardwareEncoder and RingBuffer with zero audio/video reset!
        let fallback_trigger = match &self.backend {
            CaptureBackend::Dxgi(d) => {
                if self
                    .last_wgc_fallback_attempt
                    .is_none_or(|t| t.elapsed() >= WGC_FALLBACK_RETRY_COOLDOWN)
                {
                    d.wgc_fallback_trigger()
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((reason, hr_code)) = fallback_trigger {
            self.last_wgc_fallback_attempt = Some(Instant::now());
            if let CaptureBackend::Dxgi(ref mut dxgi) = self.backend {
                let device = dxgi.device.clone();
                let context = dxgi.context.clone();
                let events = dxgi.recent_access_lost.len();
                let reinit_fails = dxgi.consecutive_reinit_failures;
                let prev_w = dxgi.width;
                let prev_h = dxgi.height;
                let prev_fmt = dxgi.format.0;
                warn!(
                    backend_from = "DXGI",
                    backend_to = "WGC",
                    reason,
                    hresult = format_args!("0x{hr_code:08X}"),
                    events_in_5s = events,
                    reinit_failures = reinit_fails,
                    prev_res = format_args!("{prev_w}x{prev_h}"),
                    prev_format = prev_fmt,
                    "Falling back from DXGI to WGC: reason={reason}, hresult=0x{hr_code:08X}"
                );
                // Release DXGI duplication and flush pending GPU work WITHOUT calling ClearState()
                // on the shared D3D11 context (concurrent hardware encoder & VideoProcessor share it).
                dxgi.duplication = None;
                unsafe {
                    dxgi.context.Flush();
                }
                if let Err(removed_err) = unsafe { device.GetDeviceRemovedReason() } {
                    warn!(
                        hresult = format_args!("0x{:08X}", removed_err.code().0 as u32),
                        error = %removed_err,
                        "WGC fallback aborted: D3D11 device reported DEVICE_REMOVED/RESET"
                    );
                } else {
                    let capture_cursor = self.capture_cursor;
                    let wgc_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        WgcCapturer::new(device, context, capture_cursor)
                    }));
                    match wgc_res {
                        Ok(Ok(wgc)) => {
                            info!(
                                backend_from = "DXGI",
                                backend_to = "WGC",
                                reason,
                                hresult = format_args!("0x{hr_code:08X}"),
                                prev_res = format_args!("{prev_w}x{prev_h}"),
                                wgc_res = format_args!("{}x{}", wgc.width, wgc.height),
                                "WGC fallback succeeded: switched capture backend from DXGI to WGC (preserving encoder & RingBuffer)"
                            );
                            self.backend = CaptureBackend::Wgc(wgc);
                        }
                        Ok(Err(err)) => {
                            warn!(
                                reason,
                                hresult = format_args!("0x{hr_code:08X}"),
                                error = %format!("{err:#}"),
                                "WGC fallback failed cleanly; staying on DXGI with backoff"
                            );
                        }
                        Err(_) => {
                            warn!(
                                reason,
                                "WGC fallback panicked inside WinRT initialization; caught safely, staying on DXGI"
                            );
                        }
                    }
                }
            }
        }

        // WGC stall watchdog (all GPUs): if WGC delivers 0 new frames for >= 5 s while the screen
        // actually has activity (no initial frame yet, cursor moved, display resolution changed,
        // or a single automatic return attempt from fallback-WGC back to preferred DXGI), recover
        // safely without churning on a completely static desktop.
        let wgc_stall_secs = match &mut self.backend {
            CaptureBackend::Wgc(w) => {
                w.stall_recovery_due_secs(self.preferred_backend == CaptureBackendChoice::Dxgi)
            }
            _ => None,
        };
        if let Some(stall_secs) = wgc_stall_secs {
            let mut switched_to_dxgi: Option<DxgiCapturer> = None;
            if let CaptureBackend::Wgc(ref mut wgc) = self.backend {
                let attempt_num = wgc.mark_stall_recovery_attempt();
                let prefer_return_to_dxgi =
                    self.preferred_backend == CaptureBackendChoice::Dxgi;
                if prefer_return_to_dxgi {
                    let device = wgc.device.clone();
                    let context = wgc.context.clone();
                    let capture_cursor = self.capture_cursor;
                    if attempt_num == 1 {
                        info!(
                            backend = "WGC",
                            stall_secs = format_args!("{:.1}", stall_secs),
                            "WGC stall watchdog (>5s without new frames); attempting safe return to DXGI"
                        );
                    } else {
                        debug!(
                            backend = "WGC",
                            attempt = attempt_num,
                            stall_secs = format_args!("{:.1}", stall_secs),
                            "WGC stall watchdog retry; attempting safe return to DXGI"
                        );
                    }
                    // Close WGC and flush pending GPU work WITHOUT calling ClearState().
                    wgc.close();
                    unsafe {
                        wgc.context.Flush();
                    }
                    match DxgiCapturer::new(device, context, capture_cursor) {
                        Ok(dxgi) => {
                            info!(
                                backend_from = "WGC",
                                backend_to = "DXGI",
                                stall_secs = format_args!("{:.1}", stall_secs),
                                dxgi_res = format_args!("{}x{}", dxgi.width, dxgi.height),
                                "WGC stall watchdog: returned cleanly from WGC to DXGI (preserving encoder & RingBuffer)"
                            );
                            switched_to_dxgi = Some(dxgi);
                        }
                        Err(dxgi_err) => {
                            if attempt_num == 1 {
                                warn!(
                                    error = %dxgi_err,
                                    "WGC stall watchdog: DXGI return unavailable; recreating WGC session"
                                );
                            }
                            wgc.recreate_monitor_session_in_place(attempt_num);
                        }
                    }
                } else {
                    if attempt_num == 1 {
                        info!(
                            backend = "WGC",
                            stall_secs = format_args!("{:.1}", stall_secs),
                            "WGC stall watchdog (>5s without new frames); recreating WGC monitor session"
                        );
                    } else {
                        debug!(
                            backend = "WGC",
                            attempt = attempt_num,
                            stall_secs = format_args!("{:.1}", stall_secs),
                            "WGC stall watchdog retry; recreating WGC monitor session"
                        );
                    }
                    if !wgc.recreate_monitor_session_in_place(attempt_num) {
                        let device = wgc.device.clone();
                        let context = wgc.context.clone();
                        if let Ok(dxgi) = DxgiCapturer::new(device, context, self.capture_cursor) {
                            info!(
                                backend_from = "WGC",
                                backend_to = "DXGI",
                                stall_secs = format_args!("{:.1}", stall_secs),
                                dxgi_res = format_args!("{}x{}", dxgi.width, dxgi.height),
                                "WGC stall watchdog: WGC recreation failed; switched cleanly to DXGI"
                            );
                            switched_to_dxgi = Some(dxgi);
                        }
                    }
                }
            }
            if let Some(dxgi) = switched_to_dxgi {
                self.backend = CaptureBackend::Dxgi(dxgi);
            }
        }

        match &mut self.backend {
            CaptureBackend::Wgc(w) => w.acquire_frame(timeout_ms),
            CaptureBackend::WgcWindow(w) => w.acquire_frame(timeout_ms),
            CaptureBackend::Dxgi(d) => d.acquire_frame(timeout_ms),
        }
    }

    /// Explicitly closes WGC `GraphicsCaptureSession` / `Direct3D11CaptureFramePool` (or drops
    /// `IDXGIOutputDuplication`) before the underlying `ID3D11Device` is released.
    pub fn close(&mut self) {
        match &mut self.backend {
            CaptureBackend::Wgc(w) => {
                w.close();
            }
            CaptureBackend::WgcWindow(w) => {
                // Dropping ActiveWindowCapture unsubscribes FrameArrived and closes session + frame_pool.
                w.active = None;
            }
            CaptureBackend::Dxgi(d) => {
                d.duplication = None;
                unsafe {
                    d.context.Flush();
                }
            }
        }
    }
}

// ── WGC Window Capture Backend (`CreateForWindow`) ───────────────────────────────────────────────

struct ActiveWindowCapture {
    hwnd: HWND,
    pid: u32,
    exe_name: String,
    exe_stem: String,
    label: String,
    item: GraphicsCaptureItem,
    item_closed: Arc<AtomicBool>,
    item_closed_token: i64,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    latest_frame: Arc<Mutex<Option<Direct3D11CaptureFrame>>>,
    frame_arrived_token: i64,
}

impl Drop for ActiveWindowCapture {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.item_closed_token);
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.session.Close();
        clear_latest_wgc_frame(&self.latest_frame);
        let _ = self.frame_pool.Close();
    }
}

struct WgcWindowCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    target_query: String,
    active: Option<ActiveWindowCapture>,
    /// Preserves `(hwnd, pid, exe_name, exe_stem)` while minimized so Process Loopback audio stays
    /// attached to the game across Alt-Tab until the window is actually closed.
    last_known_window: Option<(HWND, u32, String, String)>,
    frame_texture: ID3D11Texture2D,
    has_frame: bool,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    capture_cursor: bool,
    last_reconnect_attempt: Option<Instant>,
    waiting_logged: bool,
}

impl WgcWindowCapturer {
    fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        target_query: String,
        capture_cursor: bool,
    ) -> Result<Self> {
        let supported = GraphicsCaptureSession::IsSupported()
            .context("GraphicsCaptureSession::IsSupported failed")?;
        if !supported {
            bail!("Windows.Graphics.Capture is not supported on this Windows build");
        }

        let dxgi_device: IDXGIDevice = device
            .cast()
            .context("Failed to query IDXGIDevice from ID3D11Device")?;
        let inspectable = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .context("CreateDirect3D11DeviceFromDXGIDevice failed")?
        };
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .context("Failed to cast WinRT Direct3D device to IDirect3DDevice")?;

        let (mon_w, mon_h) = primary_monitor_dimensions();
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;

        let mut active: Option<ActiveWindowCapture> = None;
        let mut last_known_window: Option<(HWND, u32, String, String)> = None;
        let mut width = mon_w;
        let mut height = mon_h;

        if let Some(win) = find_matching_window(&target_query) {
            let hwnd = HWND(win.hwnd as *mut _);
            last_known_window = Some((hwnd, win.pid, win.exe_name.clone(), win.exe_stem()));
            if !unsafe { IsIconic(hwnd) }.as_bool() {
                match Self::attach_to_window(&winrt_device, &win, capture_cursor) {
                    Ok((attached, cursor_actual)) => {
                        width = (attached.pool_size.Width.max(2) as u32) & !1;
                        height = (attached.pool_size.Height.max(2) as u32) & !1;
                        info!(
                            backend = "WGC-Window",
                            window = %attached.label,
                            pid = attached.pid,
                            src_width = width,
                            src_height = height,
                            cursor_capture = cursor_actual,
                            "WGC Window Capture initialized via CreateForWindow"
                        );
                        active = Some(attached);
                    }
                    Err(err) => {
                        warn!(
                            window = %win.display_label(),
                            error = %err,
                            "Initial WGC CreateForWindow attach deferred; will retry automatically"
                        );
                    }
                }
            } else {
                info!(
                    window = %win.display_label(),
                    pid = win.pid,
                    "Selected target window is currently minimized; holding black placeholder until restored"
                );
            }
        } else {
            info!(
                query = %target_query,
                "Target window not found yet; holding black placeholder and waiting for window to appear"
            );
        }

        let frame_texture = create_frame_texture(&device, width, height, format)?;
        clear_texture_black(&device, &context, &frame_texture);

        let last_reconnect_attempt = Some(Instant::now());
        let waiting_logged = active.is_none();

        Ok(Self {
            device,
            context,
            winrt_device,
            target_query,
            active,
            last_known_window,
            frame_texture,
            has_frame: true,
            width,
            height,
            format,
            capture_cursor,
            last_reconnect_attempt,
            waiting_logged,
        })
    }

    fn attach_to_window(
        winrt_device: &IDirect3DDevice,
        win: &WindowInfo,
        capture_cursor: bool,
    ) -> Result<(ActiveWindowCapture, bool)> {
        let hwnd = HWND(win.hwnd as *mut _);
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("Failed to obtain IGraphicsCaptureItemInterop activation factory")?;
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForWindow(hwnd)
                .context("IGraphicsCaptureItemInterop::CreateForWindow failed")?
        };

        let initial_size = item.Size().context("GraphicsCaptureItem::Size failed")?;
        if initial_size.Width <= 0 || initial_size.Height <= 0 {
            bail!(
                "Window '{}' reported zero capture size ({}x{})",
                win.display_label(),
                initial_size.Width,
                initial_size.Height
            );
        }

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            WGC_FRAME_POOL_BUFFERS,
            initial_size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded (window) failed")?;

        let (item_closed, item_closed_token) = subscribe_wgc_item_closed(&item)?;
        let (latest_frame, frame_arrived_token) = subscribe_wgc_frame_arrived(&frame_pool)?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("Direct3D11CaptureFramePool::CreateCaptureSession (window) failed")?;

        if let Err(err) = session.SetIsBorderRequired(false) {
            debug!(?err, "WGC Window SetIsBorderRequired(false) unsupported on this OS build");
        }
        let _ = apply_wgc_cursor_capture(&session, capture_cursor, "WGC-Window (pre-start)");
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 0 });

        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture (window) failed")?;
        let cursor_actual =
            apply_wgc_cursor_capture(&session, capture_cursor, "WGC-Window (post-start)");

        Ok((
            ActiveWindowCapture {
                hwnd,
                pid: win.pid,
                exe_name: win.exe_name.clone(),
                exe_stem: win.exe_stem(),
                label: win.display_label(),
                item,
                item_closed,
                item_closed_token,
                frame_pool,
                session,
                pool_size: initial_size,
                latest_frame,
                frame_arrived_token,
            },
            cursor_actual,
        ))
    }

    fn target_pid(&mut self) -> Option<u32> {
        if let Some(ref act) = self.active {
            if unsafe { IsWindow(Some(act.hwnd)) }.as_bool() {
                let mut live_pid: u32 = 0;
                unsafe {
                    GetWindowThreadProcessId(act.hwnd, Some(&mut live_pid));
                }
                return Some(if live_pid != 0 { live_pid } else { act.pid });
            }
        }
        if let Some((hwnd, pid, _, _)) = self.last_known_window {
            if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                let mut live_pid: u32 = 0;
                unsafe {
                    GetWindowThreadProcessId(hwnd, Some(&mut live_pid));
                }
                return Some(if live_pid != 0 { live_pid } else { pid });
            }
            self.last_known_window = None;
        }
        // Window wasn't attached yet (or was recreated after close/reopen) — resolve live HWND/PID
        // immediately from the configured query without waiting for the next video frame!
        if let Some(win) = find_matching_window(&self.target_query) {
            let hwnd = HWND(win.hwnd as *mut _);
            let mut live_pid: u32 = 0;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut live_pid));
            }
            let pid = if live_pid != 0 { live_pid } else { win.pid };
            if pid != 0 && pid != std::process::id() {
                let exe_stem = win.exe_stem();
                self.last_known_window = Some((hwnd, pid, win.exe_name, exe_stem));
                return Some(pid);
            }
        }
        None
    }

    fn target_exe_stem(&self) -> Option<String> {
        if let Some(ref act) = self.active {
            return Some(act.exe_stem.clone());
        }
        self.last_known_window
            .as_ref()
            .map(|(_, _, _, stem)| stem.clone())
    }

    fn target_exe_name(&self) -> Option<String> {
        if let Some(ref act) = self.active {
            if !act.exe_name.is_empty() {
                return Some(act.exe_name.clone());
            }
        }
        if let Some((_, _, ref exe, _)) = self.last_known_window {
            if !exe.is_empty() {
                return Some(exe.clone());
            }
        }
        extract_exe_from_window_query(&self.target_query).map(|s| s.to_string())
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<CaptureOutcome<'_>> {
        // 1. Check if the currently attached window was closed, minimized, or lost its WGC item.
        if let Some(ref act) = self.active {
            let alive = unsafe { IsWindow(Some(act.hwnd)) }.as_bool();
            let minimized = alive && unsafe { IsIconic(act.hwnd) }.as_bool();
            let visible = alive && unsafe { IsWindowVisible(act.hwnd) }.as_bool();
            let item_closed = act.item_closed.load(Ordering::Acquire);
            if !alive || minimized || !visible || item_closed {
                if !self.waiting_logged {
                    self.waiting_logged = true;
                    info!(
                        backend = "WGC-Window",
                        window = %act.label,
                        closed = !alive,
                        minimized,
                        item_closed,
                        "Target window minimized/closed or WGC session ended; holding cached frame and awaiting reconnect"
                    );
                }
                if !alive {
                    self.last_known_window = None;
                }
                self.active = None;
                self.last_reconnect_attempt = Some(Instant::now());
            }
        }

        // 2. If not attached, poll periodically for the target window to reopen / unminimize.
        if self.active.is_none() {
            let should_try = self
                .last_reconnect_attempt
                .is_none_or(|t| t.elapsed() >= WINDOW_RECONNECT_INTERVAL);
            if should_try {
                self.last_reconnect_attempt = Some(Instant::now());
                if let Some(win) = find_matching_window(&self.target_query) {
                    let hwnd = HWND(win.hwnd as *mut _);
                    self.last_known_window =
                        Some((hwnd, win.pid, win.exe_name.clone(), win.exe_stem()));
                    if !unsafe { IsIconic(hwnd) }.as_bool()
                        && unsafe { IsWindowVisible(hwnd) }.as_bool()
                    {
                        match Self::attach_to_window(&self.winrt_device, &win, self.capture_cursor)
                        {
                            Ok((attached, cursor_actual)) => {
                                info!(
                                    backend = "WGC-Window",
                                    window = %attached.label,
                                    pid = attached.pid,
                                    width = attached.pool_size.Width,
                                    height = attached.pool_size.Height,
                                    cursor_capture = cursor_actual,
                                    "WGC Window Capture reconnected to target window"
                                );
                                self.active = Some(attached);
                                self.waiting_logged = false;
                            }
                            Err(err) => {
                                debug!(
                                    window = %win.display_label(),
                                    error = %err,
                                    "WGC Window Capture reconnect deferred"
                                );
                            }
                        }
                    }
                }
            }
        }

        let Some(ref mut act) = self.active else {
            return Ok(CaptureOutcome::Timeout {
                cached: self.has_frame.then_some(&self.frame_texture),
            });
        };

        let mut latest = take_latest_wgc_frame(&act.latest_frame);

        if latest.is_none() && timeout_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
            while latest.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
                latest = take_latest_wgc_frame(&act.latest_frame);
            }
        }

        let Some(frame) = latest else {
            return Ok(CaptureOutcome::Timeout {
                cached: self.has_frame.then_some(&self.frame_texture),
            });
        };

        let copy_res = (|| -> Result<Option<SizeInt32>> {
            let content_size = frame
                .ContentSize()
                .context("Direct3D11CaptureFrame::ContentSize failed")?;
            let surface = frame
                .Surface()
                .context("Direct3D11CaptureFrame::Surface failed")?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .context("Failed to cast IDirect3DSurface to IDirect3DDxgiInterfaceAccess")?;
            let src_tex: ID3D11Texture2D = unsafe {
                access
                    .GetInterface()
                    .context("IDirect3DDxgiInterfaceAccess::GetInterface<ID3D11Texture2D> failed")?
            };

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };

            let content_w = if content_size.Width > 0 {
                content_size.Width as u32
            } else {
                src_desc.Width
            };
            let content_h = if content_size.Height > 0 {
                content_size.Height as u32
            } else {
                src_desc.Height
            };

            let copy_w = content_w.min(src_desc.Width);
            let copy_h = content_h.min(src_desc.Height);
            if copy_w < 2 || copy_h < 2 {
                return Ok(None);
            }

            if copy_w != self.width || copy_h != self.height || src_desc.Format != self.format {
                info!(
                    backend = "WGC-Window",
                    old_w = self.width,
                    old_h = self.height,
                    new_w = copy_w,
                    new_h = copy_h,
                    format = src_desc.Format.0,
                    "Reinitializing capture/encoder: reason=wgc_window_resize, src_res={}x{} -> {}x{}, hresult=0x00000000",
                    self.width,
                    self.height,
                    copy_w,
                    copy_h
                );
                // Flush without ClearState() — the shared D3D11 context is used concurrently by NVENC/AMF.
                unsafe {
                    self.context.Flush();
                }
                self.frame_texture =
                    create_frame_texture(&self.device, copy_w, copy_h, src_desc.Format)?;
                self.width = copy_w;
                self.height = copy_h;
                self.format = src_desc.Format;
            }

            unsafe {
                if copy_w == src_desc.Width && copy_h == src_desc.Height {
                    self.context.CopyResource(&self.frame_texture, &src_tex);
                } else {
                    let src_box = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: copy_w,
                        bottom: copy_h,
                        back: 1,
                    };
                    self.context.CopySubresourceRegion(
                        &self.frame_texture,
                        0,
                        0,
                        0,
                        0,
                        &src_tex,
                        0,
                        Some(&src_box),
                    );
                }
            }
            self.has_frame = true;

            let need_recreate = content_size.Width > 0
                && content_size.Height > 0
                && (content_size.Width != act.pool_size.Width
                    || content_size.Height != act.pool_size.Height);
            Ok(need_recreate.then_some(content_size))
        })();

        let _ = frame.Close();

        let recreate_size = copy_res?;
        if let Some(new_size) = recreate_size {
            clear_latest_wgc_frame(&act.latest_frame);
            if let Err(err) = act.frame_pool.Recreate(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                WGC_FRAME_POOL_BUFFERS,
                new_size,
            ) {
                warn!(
                    error = %err,
                    new_w = new_size.Width,
                    new_h = new_size.Height,
                    "WGC Window Direct3D11CaptureFramePool::Recreate failed"
                );
            } else {
                info!(
                    backend = "WGC-Window",
                    old_w = act.pool_size.Width,
                    old_h = act.pool_size.Height,
                    new_w = new_size.Width,
                    new_h = new_size.Height,
                    "Recreated WGC Window CaptureFramePool for new ContentSize"
                );
                act.pool_size = new_size;
            }
        }

        Ok(CaptureOutcome::NewFrame {
            texture: &self.frame_texture,
            cursor: None,
            cursor_only_skipped: 0,
        })
    }
}

fn primary_monitor_dimensions() -> (u32, u32) {
    let (w, h) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN).max(1280) as u32,
            GetSystemMetrics(SM_CYSCREEN).max(720) as u32,
        )
    };
    (w & !1, h & !1)
}

fn clear_texture_black(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
) {
    let mut rtv: Option<ID3D11RenderTargetView> = None;
    if unsafe { device.CreateRenderTargetView(texture, None, Some(&mut rtv)) }.is_ok() {
        if let Some(view) = rtv {
            unsafe {
                context.ClearRenderTargetView(&view, &[0.0, 0.0, 0.0, 1.0]);
            }
        }
    }
}

/// Applies `SetIsCursorCaptureEnabled` on a WGC `GraphicsCaptureSession` (safely handling older
/// Windows builds where `IGraphicsCaptureSession2` returns `Err`) and reads back the actual value.
fn apply_wgc_cursor_capture(
    session: &GraphicsCaptureSession,
    requested: bool,
    stage: &str,
) -> bool {
    if let Err(err) = session.SetIsCursorCaptureEnabled(requested) {
        warn!(
            stage,
            requested,
            hresult = format_args!("0x{:08X}", err.code().0 as u32),
            error = %err,
            "WGC GraphicsCaptureSession::SetIsCursorCaptureEnabled failed or unsupported on this OS build"
        );
    }
    match session.IsCursorCaptureEnabled() {
        Ok(actual) => actual,
        Err(err) => {
            debug!(
                stage,
                hresult = format_args!("0x{:08X}", err.code().0 as u32),
                "WGC GraphicsCaptureSession::IsCursorCaptureEnabled query unsupported"
            );
            requested
        }
    }
}

// ── Primary Backend: Windows.Graphics.Capture (WGC) ──────────────────────────────────────────────

struct WgcCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    capture_cursor: bool,
    item: GraphicsCaptureItem,
    item_closed: Arc<AtomicBool>,
    item_closed_token: i64,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    latest_frame: Arc<Mutex<Option<Direct3D11CaptureFrame>>>,
    frame_arrived_token: i64,
    closed: bool,
    last_reinit_attempt: Option<Instant>,
    reinit_logged: bool,
    last_new_frame_at: Instant,
    last_stall_recovery_at: Option<Instant>,
    stall_recoveries_since_frame: u32,
    last_cursor_pos: Option<(i32, i32)>,
    cursor_moved_since_frame: bool,
    last_activity_poll_at: Instant,
    /// Persistent GPU-side VRAM texture holding the most recent acquired frame (zero CPU access).
    frame_texture: ID3D11Texture2D,
    has_frame: bool,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl WgcCapturer {
    fn create_monitor_session(
        winrt_device: &IDirect3DDevice,
        capture_cursor: bool,
    ) -> Result<(
        GraphicsCaptureItem,
        Arc<AtomicBool>,
        i64,
        Direct3D11CaptureFramePool,
        GraphicsCaptureSession,
        SizeInt32,
        Arc<Mutex<Option<Direct3D11CaptureFrame>>>,
        i64,
        bool,
    )> {
        info!("WGC step 3: resolving primary HMONITOR via MonitorFromPoint + GetMonitorInfoW");
        let hmonitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        if hmonitor.is_invalid() {
            bail!("MonitorFromPoint(MONITOR_DEFAULTTOPRIMARY) returned invalid HMONITOR");
        }
        let mut mon_info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mon_ok = unsafe { GetMonitorInfoW(hmonitor, &mut mon_info).as_bool() };
        if !mon_ok {
            bail!("GetMonitorInfoW failed for primary HMONITOR (display mode transition in progress)");
        }
        let mon_w = mon_info.rcMonitor.right - mon_info.rcMonitor.left;
        let mon_h = mon_info.rcMonitor.bottom - mon_info.rcMonitor.top;
        if mon_w < 2 || mon_h < 2 {
            bail!("Primary HMONITOR reported invalid bounds {mon_w}x{mon_h}");
        }

        info!(
            mon_w,
            mon_h,
            "WGC step 4: acquiring IGraphicsCaptureItemInterop and calling CreateForMonitor"
        );
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("Failed to obtain IGraphicsCaptureItemInterop activation factory")?;
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForMonitor(hmonitor)
                .context("IGraphicsCaptureItemInterop::CreateForMonitor failed")?
        };

        let initial_size = item.Size().context("GraphicsCaptureItem::Size failed")?;
        if initial_size.Width < 2 || initial_size.Height < 2 {
            bail!(
                "GraphicsCaptureItem returned invalid initial size {}x{}",
                initial_size.Width,
                initial_size.Height
            );
        }

        info!(
            width = initial_size.Width,
            height = initial_size.Height,
            "WGC step 5: creating FreeThreaded Direct3D11CaptureFramePool"
        );
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            WGC_FRAME_POOL_BUFFERS,
            initial_size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        let (item_closed, item_closed_token) = subscribe_wgc_item_closed(&item)?;
        let (latest_frame, frame_arrived_token) = subscribe_wgc_frame_arrived(&frame_pool)?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("Direct3D11CaptureFramePool::CreateCaptureSession failed")?;

        // Hide the Windows 11 yellow capture border when supported (OS silently ignores if denied).
        if let Err(err) = session.SetIsBorderRequired(false) {
            debug!(?err, "WGC SetIsBorderRequired(false) not supported on this OS build");
        }
        let _ = apply_wgc_cursor_capture(&session, capture_cursor, "WGC (pre-start)");
        // Request unthrottled frame arrival on Windows 11 22H2+ so 60/120 Hz pacing always has fresh frames.
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 0 });

        info!("WGC step 6: calling GraphicsCaptureSession::StartCapture");
        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture failed")?;
        // Re-apply and read back after StartCapture() so cursor capture stays active on all Windows builds.
        let cursor_actual = apply_wgc_cursor_capture(&session, capture_cursor, "WGC (post-start)");

        Ok((
            item,
            item_closed,
            item_closed_token,
            frame_pool,
            session,
            initial_size,
            latest_frame,
            frame_arrived_token,
            cursor_actual,
        ))
    }

    fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        capture_cursor: bool,
    ) -> Result<Self> {
        info!("WGC step 1: checking GraphicsCaptureSession::IsSupported");
        let supported = GraphicsCaptureSession::IsSupported()
            .context("GraphicsCaptureSession::IsSupported failed")?;
        if !supported {
            bail!("Windows.Graphics.Capture is not supported on this Windows build");
        }

        info!("WGC step 2: creating WinRT IDirect3DDevice via CreateDirect3D11DeviceFromDXGIDevice");
        let dxgi_device: IDXGIDevice = device
            .cast()
            .context("Failed to query IDXGIDevice from ID3D11Device")?;
        let inspectable = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .context("CreateDirect3D11DeviceFromDXGIDevice failed")?
        };
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .context("Failed to cast WinRT Direct3D device to IDirect3DDevice")?;

        let (
            item,
            item_closed,
            item_closed_token,
            frame_pool,
            session,
            initial_size,
            latest_frame,
            frame_arrived_token,
            cursor_actual,
        ) = Self::create_monitor_session(&winrt_device, capture_cursor)?;

        let width = initial_size.Width as u32;
        let height = initial_size.Height as u32;
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        let frame_texture = create_frame_texture(&device, width, height, format)?;

        info!(
            backend = "WGC",
            src_width = width,
            src_height = height,
            pool_buffers = WGC_FRAME_POOL_BUFFERS,
            format = format.0,
            cursor_capture = cursor_actual,
            "Windows.Graphics.Capture initialized on primary monitor (zero-copy FreeThreaded + FrameArrived)"
        );

        Ok(Self {
            device,
            context,
            winrt_device,
            capture_cursor,
            item,
            item_closed,
            item_closed_token,
            frame_pool,
            session,
            pool_size: initial_size,
            latest_frame,
            frame_arrived_token,
            closed: false,
            last_reinit_attempt: None,
            reinit_logged: false,
            last_new_frame_at: Instant::now(),
            last_stall_recovery_at: None,
            stall_recoveries_since_frame: 0,
            last_cursor_pos: Self::sample_cursor_pos(),
            cursor_moved_since_frame: false,
            last_activity_poll_at: Instant::now(),
            frame_texture,
            has_frame: false,
            width,
            height,
            format,
        })
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let _ = self.item.RemoveClosed(self.item_closed_token);
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.session.Close();
        clear_latest_wgc_frame(&self.latest_frame);
        let _ = self.frame_pool.Close();
    }

    fn sample_cursor_pos() -> Option<(i32, i32)> {
        let mut pt = POINT::default();
        unsafe { GetCursorPos(&mut pt).ok().map(|()| (pt.x, pt.y)) }
    }

    fn stall_recovery_due_secs(&mut self, preferred_dxgi: bool) -> Option<f64> {
        if self.closed || self.item_closed.load(Ordering::Acquire) {
            return None;
        }
        let stalled_for = self.last_new_frame_at.elapsed();
        if stalled_for < WGC_STALL_TIMEOUT {
            return None;
        }
        // Poll lightweight Win32 cursor/resolution signals at most every 250 ms while stalled
        // so a completely static desktop triggers 0 unnecessary WGC recreations / micro-stutters.
        if self.last_activity_poll_at.elapsed() >= Duration::from_millis(250) {
            self.last_activity_poll_at = Instant::now();
            if let Some(cur) = Self::sample_cursor_pos() {
                if self.last_cursor_pos.is_some_and(|prev| prev != cur) {
                    self.cursor_moved_since_frame = true;
                }
                self.last_cursor_pos = Some(cur);
            }
        }
        let display_dims = primary_monitor_dimensions();
        let display_res_changed = display_dims != (self.width, self.height);
        let has_stall_evidence = !self.has_frame
            || self.cursor_moved_since_frame
            || display_res_changed
            || (preferred_dxgi && self.stall_recoveries_since_frame == 0);
        let since_recovery = self.last_stall_recovery_at.map(|t| t.elapsed());
        is_wgc_stalled_for_recovery(stalled_for, since_recovery, has_stall_evidence)
            .then(|| stalled_for.as_secs_f64())
    }

    fn mark_stall_recovery_attempt(&mut self) -> u32 {
        self.last_stall_recovery_at = Some(Instant::now());
        self.cursor_moved_since_frame = false;
        self.last_cursor_pos = Self::sample_cursor_pos();
        self.stall_recoveries_since_frame =
            self.stall_recoveries_since_frame.saturating_add(1);
        self.stall_recoveries_since_frame
    }

    fn recreate_monitor_session_in_place(&mut self, attempt_num: u32) -> bool {
        self.close();
        unsafe {
            self.context.Flush();
        }
        let recreate_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Self::create_monitor_session(&self.winrt_device, self.capture_cursor)
        }));
        match recreate_res {
            Ok(Ok((
                item,
                item_closed,
                item_closed_token,
                frame_pool,
                session,
                pool_size,
                latest_frame,
                frame_arrived_token,
                cursor_actual,
            ))) => {
                self.item = item;
                self.item_closed = item_closed;
                self.item_closed_token = item_closed_token;
                self.frame_pool = frame_pool;
                self.session = session;
                self.pool_size = pool_size;
                self.latest_frame = latest_frame;
                self.frame_arrived_token = frame_arrived_token;
                self.closed = false;
                self.reinit_logged = false;
                if attempt_num == 1 {
                    info!(
                        backend = "WGC",
                        src_width = pool_size.Width,
                        src_height = pool_size.Height,
                        cursor_capture = cursor_actual,
                        "WGC stall watchdog: monitor session recreated cleanly"
                    );
                } else {
                    debug!(
                        backend = "WGC",
                        attempt = attempt_num,
                        src_width = pool_size.Width,
                        src_height = pool_size.Height,
                        cursor_capture = cursor_actual,
                        "WGC stall watchdog: monitor session recreated cleanly"
                    );
                }
                true
            }
            Ok(Err(err)) => {
                // Ensure the normal `item_closed` reconnect path retries cleanly every 1 s
                // instead of leaving `self.closed == true` permanently stuck.
                self.item_closed.store(true, Ordering::Release);
                if attempt_num == 1 {
                    warn!(
                        error = %format!("{err:#}"),
                        "WGC stall watchdog: session recreation failed; scheduling reconnect"
                    );
                }
                false
            }
            Err(_) => {
                self.item_closed.store(true, Ordering::Release);
                if attempt_num == 1 {
                    warn!("WGC stall watchdog: panic caught inside WinRT session recreation; scheduling reconnect");
                }
                false
            }
        }
    }

    /// Takes the freshest frame deposited by the asynchronous `FrameArrived` callback (preventing
    /// pool overflow / delivery throttling even when CS2 renders at 800+ FPS), copies it zero-copy
    /// into our persistent VRAM texture, closes the frame immediately, and recreates the pool
    /// automatically whenever `ContentSize` changes (e.g. 2560x1440 <-> 1280x960 4:3) or when
    /// the WGC session closes after Windows Sleep/Hibernate, monitor change, or lock screen.
    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<CaptureOutcome<'_>> {
        if self.item_closed.load(Ordering::Acquire) {
            if !self.reinit_logged {
                self.reinit_logged = true;
                warn!(
                    backend = "WGC",
                    "WGC monitor capture session closed (sleep / monitor change / display reset); reinitializing with 500ms backoff"
                );
            }
            if let Some(last) = self.last_reinit_attempt {
                if last.elapsed() < WINDOW_RECONNECT_INTERVAL {
                    return Ok(CaptureOutcome::Reinitializing);
                }
            }
            self.last_reinit_attempt = Some(Instant::now());
            self.close();
            match Self::create_monitor_session(&self.winrt_device, self.capture_cursor) {
                Ok((
                    item,
                    item_closed,
                    item_closed_token,
                    frame_pool,
                    session,
                    pool_size,
                    latest_frame,
                    frame_arrived_token,
                    cursor_actual,
                )) => {
                    self.item = item;
                    self.item_closed = item_closed;
                    self.item_closed_token = item_closed_token;
                    self.frame_pool = frame_pool;
                    self.session = session;
                    self.pool_size = pool_size;
                    self.latest_frame = latest_frame;
                    self.frame_arrived_token = frame_arrived_token;
                    self.closed = false;
                    self.reinit_logged = false;
                    self.last_new_frame_at = Instant::now();
                    self.stall_recoveries_since_frame = 0;
                    self.cursor_moved_since_frame = false;
                    self.last_cursor_pos = Self::sample_cursor_pos();
                    info!(
                        backend = "WGC",
                        src_width = pool_size.Width,
                        src_height = pool_size.Height,
                        cursor_capture = cursor_actual,
                        "WGC monitor capture recovered cleanly after display/sleep transition"
                    );
                }
                Err(_) => {
                    return Ok(CaptureOutcome::Reinitializing);
                }
            }
        }

        let mut latest = take_latest_wgc_frame(&self.latest_frame);

        // Before the very first frame arrives on startup, wait briefly up to `timeout_ms` so the
        // initial desktop image is captured immediately without a black startup gap.
        if latest.is_none() && !self.has_frame && timeout_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
            while latest.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
                latest = take_latest_wgc_frame(&self.latest_frame);
            }
        }

        let Some(frame) = latest else {
            // Sample-and-hold: return the cached persistent VRAM texture so the HighResTimer loop
            // keeps feeding steady 60/120 Hz frames to VideoProcessor -> AMDav1Encoder.
            return Ok(CaptureOutcome::Timeout {
                cached: self.has_frame.then_some(&self.frame_texture),
            });
        };

        let copy_res = (|| -> Result<Option<SizeInt32>> {
            let content_size = frame
                .ContentSize()
                .context("Direct3D11CaptureFrame::ContentSize failed")?;
            let surface = frame
                .Surface()
                .context("Direct3D11CaptureFrame::Surface failed")?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .context("Failed to cast IDirect3DSurface to IDirect3DDxgiInterfaceAccess")?;
            let src_tex: ID3D11Texture2D = unsafe {
                access
                    .GetInterface()
                    .context("IDirect3DDxgiInterfaceAccess::GetInterface<ID3D11Texture2D> failed")?
            };

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };

            let content_w = if content_size.Width > 0 {
                content_size.Width as u32
            } else {
                src_desc.Width
            };
            let content_h = if content_size.Height > 0 {
                content_size.Height as u32
            } else {
                src_desc.Height
            };

            let copy_w = content_w.min(src_desc.Width);
            let copy_h = content_h.min(src_desc.Height);

            if copy_w < 2 || copy_h < 2 {
                return Ok(None);
            }

            if copy_w != self.width || copy_h != self.height || src_desc.Format != self.format {
                info!(
                    backend = "WGC",
                    old_w = self.width,
                    old_h = self.height,
                    new_w = copy_w,
                    new_h = copy_h,
                    format = src_desc.Format.0,
                    "Reinitializing capture/encoder: reason=wgc_monitor_resize, src_res={}x{} -> {}x{}, hresult=0x00000000",
                    self.width,
                    self.height,
                    copy_w,
                    copy_h
                );
                // Flush without ClearState() — the shared D3D11 context is used concurrently by NVENC/AMF.
                unsafe {
                    self.context.Flush();
                }
                self.frame_texture =
                    create_frame_texture(&self.device, copy_w, copy_h, src_desc.Format)?;
                self.width = copy_w;
                self.height = copy_h;
                self.format = src_desc.Format;
            }

            unsafe {
                if copy_w == src_desc.Width && copy_h == src_desc.Height {
                    self.context.CopyResource(&self.frame_texture, &src_tex);
                } else {
                    // During the transition frame after a resolution change (e.g. 2560x1440 -> 1280x960),
                    // the active game image sits in the top-left ContentSize region before Recreate takes effect.
                    let src_box = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: copy_w,
                        bottom: copy_h,
                        back: 1,
                    };
                    self.context.CopySubresourceRegion(
                        &self.frame_texture,
                        0,
                        0,
                        0,
                        0,
                        &src_tex,
                        0,
                        Some(&src_box),
                    );
                }
            }
            self.has_frame = true;
            self.last_new_frame_at = Instant::now();
            self.stall_recoveries_since_frame = 0;
            self.cursor_moved_since_frame = false;
            self.last_cursor_pos = Self::sample_cursor_pos();

            let need_recreate = content_size.Width > 0
                && content_size.Height > 0
                && (content_size.Width != self.pool_size.Width
                    || content_size.Height != self.pool_size.Height);

            Ok(need_recreate.then_some(content_size))
        })();

        // Always close the WGC frame immediately to release its slot back into the 3-buffer pool.
        let _ = frame.Close();

        let recreate_size = copy_res?;
        if let Some(new_size) = recreate_size {
            clear_latest_wgc_frame(&self.latest_frame);
            match self.frame_pool.Recreate(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                WGC_FRAME_POOL_BUFFERS,
                new_size,
            ) {
                Ok(()) => {
                    let cursor_actual = apply_wgc_cursor_capture(
                        &self.session,
                        self.capture_cursor,
                        "WGC (pool-recreate)",
                    );
                    info!(
                        backend = "WGC",
                        old_w = self.pool_size.Width,
                        old_h = self.pool_size.Height,
                        new_w = new_size.Width,
                        new_h = new_size.Height,
                        cursor_capture = cursor_actual,
                        "Recreated WGC Direct3D11CaptureFramePool for new ContentSize"
                    );
                    self.pool_size = new_size;
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        new_w = new_size.Width,
                        new_h = new_size.Height,
                        "WGC Direct3D11CaptureFramePool::Recreate failed; will retry on next frame"
                    );
                }
            }
        }

        if self.has_frame {
            Ok(CaptureOutcome::NewFrame {
                texture: &self.frame_texture,
                cursor: None,
                cursor_only_skipped: 0,
            })
        } else {
            Ok(CaptureOutcome::Timeout { cached: None })
        }
    }
}

impl Drop for WgcCapturer {
    fn drop(&mut self) {
        self.close();
    }
}

/// Subscribes to `GraphicsCaptureItem::Closed` so sleep/hibernate, monitor disconnects, or
/// window capture surface destruction are detected cleanly without polling errors.
fn subscribe_wgc_item_closed(item: &GraphicsCaptureItem) -> Result<(Arc<AtomicBool>, i64)> {
    let closed_flag = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&closed_flag);
    let handler = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            flag_clone.store(true, Ordering::Release);
        }));
        Ok(())
    });
    let token = item
        .Closed(&handler)
        .context("GraphicsCaptureItem::Closed subscription failed")?;
    Ok((closed_flag, token))
}

/// Subscribes to `Direct3D11CaptureFramePool::FrameArrived` so every newly composed WGC frame is
/// immediately pulled out of the 3-buffer pool into a single latest-frame slot. If an unconsumed
/// frame was already waiting in the slot, it is closed immediately outside the mutex so the WGC
/// pool never fills up or throttles delivery on 800+ FPS games.
fn subscribe_wgc_frame_arrived(
    frame_pool: &Direct3D11CaptureFramePool,
) -> Result<(Arc<Mutex<Option<Direct3D11CaptureFrame>>>, i64)> {
    let latest_frame: Arc<Mutex<Option<Direct3D11CaptureFrame>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&latest_frame);

    let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
        move |sender: windows::core::Ref<'_, Direct3D11CaptureFramePool>, _| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(pool) = sender.as_ref() {
                    for _ in 0..8 {
                        match pool.TryGetNextFrame() {
                            Ok(frame) => {
                                let prev = {
                                    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
                                    guard.replace(frame)
                                };
                                if let Some(old) = prev {
                                    let _ = old.Close();
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }));
            Ok(())
        },
    );

    let token = frame_pool
        .FrameArrived(&handler)
        .context("Direct3D11CaptureFramePool::FrameArrived failed")?;
    Ok((latest_frame, token))
}

#[inline]
fn take_latest_wgc_frame(
    slot: &Mutex<Option<Direct3D11CaptureFrame>>,
) -> Option<Direct3D11CaptureFrame> {
    slot.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn clear_latest_wgc_frame(slot: &Mutex<Option<Direct3D11CaptureFrame>>) {
    if let Some(frame) = take_latest_wgc_frame(slot) {
        let _ = frame.Close();
    }
}

/// Decodes a DXGI Desktop Duplication cursor buffer (`MONOCHROME`, `COLOR`, or `MASKED_COLOR`)
/// into a top-down 32-bit `BGRA8` pixel buffer suitable for GPU `VideoProcessorBlt` alpha blending.
/// Returns `Some((decoded_width, decoded_height))` on success, or `None` for invalid/empty inputs.
fn decode_dxgi_pointer_shape_to_bgra(
    shape_type: u32,
    width: u32,
    height: u32,
    pitch: u32,
    raw: &[u8],
    out_bgra: &mut Vec<u8>,
) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || pitch == 0 {
        return None;
    }
    let w = width as usize;
    let p = pitch as usize;

    if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        let h = (height / 2) as usize;
        if h == 0 || w > 512 || h > 512 {
            return None;
        }
        let min_row_bytes = w.div_ceil(8);
        if p < min_row_bytes || raw.len() < p.saturating_mul(h.saturating_mul(2)) {
            return None;
        }
        out_bgra.resize(w * h * 4, 0);
        for y in 0..h {
            let and_row = &raw[y * p..y * p + min_row_bytes];
            let xor_row = &raw[(y + h) * p..(y + h) * p + min_row_bytes];
            for x in 0..w {
                let mask = 0x80u8 >> (x & 7);
                let and_bit = (and_row[x >> 3] & mask) != 0;
                let xor_bit = (xor_row[x >> 3] & mask) != 0;
                let dst = (y * w + x) * 4;
                let px: [u8; 4] = match (and_bit, xor_bit) {
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255, 255, 255, 255],
                    (true, false) => [0, 0, 0, 0],
                    (true, true) => [255, 255, 255, 255],
                };
                out_bgra[dst..dst + 4].copy_from_slice(&px);
            }
        }
        return Some((w as u32, h as u32));
    }

    let h = height as usize;
    if w > 512 || h > 512 || p < w.saturating_mul(4) || raw.len() < p.saturating_mul(h) {
        return None;
    }

    if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
        out_bgra.resize(w * h * 4, 0);
        for y in 0..h {
            let src_row = &raw[y * p..y * p + w * 4];
            let dst_row = &mut out_bgra[y * w * 4..(y + 1) * w * 4];
            dst_row.copy_from_slice(src_row);
        }
        return Some((w as u32, h as u32));
    }

    if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
        out_bgra.resize(w * h * 4, 0);
        for y in 0..h {
            let src_row = &raw[y * p..y * p + w * 4];
            let dst_row = &mut out_bgra[y * w * 4..(y + 1) * w * 4];
            for (sp, dp) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                if sp[3] == 0 {
                    dp[0] = sp[0];
                    dp[1] = sp[1];
                    dp[2] = sp[2];
                    dp[3] = 255;
                } else if sp[0] == 0 && sp[1] == 0 && sp[2] == 0 {
                    dp.copy_from_slice(&[0, 0, 0, 0]);
                } else {
                    dp[0] = sp[0];
                    dp[1] = sp[1];
                    dp[2] = sp[2];
                    dp[3] = 255;
                }
            }
        }
        return Some((w as u32, h as u32));
    }

    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveCursorSource {
    None,
    Dxgi,
    Win32,
}

impl ActiveCursorSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Dxgi => "dxgi",
            Self::Win32 => "win32",
        }
    }
}

fn pointer_shape_type_name(shape_type: u32) -> &'static str {
    if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        "MONOCHROME"
    } else if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
        "COLOR"
    } else if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
        "MASKED_COLOR"
    } else {
        "UNKNOWN"
    }
}

/// Maps a Win32 screen-space cursor hotspot `(pt_x, pt_y)` into source capture coordinates
/// (`0..src_w, 0..src_h`) relative to `output_rect`, subtracting `(hotspot_x, hotspot_y)` so the
/// returned `(x, y)` is the top-left corner of the cursor bitmap.
/// Returns `None` if the cursor lies outside `output_rect`.
fn map_win32_cursor_pos(
    pt_x: i32,
    pt_y: i32,
    hotspot_x: i32,
    hotspot_y: i32,
    output_rect: RECT,
    src_w: u32,
    src_h: u32,
) -> Option<(i32, i32)> {
    let mon_w = output_rect.right - output_rect.left;
    let mon_h = output_rect.bottom - output_rect.top;
    if mon_w <= 0 || mon_h <= 0 || src_w == 0 || src_h == 0 {
        return None;
    }
    if pt_x < output_rect.left
        || pt_x >= output_rect.right
        || pt_y < output_rect.top
        || pt_y >= output_rect.bottom
    {
        return None;
    }
    let rel_x = (pt_x - output_rect.left) as f64;
    let rel_y = (pt_y - output_rect.top) as f64;
    let mapped_x = if mon_w as u32 == src_w {
        rel_x as i32
    } else {
        (rel_x * (src_w as f64) / (mon_w as f64)).round() as i32
    };
    let mapped_y = if mon_h as u32 == src_h {
        rel_y as i32
    } else {
        (rel_y * (src_h as f64) / (mon_h as f64)).round() as i32
    };
    Some((mapped_x - hotspot_x, mapped_y - hotspot_y))
}

/// Extracts a 32-bit top-down `BGRA8` bitmap and `(width, height, hotspot_x, hotspot_y)` from a
/// Win32 `HCURSOR` using `GetIconInfo` + `GetDIBits` (releasing all GDI handles cleanly).
fn extract_win32_cursor_bgra(
    hcursor: HCURSOR,
    out_bgra: &mut Vec<u8>,
) -> Option<(u32, u32, i32, i32)> {
    if hcursor.is_invalid() || hcursor.0.is_null() {
        return None;
    }
    let mut icon_info = ICONINFO::default();
    if unsafe { GetIconInfo(hcursor.into(), &mut icon_info) }.is_err() {
        return None;
    }

    // RAII guard guarantees both GDI bitmaps returned by GetIconInfo are ALWAYS freed.
    struct IconBitmapsGuard(HBITMAP, HBITMAP);
    impl Drop for IconBitmapsGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_invalid() && !self.0.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(self.0.0));
                }
                if !self.1.is_invalid() && !self.1.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(self.1.0));
                }
            }
        }
    }
    let _bmp_guard = IconBitmapsGuard(icon_info.hbmColor, icon_info.hbmMask);

    let hotspot_x = icon_info.xHotspot as i32;
    let hotspot_y = icon_info.yHotspot as i32;

    let hdc = unsafe { CreateCompatibleDC(None) };
    if hdc.is_invalid() {
        return None;
    }
    struct DcGuard(windows::Win32::Graphics::Gdi::HDC);
    impl Drop for DcGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
    let _dc_guard = DcGuard(hdc);

    let has_color = !icon_info.hbmColor.is_invalid() && !icon_info.hbmColor.0.is_null();
    let has_mask = !icon_info.hbmMask.is_invalid() && !icon_info.hbmMask.0.is_null();

    if has_color {
        let mut bmp = BITMAP::default();
        let got = unsafe {
            GetObjectW(
                HGDIOBJ(icon_info.hbmColor.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bmp as *mut BITMAP as *mut core::ffi::c_void),
            )
        };
        if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight == 0 {
            return None;
        }
        let w = bmp.bmWidth as u32;
        let h = bmp.bmHeight.unsigned_abs();
        if w > 512 || h > 512 {
            return None;
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        out_bgra.resize((w * h * 4) as usize, 0);
        let lines = unsafe {
            GetDIBits(
                hdc,
                icon_info.hbmColor,
                0,
                h,
                Some(out_bgra.as_mut_ptr() as *mut core::ffi::c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if lines == 0 {
            return None;
        }

        // If the cursor has no per-pixel alpha (all alpha bytes are 0), apply the AND mask from
        // `hbmMask` so background pixels stay transparent and cursor pixels become opaque.
        let any_alpha = out_bgra.chunks_exact(4).any(|px| px[3] != 0);
        if !any_alpha && has_mask {
            let mut mask_bgra = vec![0u8; (w * h * 4) as usize];
            let mlines = unsafe {
                GetDIBits(
                    hdc,
                    icon_info.hbmMask,
                    0,
                    h,
                    Some(mask_bgra.as_mut_ptr() as *mut core::ffi::c_void),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            };
            if mlines > 0 {
                for (px, mpx) in out_bgra.chunks_exact_mut(4).zip(mask_bgra.chunks_exact(4)) {
                    let mask_transparent = mpx[0] > 127;
                    if mask_transparent {
                        if px[0] == 0 && px[1] == 0 && px[2] == 0 {
                            px[3] = 0;
                        } else {
                            px[3] = 255;
                        }
                    } else {
                        px[3] = 255;
                    }
                }
            } else {
                for px in out_bgra.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }
        return Some((w, h, hotspot_x, hotspot_y));
    }

    if has_mask {
        let mut bmp = BITMAP::default();
        let got = unsafe {
            GetObjectW(
                HGDIOBJ(icon_info.hbmMask.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bmp as *mut BITMAP as *mut core::ffi::c_void),
            )
        };
        if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight.unsigned_abs() < 2 {
            return None;
        }
        let w = bmp.bmWidth as u32;
        let total_h = bmp.bmHeight.unsigned_abs();
        let h = total_h / 2;
        if w > 512 || h == 0 || h > 512 {
            return None;
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(total_h as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut full_mask = vec![0u8; (w * total_h * 4) as usize];
        let lines = unsafe {
            GetDIBits(
                hdc,
                icon_info.hbmMask,
                0,
                total_h,
                Some(full_mask.as_mut_ptr() as *mut core::ffi::c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if lines == 0 {
            return None;
        }
        out_bgra.resize((w * h * 4) as usize, 0);
        let half_bytes = (w * h * 4) as usize;
        for i in 0..(w * h) as usize {
            let and_on = full_mask[i * 4] > 127;
            let xor_on = full_mask[half_bytes + i * 4] > 127;
            let px: [u8; 4] = match (and_on, xor_on) {
                (false, false) => [0, 0, 0, 255],
                (false, true) => [255, 255, 255, 255],
                (true, false) => [0, 0, 0, 0],
                (true, true) => [255, 255, 255, 255],
            };
            out_bgra[i * 4..i * 4 + 4].copy_from_slice(&px);
        }
        return Some((w, h, hotspot_x, hotspot_y));
    }

    None
}

/// Persistent DXGI + Win32 fallback hardware pointer state & tiny VRAM texture (reused across
/// frames with zero per-frame heap allocations).
struct DxgiPointerState {
    capture_cursor: bool,
    // DXGI-reported pointer state
    dxgi_visible: bool,
    dxgi_x: i32,
    dxgi_y: i32,
    dxgi_width: u32,
    dxgi_height: u32,
    dxgi_texture: Option<ID3D11Texture2D>,
    dxgi_tex_w: u32,
    dxgi_tex_h: u32,
    // Win32 GetCursorInfo fallback state (used in fullscreen games where DXGI reports
    // PointerPosition.Visible == false or empty PointerShapeBufferSize)
    win32_visible: bool,
    win32_x: i32,
    win32_y: i32,
    win32_width: u32,
    win32_height: u32,
    win32_hotspot_x: i32,
    win32_hotspot_y: i32,
    win32_cached_hcursor: usize,
    win32_texture: Option<ID3D11Texture2D>,
    win32_tex_w: u32,
    win32_tex_h: u32,
    // Shared reusable decode buffers + diagnostics
    raw_buf: Vec<u8>,
    bgra_buf: Vec<u8>,
    active_source: ActiveCursorSource,
    drawn_frames: u64,
    logged_first_shape: bool,
    logged_first_shape_err: bool,
    last_diag_log: Option<Instant>,
    last_diag_summary: (ActiveCursorSource, bool, bool),
}

impl DxgiPointerState {
    fn new(capture_cursor: bool) -> Self {
        Self {
            capture_cursor,
            dxgi_visible: false,
            dxgi_x: 0,
            dxgi_y: 0,
            dxgi_width: 0,
            dxgi_height: 0,
            dxgi_texture: None,
            dxgi_tex_w: 0,
            dxgi_tex_h: 0,
            win32_visible: false,
            win32_x: 0,
            win32_y: 0,
            win32_width: 0,
            win32_height: 0,
            win32_hotspot_x: 0,
            win32_hotspot_y: 0,
            win32_cached_hcursor: 0,
            win32_texture: None,
            win32_tex_w: 0,
            win32_tex_h: 0,
            raw_buf: Vec::new(),
            bgra_buf: Vec::new(),
            active_source: ActiveCursorSource::None,
            drawn_frames: 0,
            logged_first_shape: false,
            logged_first_shape_err: false,
            last_diag_log: None,
            last_diag_summary: (ActiveCursorSource::None, false, false),
        }
    }

    fn reset_after_duplication_loss(&mut self) {
        // Preserve already-decoded DXGI & Win32 cursor textures so a fullscreen mode switch
        // (e.g. CS2 launch / Alt-Tab) never wipes the default arrow shape when DXGI doesn't
        // re-send `PointerShapeBufferSize > 0`.
        self.dxgi_visible = false;
        self.win32_visible = false;
    }

    fn dxgi_has_shape(&self) -> bool {
        self.dxgi_texture.is_some() && self.dxgi_width > 0 && self.dxgi_height > 0
    }

    fn win32_has_shape(&self) -> bool {
        self.win32_texture.is_some() && self.win32_width > 0 && self.win32_height > 0
    }

    fn has_shape(&self) -> bool {
        self.dxgi_has_shape() || self.win32_has_shape()
    }

    fn active_source_label(&self) -> &'static str {
        self.active_source.as_str()
    }

    fn take_drawn_frames(&mut self) -> u64 {
        let n = self.drawn_frames;
        self.drawn_frames = 0;
        n
    }

    fn update_from_frame(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        dup: &IDXGIOutputDuplication,
        frame_info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> bool {
        if !self.capture_cursor {
            return false;
        }
        let mut changed = false;

        if frame_info.LastMouseUpdateTime != 0 {
            let new_vis = frame_info.PointerPosition.Visible.as_bool();
            let new_x = frame_info.PointerPosition.Position.x;
            let new_y = frame_info.PointerPosition.Position.y;
            if new_vis != self.dxgi_visible
                || (new_vis && (new_x != self.dxgi_x || new_y != self.dxgi_y))
            {
                changed = true;
            }
            self.dxgi_visible = new_vis;
            if new_vis {
                self.dxgi_x = new_x;
                self.dxgi_y = new_y;
            }
        }

        let mut shape_bytes = frame_info.PointerShapeBufferSize as usize;
        if shape_bytes > 0 && shape_bytes <= 4 * 1024 * 1024 {
            if self.raw_buf.len() < shape_bytes {
                self.raw_buf.resize(shape_bytes, 0);
            }
            let mut required: u32 = 0;
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let mut res = unsafe {
                dup.GetFramePointerShape(
                    shape_bytes as u32,
                    self.raw_buf.as_mut_ptr() as *mut core::ffi::c_void,
                    &mut required,
                    &mut shape_info,
                )
            };
            // Retry once if DXGI asks for a larger buffer (`DXGI_ERROR_MORE_DATA`).
            if let Err(ref err) = res {
                if err.code() == DXGI_ERROR_MORE_DATA
                    && required > 0
                    && (required as usize) <= 4 * 1024 * 1024
                {
                    shape_bytes = required as usize;
                    if self.raw_buf.len() < shape_bytes {
                        self.raw_buf.resize(shape_bytes, 0);
                    }
                    res = unsafe {
                        dup.GetFramePointerShape(
                            shape_bytes as u32,
                            self.raw_buf.as_mut_ptr() as *mut core::ffi::c_void,
                            &mut required,
                            &mut shape_info,
                        )
                    };
                }
            }
            match res {
                Ok(()) => {
                    let actual_len = (required as usize).min(self.raw_buf.len());
                    if let Some((dw, dh)) = decode_dxgi_pointer_shape_to_bgra(
                        shape_info.Type,
                        shape_info.Width,
                        shape_info.Height,
                        shape_info.Pitch,
                        &self.raw_buf[..actual_len],
                        &mut self.bgra_buf,
                    ) {
                        if Self::upload_cursor_texture(
                            device,
                            context,
                            &mut self.dxgi_texture,
                            &mut self.dxgi_tex_w,
                            &mut self.dxgi_tex_h,
                            &self.bgra_buf,
                            dw,
                            dh,
                        ) {
                            self.dxgi_width = dw;
                            self.dxgi_height = dh;
                            changed = true;
                            if !self.logged_first_shape {
                                self.logged_first_shape = true;
                                info!(
                                    cursor_src = "dxgi",
                                    pointer_visible = self.dxgi_visible,
                                    x = self.dxgi_x,
                                    y = self.dxgi_y,
                                    shape_bytes,
                                    shape_type = pointer_shape_type_name(shape_info.Type),
                                    width = dw,
                                    height = dh,
                                    pitch = shape_info.Pitch,
                                    "DXGI first pointer shape acquired"
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    if !self.logged_first_shape_err {
                        self.logged_first_shape_err = true;
                        warn!(
                            hresult = format_args!("0x{:08X}", err.code().0 as u32),
                            shape_bytes,
                            required,
                            "DXGI GetFramePointerShape failed (will use Win32 cursor fallback)"
                        );
                    }
                }
            }
        }

        changed
    }

    /// Polls Win32 `GetCursorInfo` + `GetCursorPos` whenever DXGI reports `Visible == false` or
    /// has no shape (common in CS2 fullscreen 4:3). Returns `true` if cursor state changed.
    fn poll_win32_fallback(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        output_rect: RECT,
        src_w: u32,
        src_h: u32,
    ) -> bool {
        if !self.capture_cursor {
            return false;
        }
        // When DXGI already reports a visible cursor with a valid bitmap, prefer DXGI directly.
        if self.dxgi_visible && self.dxgi_has_shape() {
            self.active_source = ActiveCursorSource::Dxgi;
            self.maybe_log_cursor_diag();
            return false;
        }

        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        let ok = unsafe { GetCursorInfo(&mut ci) }.is_ok();
        let showing = ok && (ci.flags.0 & CURSOR_SHOWING.0) != 0 && !ci.hCursor.is_invalid();
        if !showing {
            let was_vis = self.win32_visible;
            self.win32_visible = false;
            self.active_source = ActiveCursorSource::None;
            self.maybe_log_cursor_diag();
            return was_vis;
        }

        let hcursor_raw = ci.hCursor.0 as usize;
        let mut shape_changed = false;
        if hcursor_raw != self.win32_cached_hcursor || !self.win32_has_shape() {
            if let Some((w, h, hx, hy)) = extract_win32_cursor_bgra(ci.hCursor, &mut self.bgra_buf)
            {
                if Self::upload_cursor_texture(
                    device,
                    context,
                    &mut self.win32_texture,
                    &mut self.win32_tex_w,
                    &mut self.win32_tex_h,
                    &self.bgra_buf,
                    w,
                    h,
                ) {
                    self.win32_width = w;
                    self.win32_height = h;
                    self.win32_hotspot_x = hx;
                    self.win32_hotspot_y = hy;
                    self.win32_cached_hcursor = hcursor_raw;
                    shape_changed = true;
                }
            }
        }

        if !self.win32_has_shape() {
            self.win32_visible = false;
            self.active_source = ActiveCursorSource::None;
            self.maybe_log_cursor_diag();
            return false;
        }

        // Prefer GetCursorPos for latest live screen coordinates, falling back to ci.ptScreenPos.
        let mut live_pt = ci.ptScreenPos;
        let _ = unsafe { GetCursorPos(&mut live_pt) };

        let Some((nx, ny)) = map_win32_cursor_pos(
            live_pt.x,
            live_pt.y,
            self.win32_hotspot_x,
            self.win32_hotspot_y,
            output_rect,
            src_w,
            src_h,
        ) else {
            let was_vis = self.win32_visible;
            self.win32_visible = false;
            self.active_source = ActiveCursorSource::None;
            self.maybe_log_cursor_diag();
            return was_vis;
        };

        let moved = !self.win32_visible || nx != self.win32_x || ny != self.win32_y;
        self.win32_visible = true;
        self.win32_x = nx;
        self.win32_y = ny;
        self.active_source = ActiveCursorSource::Win32;
        self.maybe_log_cursor_diag();
        shape_changed || moved
    }

    fn maybe_log_cursor_diag(&mut self) {
        let summary = (self.active_source, self.dxgi_visible, self.has_shape());
        let state_changed = summary != self.last_diag_summary;
        let due = self
            .last_diag_log
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
        if state_changed && due {
            self.last_diag_log = Some(Instant::now());
            self.last_diag_summary = summary;
            let (x, y, w, h) = match self.active_source {
                ActiveCursorSource::Dxgi => {
                    (self.dxgi_x, self.dxgi_y, self.dxgi_width, self.dxgi_height)
                }
                ActiveCursorSource::Win32 => (
                    self.win32_x,
                    self.win32_y,
                    self.win32_width,
                    self.win32_height,
                ),
                ActiveCursorSource::None => (0, 0, 0, 0),
            };
            info!(
                cursor_src = self.active_source.as_str(),
                dxgi_visible = self.dxgi_visible,
                dxgi_shape = self.dxgi_has_shape(),
                win32_visible = self.win32_visible,
                win32_shape = self.win32_has_shape(),
                x,
                y,
                w,
                h,
                "DXGI cursor diagnostics state changed"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_cursor_texture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture_slot: &mut Option<ID3D11Texture2D>,
        tex_w: &mut u32,
        tex_h: &mut u32,
        bgra_buf: &[u8],
        w: u32,
        h: u32,
    ) -> bool {
        let alloc_w = w.max(2);
        let alloc_h = h.max(2);
        if texture_slot.is_none() || *tex_w != alloc_w || *tex_h != alloc_h {
            match create_frame_texture(device, alloc_w, alloc_h, DXGI_FORMAT_B8G8R8A8_UNORM) {
                Ok(tex) => {
                    *texture_slot = Some(tex);
                    *tex_w = alloc_w;
                    *tex_h = alloc_h;
                }
                Err(err) => {
                    debug!(error = %err, w, h, "Failed to allocate cursor VRAM texture");
                    return false;
                }
            }
        }
        let Some(ref tex) = *texture_slot else {
            return false;
        };
        let row_pitch = w * 4;
        if bgra_buf.len() < (row_pitch as usize) * (h as usize) {
            return false;
        }
        let dst_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h,
            back: 1,
        };
        unsafe {
            context.UpdateSubresource(
                tex,
                0,
                Some(&dst_box),
                bgra_buf.as_ptr() as *const core::ffi::c_void,
                row_pitch,
                0,
            );
        }
        true
    }

    fn overlay(&mut self, src_width: u32, src_height: u32) -> Option<CursorOverlay<'_>> {
        if !self.capture_cursor {
            self.active_source = ActiveCursorSource::None;
            return None;
        }
        if self.dxgi_visible && self.dxgi_has_shape() {
            let tex = self.dxgi_texture.as_ref()?;
            self.active_source = ActiveCursorSource::Dxgi;
            self.drawn_frames = self.drawn_frames.saturating_add(1);
            return Some(CursorOverlay {
                texture: tex,
                x: self.dxgi_x,
                y: self.dxgi_y,
                width: self.dxgi_width,
                height: self.dxgi_height,
                src_width,
                src_height,
            });
        }
        if self.win32_visible && self.win32_has_shape() {
            let tex = self.win32_texture.as_ref()?;
            self.active_source = ActiveCursorSource::Win32;
            self.drawn_frames = self.drawn_frames.saturating_add(1);
            return Some(CursorOverlay {
                texture: tex,
                x: self.win32_x,
                y: self.win32_y,
                width: self.win32_width,
                height: self.win32_height,
                src_width,
                src_height,
            });
        }
        self.active_source = ActiveCursorSource::None;
        None
    }
}

// ── Fallback Backend: DXGI Desktop Duplication ───────────────────────────────────────────────────

struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: Option<IDXGIOutputDuplication>,
    /// Preserves the originally selected monitor output (e.g. `\\.\DISPLAY1`) across transient
    /// `DXGI_ERROR_ACCESS_LOST` / fullscreen resolution switches so capture never jumps to `DISPLAY2`.
    preferred_output_name: Option<String>,
    /// Desktop coordinates (`rcMonitor`) of the active DXGI output for Win32 cursor mapping.
    output_rect: RECT,
    /// Persistent GPU-side VRAM texture holding the most recent acquired frame (zero CPU access).
    frame_texture: ID3D11Texture2D,
    pointer: DxgiPointerState,
    has_frame: bool,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    last_reinit_attempt: Option<Instant>,
    last_access_lost: Option<Instant>,
    recent_access_lost: VecDeque<Instant>,
    in_access_lost_storm: bool,
    storm_started_at: Option<Instant>,
    storm_suppressed_events: u64,
    storm_backoff: Duration,
    consecutive_clean_frames: u32,
    reinit_attempts: u32,
    consecutive_reinit_failures: u32,
    last_error_code: u32,
    last_error_reason: &'static str,
    immediate_wgc_fallback: bool,
    access_lost_events: u64,
    awaiting_first_frame_after_reinit: bool,
}

impl DxgiCapturer {
    fn new(device: ID3D11Device, context: ID3D11DeviceContext, capture_cursor: bool) -> Result<Self> {
        let (duplication, width, height, format, output_name, output_rect) =
            Self::create_duplication(&device, None, true, false)?;
        let frame_texture = create_frame_texture(&device, width, height, format)?;

        info!(
            backend = "DXGI",
            device = %output_name,
            src_width = width,
            src_height = height,
            format = format.0,
            capture_cursor,
            dxgi_policy = "universal-dup1-hold-dxgi",
            "DXGI Desktop Duplication initialized on primary monitor"
        );

        Ok(Self {
            device,
            context,
            duplication: Some(duplication),
            preferred_output_name: Some(output_name),
            output_rect,
            frame_texture,
            pointer: DxgiPointerState::new(capture_cursor),
            has_frame: false,
            width,
            height,
            format,
            last_reinit_attempt: None,
            last_access_lost: None,
            recent_access_lost: VecDeque::with_capacity(12),
            in_access_lost_storm: false,
            storm_started_at: None,
            storm_suppressed_events: 0,
            storm_backoff: Duration::from_millis(250),
            consecutive_clean_frames: 0,
            reinit_attempts: 0,
            consecutive_reinit_failures: 0,
            last_error_code: 0,
            last_error_reason: "",
            immediate_wgc_fallback: false,
            access_lost_events: 0,
            awaiting_first_frame_after_reinit: false,
        })
    }

    fn new_deferred(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        capture_cursor: bool,
    ) -> Result<Self> {
        let (width, height) = primary_monitor_dimensions();
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        let frame_texture = create_frame_texture(&device, width, height, format)?;
        Ok(Self {
            device,
            context,
            duplication: None,
            preferred_output_name: None,
            output_rect: RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            },
            frame_texture,
            pointer: DxgiPointerState::new(capture_cursor),
            has_frame: false,
            width,
            height,
            format,
            last_reinit_attempt: None,
            last_access_lost: None,
            recent_access_lost: VecDeque::with_capacity(12),
            in_access_lost_storm: false,
            storm_started_at: None,
            storm_suppressed_events: 0,
            storm_backoff: Duration::from_millis(250),
            consecutive_clean_frames: 0,
            reinit_attempts: 0,
            consecutive_reinit_failures: 0,
            last_error_code: 0,
            last_error_reason: "",
            immediate_wgc_fallback: false,
            access_lost_events: 0,
            awaiting_first_frame_after_reinit: true,
        })
    }

    fn take_access_lost_events(&mut self) -> u64 {
        let count = self.access_lost_events;
        self.access_lost_events = 0;
        count
    }

    fn wgc_fallback_trigger(&self) -> Option<(&'static str, u32)> {
        if is_dxgi_ready_for_wgc_fallback(
            self.in_access_lost_storm,
            self.recent_access_lost.len(),
            self.storm_started_at.map(|t| t.elapsed()),
            self.consecutive_clean_frames,
            self.immediate_wgc_fallback,
            self.last_access_lost
                .or(self.last_reinit_attempt)
                .map(|t| t.elapsed()),
        ) {
            let reason = if !self.last_error_reason.is_empty() {
                self.last_error_reason
            } else {
                "sustained_dxgi_access_lost_storm"
            };
            Some((reason, self.last_error_code))
        } else {
            None
        }
    }

    fn maybe_exit_storm(&mut self) {
        let recovered_by_frames = self.consecutive_clean_frames >= STORM_EXIT_CLEAN_FRAMES;
        let recovered_by_time = self
            .last_access_lost
            .is_some_and(|t| t.elapsed() >= STORM_EXIT_QUIET_DURATION);
        if self.in_access_lost_storm && (recovered_by_frames || recovered_by_time) {
            info!(
                backend = "DXGI",
                suppressed_events = self.storm_suppressed_events,
                clean_frames = self.consecutive_clean_frames,
                src_width = self.width,
                src_height = self.height,
                format = self.format.0,
                "Exited DXGI_ERROR_ACCESS_LOST storm — stable capture restored"
            );
            self.in_access_lost_storm = false;
            self.storm_started_at = None;
            self.storm_suppressed_events = 0;
            self.storm_backoff = Duration::from_millis(250);
            self.immediate_wgc_fallback = false;
            self.recent_access_lost.clear();
        } else if recovered_by_frames && recovered_by_time && !self.recent_access_lost.is_empty() {
            self.recent_access_lost.clear();
        }
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<CaptureOutcome<'_>> {
        if self.duplication.is_none() {
            let active_backoff = dxgi_reinit_backoff(
                self.reinit_attempts,
                self.in_access_lost_storm,
                self.storm_backoff,
            );
            if let Some(last) = self.last_reinit_attempt {
                if last.elapsed() < active_backoff {
                    return Ok(CaptureOutcome::Reinitializing);
                }
            }
            if !self.try_reinitialize_nonblocking() {
                return Ok(CaptureOutcome::Reinitializing);
            }
        }

        let mut cursor_only_skipped: u32 = 0;
        let mut cursor_changed_any = false;

        for attempt in 0..3u32 {
            let wait_ms = if attempt == 0 { timeout_ms } else { 0 };
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;

            let acquire_res = {
                let Some(dup) = self.duplication.as_ref() else {
                    return Ok(CaptureOutcome::Reinitializing);
                };
                unsafe { dup.AcquireNextFrame(wait_ms, &mut frame_info, &mut resource) }
            };

            match acquire_res {
                Ok(()) => {
                    let pointer_changed = if let Some(dup) = self.duplication.as_ref() {
                        self.pointer
                            .update_from_frame(&self.device, &self.context, dup, &frame_info)
                    } else {
                        false
                    };
                    if pointer_changed {
                        cursor_changed_any = true;
                    }

                    // Per DXGI Desktop Duplication spec: `LastPresentTime == 0` means no new
                    // desktop image was presented (cursor-only / metadata update or unpresented
                    // first frame right after mode switch). Never CopyResource an unpresented
                    // surface — release the COM resource first, then ReleaseFrame().
                    if frame_info.LastPresentTime == 0 {
                        drop(resource);
                        let release_res = {
                            let Some(dup) = self.duplication.as_ref() else {
                                return Ok(CaptureOutcome::Reinitializing);
                            };
                            unsafe { dup.ReleaseFrame() }
                        };
                        if let Err(release_err) = release_res {
                            self.invalidate_duplication(
                                release_err.code(),
                                "release_frame_after_cursor_only",
                            );
                            return Ok(CaptureOutcome::Reinitializing);
                        }

                        if self.has_frame {
                            cursor_only_skipped += 1;
                            continue;
                        }
                        return Ok(CaptureOutcome::Timeout { cached: None });
                    }

                    let copy_result = (|| -> Result<bool> {
                        let res =
                            resource.context("AcquireNextFrame succeeded with null resource")?;
                        let desktop_tex: ID3D11Texture2D = res
                            .cast()
                            .context("Failed to cast IDXGIResource to ID3D11Texture2D")?;

                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                        unsafe { desktop_tex.GetDesc(&mut desc) };

                        if desc.Width < 2 || desc.Height < 2 {
                            return Ok(false);
                        }

                        if desc.Width != self.width
                            || desc.Height != self.height
                            || desc.Format != self.format
                        {
                            info!(
                                backend = "DXGI",
                                old_w = self.width,
                                old_h = self.height,
                                old_format = self.format.0,
                                new_w = desc.Width,
                                new_h = desc.Height,
                                format = desc.Format.0,
                                "Reinitializing capture/encoder: reason=dxgi_surface_resize, src_res={}x{} -> {}x{}, hresult=0x00000000",
                                self.width,
                                self.height,
                                desc.Width,
                                desc.Height
                            );
                            // Flush without ClearState() — calling ClearState() on the shared D3D11
                            // immediate context wipes active NVIDIA NVENC MFT pipeline state!
                            unsafe {
                                self.context.Flush();
                            }
                            self.frame_texture = create_frame_texture(
                                &self.device,
                                desc.Width,
                                desc.Height,
                                desc.Format,
                            )?;
                            self.width = desc.Width;
                            self.height = desc.Height;
                            self.format = desc.Format;
                        }

                        unsafe {
                            // Do NOT call `context.Flush()` on every hot-path frame before
                            // `ReleaseFrame()` — flushing WDDM 60+ times/sec stalls fullscreen
                            // game rendering (CS2). `GpuConverter::convert` already issues the
                            // single cross-thread flush after `VideoProcessorBlt`, and we still
                            // flush on resize, reinit, backend switch, and stop().
                            self.context.CopyResource(&self.frame_texture, &desktop_tex);
                        }
                        self.has_frame = true;

                        if self.awaiting_first_frame_after_reinit {
                            self.awaiting_first_frame_after_reinit = false;
                            if self.in_access_lost_storm {
                                debug!(
                                    backend = "DXGI",
                                    src_width = self.width,
                                    src_height = self.height,
                                    format = self.format.0,
                                    "Capture resumed with live frame during storm"
                                );
                            } else {
                                info!(
                                    backend = "DXGI",
                                    src_width = self.width,
                                    src_height = self.height,
                                    format = self.format.0,
                                    "Capture resumed with live frame after mode switch"
                                );
                            }
                        }

                        Ok(true)
                    })();

                    // `desktop_tex` and `resource` have now been dropped; always release the
                    // acquired DXGI frame, and invalidate duplication on ANY ReleaseFrame error
                    // so we never call AcquireNextFrame on a stuck duplication.
                    let release_res = {
                        let Some(dup) = self.duplication.as_ref() else {
                            return Ok(CaptureOutcome::Reinitializing);
                        };
                        unsafe { dup.ReleaseFrame() }
                    };
                    if let Err(release_err) = release_res {
                        self.invalidate_duplication(
                            release_err.code(),
                            "release_frame_error",
                        );
                        return Ok(CaptureOutcome::Reinitializing);
                    }

                    match copy_result {
                        Ok(true) => {
                            self.consecutive_clean_frames =
                                self.consecutive_clean_frames.saturating_add(1);
                            self.maybe_exit_storm();
                            // If DXGI reported Visible==false or no shape (common in CS2 fullscreen),
                            // poll Win32 GetCursorInfo so the cursor still composites cleanly!
                            let _ = self.pointer.poll_win32_fallback(
                                &self.device,
                                &self.context,
                                self.output_rect,
                                self.width,
                                self.height,
                            );
                            let cursor = self.pointer.overlay(self.width, self.height);
                            return Ok(CaptureOutcome::NewFrame {
                                texture: &self.frame_texture,
                                cursor,
                                cursor_only_skipped,
                            });
                        }
                        Ok(false) => {
                            return Ok(CaptureOutcome::Timeout {
                                cached: self.has_frame.then_some(&self.frame_texture),
                            });
                        }
                        Err(copy_err) => {
                            let hr = copy_err
                                .chain()
                                .find_map(|c| c.downcast_ref::<windows::core::Error>())
                                .map(|e| e.code())
                                .unwrap_or(E_FAIL);
                            self.invalidate_duplication(hr, "dxgi_copy_resource_failed");
                            return Ok(CaptureOutcome::Reinitializing);
                        }
                    }
                }
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    self.consecutive_clean_frames =
                        self.consecutive_clean_frames.saturating_add(1);
                    self.maybe_exit_storm();
                    if self.has_frame
                        && self.pointer.poll_win32_fallback(
                            &self.device,
                            &self.context,
                            self.output_rect,
                            self.width,
                            self.height,
                        )
                    {
                        cursor_changed_any = true;
                    }
                    if cursor_changed_any && self.has_frame {
                        let cursor = self.pointer.overlay(self.width, self.height);
                        return Ok(CaptureOutcome::NewFrame {
                            texture: &self.frame_texture,
                            cursor,
                            cursor_only_skipped,
                        });
                    }
                    if cursor_only_skipped > 0 {
                        return Ok(CaptureOutcome::CursorOnly {
                            cached: self.has_frame.then_some(&self.frame_texture),
                            cursor_only_skipped,
                        });
                    }
                    debug!("DXGI_ERROR_WAIT_TIMEOUT (static screen)");
                    return Ok(CaptureOutcome::Timeout {
                        cached: self.has_frame.then_some(&self.frame_texture),
                    });
                }
                Err(err) if is_access_lost_error(err.code()) => {
                    self.invalidate_duplication(
                        err.code(),
                        "dxgi_access_lost_acquire",
                    );
                    return Ok(CaptureOutcome::Reinitializing);
                }
                Err(err) => {
                    self.invalidate_duplication(
                        err.code(),
                        "dxgi_unexpected_acquire_error",
                    );
                    return Ok(CaptureOutcome::Reinitializing);
                }
            }
        }

        if cursor_changed_any && self.has_frame {
            let cursor = self.pointer.overlay(self.width, self.height);
            return Ok(CaptureOutcome::NewFrame {
                texture: &self.frame_texture,
                cursor,
                cursor_only_skipped,
            });
        }
        Ok(CaptureOutcome::CursorOnly {
            cached: self.has_frame.then_some(&self.frame_texture),
            cursor_only_skipped,
        })
    }

    fn invalidate_duplication(&mut self, code: windows::core::HRESULT, reason: &'static str) {
        let now = Instant::now();
        let rapid_repeat = self
            .last_access_lost
            .is_some_and(|prev| now.duration_since(prev) < Duration::from_millis(500));
        self.last_access_lost = Some(now);
        self.access_lost_events = self.access_lost_events.saturating_add(1);
        self.last_error_code = code.0 as u32;
        self.last_error_reason = reason;

        while let Some(&front) = self.recent_access_lost.front() {
            if now.duration_since(front) > ACCESS_LOST_STORM_WINDOW {
                self.recent_access_lost.pop_front();
            } else {
                break;
            }
        }
        self.recent_access_lost.push_back(now);

        if self.recent_access_lost.len() >= ACCESS_LOST_STORM_THRESHOLD {
            if !self.in_access_lost_storm {
                self.in_access_lost_storm = true;
                self.storm_started_at = Some(now);
                self.storm_suppressed_events = 0;
                self.storm_backoff = Duration::from_millis(250);
                warn!(
                    code = format_args!("0x{:08X}", code.0 as u32),
                    events_in_5s = self.recent_access_lost.len(),
                    backoff_ms = self.storm_backoff.as_millis(),
                    prev_width = self.width,
                    prev_height = self.height,
                    prev_format = self.format.0,
                    "Entering DXGI_ERROR_ACCESS_LOST storm (>= {} events in 5s); applying safe DXGI backoff before considering WGC fallback",
                    ACCESS_LOST_STORM_THRESHOLD
                );
            } else {
                self.storm_suppressed_events = self.storm_suppressed_events.saturating_add(1);
                let next_ms = (self.storm_backoff.as_millis() as u64 + 50).min(500);
                self.storm_backoff = Duration::from_millis(next_ms);
            }
        }

        let is_device_lost = code == DXGI_ERROR_DEVICE_REMOVED
            || code == DXGI_ERROR_DEVICE_RESET
            || code == DXGI_ERROR_DEVICE_HUNG;
        let is_fatal_dxgi = is_device_lost || code == E_FAIL || code == DXGI_ERROR_UNSUPPORTED;
        if is_fatal_dxgi {
            self.immediate_wgc_fallback = true;
        }
        if is_device_lost {
            self.storm_backoff = self.storm_backoff.max(DEVICE_LOST_REINIT_BACKOFF);
            warn!(
                code = format_args!("0x{:08X}", code.0 as u32),
                prev_width = self.width,
                prev_height = self.height,
                reason,
                "Reinitializing capture/encoder: reason=dxgi_device_lost, src_res={}x{} -> pending, hresult=0x{:08X}",
                self.width,
                self.height,
                code.0 as u32
            );
        } else if !self.in_access_lost_storm {
            warn!(
                code = format_args!("0x{:08X}", code.0 as u32),
                prev_width = self.width,
                prev_height = self.height,
                prev_format = self.format.0,
                reason,
                "Reinitializing capture/encoder: reason={reason}, src_res={}x{} -> pending, hresult=0x{:08X}",
                self.width,
                self.height,
                code.0 as u32
            );
        } else {
            self.storm_suppressed_events = self.storm_suppressed_events.saturating_add(1);
        }

        // Drop stale duplication cleanly and flush queued CopyResource commands (without ClearState).
        // Unified across all GPUs: fast retry on isolated mode switches and 65 ms backoff on rapid repeats.
        self.duplication = None;
        self.pointer.reset_after_duplication_loss();
        unsafe {
            self.context.Flush();
        }
        self.has_frame = false;
        self.consecutive_clean_frames = 0;
        self.reinit_attempts = 0;
        self.awaiting_first_frame_after_reinit = true;
        self.last_reinit_attempt = if self.in_access_lost_storm || rapid_repeat {
            Some(now)
        } else {
            None
        };
    }

    fn try_reinitialize_nonblocking(&mut self) -> bool {
        self.reinit_attempts = self.reinit_attempts.saturating_add(1);
        self.last_reinit_attempt = Some(Instant::now());

        if let Err(removed_err) = unsafe { self.device.GetDeviceRemovedReason() } {
            let hr = removed_err.code().0 as u32;
            self.last_error_code = hr;
            self.last_error_reason = "d3d11_device_removed_reason";
            self.consecutive_reinit_failures = self.consecutive_reinit_failures.saturating_add(1);
            if self.reinit_attempts == 1 || self.reinit_attempts.is_multiple_of(10) {
                warn!(
                    attempt = self.reinit_attempts,
                    hresult = format_args!("0x{hr:08X}"),
                    "Reinitializing capture/encoder: reason=d3d11_device_removed_reason, src_res={}x{} -> pending, hresult=0x{hr:08X}",
                    self.width,
                    self.height,
                );
            }
            return false;
        }

        // Release any leftover duplication and flush pending D3D11 work BEFORE DuplicateOutput.
        if self.duplication.take().is_some() {
            unsafe {
                self.context.Flush();
            }
        }

        // Strictly stay on the original monitor (`\\.\DISPLAY1`) during fullscreen mode switches
        // (`reinit_attempts < 15`); only allow switching to another monitor if the original display
        // stayed absent for many consecutive retries (e.g. physically unplugged).
        let allow_monitor_fallback = self.reinit_attempts >= 15;
        match Self::create_duplication(
            &self.device,
            self.preferred_output_name.as_deref(),
            allow_monitor_fallback,
            self.in_access_lost_storm,
        ) {
            Ok((duplication, new_w, new_h, new_fmt, output_name, output_rect)) => {
                if self.preferred_output_name.is_none() || allow_monitor_fallback {
                    self.preferred_output_name = Some(output_name);
                }
                self.output_rect = output_rect;
                if new_w < 2 || new_h < 2 {
                    warn!(new_w, new_h, "DXGI duplication reported invalid 0x0/tiny surface size; deferring reinit");
                    return false;
                }
                if new_w != self.width || new_h != self.height || new_fmt != self.format {
                    info!(
                        backend = "DXGI",
                        old_w = self.width,
                        old_h = self.height,
                        new_w,
                        new_h,
                        new_format = new_fmt.0,
                        "Reinitializing capture/encoder: reason=dxgi_reinit_resize, src_res={}x{} -> {}x{}, hresult=0x00000000",
                        self.width,
                        self.height,
                        new_w,
                        new_h
                    );
                    // Flush without ClearState() — concurrent NVENC MFT shares this D3D11 context.
                    unsafe {
                        self.context.Flush();
                    }
                    match create_frame_texture(&self.device, new_w, new_h, new_fmt) {
                        Ok(tex) => {
                            self.frame_texture = tex;
                            self.width = new_w;
                            self.height = new_h;
                            self.format = new_fmt;
                        }
                        Err(err) => {
                            warn!(error = %err, "Failed to allocate resized VRAM texture during reinit; will retry");
                            return false;
                        }
                    }
                }
                self.duplication = Some(duplication);
                self.has_frame = false;
                self.awaiting_first_frame_after_reinit = true;
                self.consecutive_reinit_failures = 0;
                self.immediate_wgc_fallback = false;
                if self.in_access_lost_storm {
                    debug!(
                        backend = "DXGI",
                        src_width = self.width,
                        src_height = self.height,
                        format = self.format.0,
                        attempts = self.reinit_attempts,
                        "DXGI Desktop Duplication reinitialized during storm"
                    );
                } else {
                    info!(
                        backend = "DXGI",
                        src_width = self.width,
                        src_height = self.height,
                        format = self.format.0,
                        attempts = self.reinit_attempts,
                        "DXGI Desktop Duplication reinitialized successfully"
                    );
                }
                self.reinit_attempts = 0;
                true
            }
            Err(err) => {
                let hr = err
                    .chain()
                    .find_map(|c| c.downcast_ref::<windows::core::Error>())
                    .map(|e| e.code())
                    .unwrap_or(E_FAIL);
                self.last_error_code = hr.0 as u32;
                self.last_error_reason = "duplicate_output_failed";
                self.consecutive_reinit_failures =
                    self.consecutive_reinit_failures.saturating_add(1);
                if hr == DXGI_ERROR_UNSUPPORTED
                    || hr == E_FAIL
                    || hr == DXGI_ERROR_DEVICE_RESET
                    || hr == DXGI_ERROR_DEVICE_REMOVED
                {
                    self.immediate_wgc_fallback = true;
                }
                // Log once when display becomes unavailable (e.g. Win+L lock screen, Sleep, UAC);
                // stay quiet during extended lockouts and log again upon recovery.
                if !self.in_access_lost_storm && self.reinit_attempts == 1 {
                    warn!(
                        attempt = self.reinit_attempts,
                        hresult = format_args!("0x{:08X}", hr.0 as u32),
                        error = %err,
                        "DXGI Desktop Duplication unavailable (display sleep / lock screen / UAC / mode switch); retrying with backoff"
                    );
                }
                false
            }
        }
    }

    fn create_duplication(
        device: &ID3D11Device,
        preferred_output_name: Option<&str>,
        allow_fallback_to_other: bool,
        quiet_log: bool,
    ) -> Result<(IDXGIOutputDuplication, u32, u32, DXGI_FORMAT, String, RECT)> {
        // NOTE: Do NOT call `OpenInputDesktop` + `SetThreadDesktop` here! Calling
        // `SetThreadDesktop` on a thread that owns WinRT (`RoInitialize`) / COM MTA / D3D11
        // interfaces violates Win32 thread-desktop affinity during fullscreen mode switches and
        // can trigger system hard errors on NVIDIA drivers.

        let dxgi_device: IDXGIDevice = device
            .cast()
            .context("Failed to query IDXGIDevice from ID3D11Device")?;
        let adapter: IDXGIAdapter = unsafe {
            dxgi_device
                .GetAdapter()
                .context("IDXGIDevice::GetAdapter failed")?
        };

        let mut candidates: Vec<(IDXGIOutput, u32, u32, String, bool, RECT)> = Vec::new();

        for idx in 0.. {
            let output = match unsafe { adapter.EnumOutputs(idx) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e).context("IDXGIAdapter::EnumOutputs failed"),
            };
            let desc = unsafe { output.GetDesc().context("IDXGIOutput::GetDesc failed")? };
            let name_len = desc
                .DeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.DeviceName.len());
            let name = String::from_utf16_lossy(&desc.DeviceName[..name_len]);
            let rect = desc.DesktopCoordinates;
            let width = (rect.right - rect.left).max(0) as u32;
            let height = (rect.bottom - rect.top).max(0) as u32;
            let attached = desc.AttachedToDesktop.as_bool();

            if attached && width > 0 && height > 0 {
                let is_primary = rect.left == 0 && rect.top == 0;
                candidates.push((output, width, height, name, is_primary, rect));
            }
        }

        let summary: Vec<(&str, bool)> = candidates
            .iter()
            .map(|(_, _, _, name, is_primary, _)| (name.as_str(), *is_primary))
            .collect();
        let chosen_idx = select_dxgi_output_index(
            &summary,
            preferred_output_name,
            allow_fallback_to_other,
        )
        .ok_or_else(|| {
            if let Some(pref) = preferred_output_name {
                anyhow::anyhow!(
                    "Preferred DXGI monitor '{pref}' temporarily unavailable during mode switch; deferring reinit instead of jumping to another display"
                )
            } else {
                anyhow::anyhow!("No attached DXGI monitor output found on adapter")
            }
        })?;

        let (output, coord_w, coord_h, name, _, output_rect) = candidates.swap_remove(chosen_idx);

        // Universal DXGI duplication strategy for all GPUs (AMD, NVIDIA, Intel):
        // Always try `IDXGIOutput5::DuplicateOutput1` with `[BGRA8, RGBA8, R10G10B10A2]` so
        // exclusive fullscreen games (e.g. CS2 4:3 `mode_format=28`) stay natively on DXGI with
        // live hardware cursor support. On any error (`DXGI_ERROR_UNSUPPORTED`, `E_ACCESSDENIED`,
        // etc.), automatically fall back to `IDXGIOutput1::DuplicateOutput` (`BGRA8`).
        let output1: IDXGIOutput1 = output
            .cast()
            .context("Failed to cast IDXGIOutput to IDXGIOutput1")?;
        let mut used_dup1_multi_fmt = false;
        let duplication = if let Ok(output5) = output.cast::<IDXGIOutput5>() {
            let formats = [
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_FORMAT_R10G10B10A2_UNORM,
            ];
            match unsafe { output5.DuplicateOutput1(device, 0, &formats) } {
                Ok(dup) => {
                    used_dup1_multi_fmt = true;
                    dup
                }
                Err(dup1_err) => {
                    debug!(
                        ?dup1_err,
                        "IDXGIOutput5::DuplicateOutput1 failed; falling back to IDXGIOutput1::DuplicateOutput"
                    );
                    unsafe {
                        output1
                            .DuplicateOutput(device)
                            .context("IDXGIOutput1::DuplicateOutput failed")?
                    }
                }
            }
        } else {
            unsafe {
                output1
                    .DuplicateOutput(device)
                    .context("IDXGIOutput1::DuplicateOutput failed")?
            }
        };

        let dupl_desc = unsafe { duplication.GetDesc() };

        let width = if dupl_desc.ModeDesc.Width > 0 {
            dupl_desc.ModeDesc.Width
        } else {
            coord_w
        };
        let height = if dupl_desc.ModeDesc.Height > 0 {
            dupl_desc.ModeDesc.Height
        } else {
            coord_h
        };
        let mode_format = dupl_desc.ModeDesc.Format;
        let format = if used_dup1_multi_fmt && mode_format.0 != 0 {
            mode_format
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };

        if quiet_log {
            debug!(
                device = %name,
                src_width = width,
                src_height = height,
                format = format.0,
                mode_format = mode_format.0,
                "Selected primary monitor output for DXGI Desktop Duplication"
            );
        } else {
            info!(
                device = %name,
                src_width = width,
                src_height = height,
                format = format.0,
                mode_format = mode_format.0,
                "Selected primary monitor output for DXGI Desktop Duplication"
            );
        }

        Ok((duplication, width, height, format, name, output_rect))
    }
}

fn create_frame_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D> {
    if width < 2 || height < 2 {
        bail!("Refusing to allocate invalid frame texture ({width}x{height})");
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let mut texture: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .context("Failed to create GPU-resident frame texture")?;
    }
    texture.context("CreateTexture2D returned null frame texture")
}

fn select_dxgi_output_index(
    outputs: &[(&str, bool)],
    preferred_name: Option<&str>,
    allow_fallback_to_other: bool,
) -> Option<usize> {
    if let Some(pref) = preferred_name {
        if let Some(idx) = outputs
            .iter()
            .position(|(name, _)| name.eq_ignore_ascii_case(pref))
        {
            return Some(idx);
        }
        if !allow_fallback_to_other {
            return None;
        }
    }
    outputs
        .iter()
        .position(|(_, is_primary)| *is_primary)
        .or_else(|| (!outputs.is_empty()).then_some(0))
}

fn dxgi_reinit_backoff(
    failed_attempts: u32,
    in_storm: bool,
    storm_backoff: Duration,
) -> Duration {
    let attempt_backoff = if failed_attempts >= 5 {
        Duration::from_millis(500)
    } else {
        REINIT_BACKOFF
    };
    if in_storm {
        attempt_backoff.max(storm_backoff)
    } else {
        attempt_backoff
    }
}

fn is_dxgi_ready_for_wgc_fallback(
    in_storm: bool,
    recent_events: usize,
    storm_elapsed: Option<Duration>,
    consecutive_clean_frames: u32,
    immediate_fatal: bool,
    since_last_error: Option<Duration>,
) -> bool {
    // Universal DXGI hold policy for all GPUs (AMD, NVIDIA, Intel): stay on DXGI across normal
    // exclusive-fullscreen mode switches and NEVER jump to WGC after DXGI already recovered
    // (clean frames flowing or latest ACCESS_LOST is stale > 2.5 s ago).
    if immediate_fatal {
        return since_last_error
            .is_some_and(|d| d >= STORM_WGC_SETTLE_DELAY && d <= STORM_WGC_MAX_ERROR_AGE);
    }
    if !in_storm
        || recent_events < ACCESS_LOST_STORM_THRESHOLD
        || consecutive_clean_frames >= STORM_EXIT_CLEAN_FRAMES
    {
        return false;
    }
    let sustained = storm_elapsed.is_some_and(|d| d >= STORM_WGC_MIN_DURATION);
    let settled_and_active = since_last_error
        .is_some_and(|d| d >= STORM_WGC_SETTLE_DELAY && d <= STORM_WGC_MAX_ERROR_AGE);
    sustained && settled_and_active
}

fn is_wgc_stalled_for_recovery(
    since_last_new_frame: Duration,
    since_last_recovery: Option<Duration>,
    has_stall_evidence: bool,
) -> bool {
    has_stall_evidence
        && since_last_new_frame >= WGC_STALL_TIMEOUT
        && since_last_recovery.is_none_or(|d| d >= WGC_STALL_RECOVERY_COOLDOWN)
}

fn is_access_lost_error(code: windows::core::HRESULT) -> bool {
    code == DXGI_ERROR_ACCESS_LOST
        || code == DXGI_ERROR_DEVICE_REMOVED
        || code == DXGI_ERROR_DEVICE_RESET
        || code == DXGI_ERROR_DEVICE_HUNG
        || code == DXGI_ERROR_INVALID_CALL
        || code == E_ACCESSDENIED
        || code == E_FAIL
        || code == DXGI_ERROR_UNSUPPORTED
        || code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        || code == DXGI_ERROR_SESSION_DISCONNECTED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_storm_does_not_trigger_wgc_on_normal_fullscreen_mode_switch() {
        // Universal DXGI hold policy for all GPUs (AMD, NVIDIA, Intel):
        // Normal CS2 fullscreen launch / Alt-Tab produces 3-7 ACCESS_LOST events -> stay on DXGI!
        assert!(!is_dxgi_ready_for_wgc_fallback(
            true,
            3,
            Some(Duration::from_secs(2)),
            0,
            false,
            Some(Duration::from_millis(200)),
        ));
        assert!(!is_dxgi_ready_for_wgc_fallback(
            true,
            7,
            Some(Duration::from_secs(5)),
            0,
            false,
            Some(Duration::from_millis(1200)),
        ));
        // Even with >= 8 events, do not jump before >= 4s sustained AND >= 1000ms settle.
        assert!(!is_dxgi_ready_for_wgc_fallback(
            true,
            8,
            Some(Duration::from_secs(5)),
            0,
            false,
            Some(Duration::from_millis(500)),
        ));
        assert!(!is_dxgi_ready_for_wgc_fallback(
            true,
            8,
            Some(Duration::from_secs(3)),
            0,
            false,
            Some(Duration::from_millis(1200)),
        ));
        // Sustained >= 8 events over >= 4s with active recent error (1.0s..2.5s) and 0 clean frames
        // DOES permit safe WGC fallback.
        assert!(is_dxgi_ready_for_wgc_fallback(
            true,
            8,
            Some(Duration::from_secs(4)),
            0,
            false,
            Some(Duration::from_millis(1200)),
        ));
        // Fatal error (DEVICE_REMOVED / E_FAIL / UNSUPPORTED) falls back once settled and active.
        assert!(is_dxgi_ready_for_wgc_fallback(
            false,
            1,
            None,
            0,
            true,
            Some(Duration::from_millis(1200)),
        ));
    }

    #[test]
    fn dxgi_storm_does_not_fallback_to_wgc_after_recovery_clean_window() {
        // 8 ACCESS_LOST events during fullscreen mode switches, followed by 3.5 s of clean capture
        // -> MUST NOT fall back to WGC (neither by stale error age nor when clean frames flow).
        assert!(!is_dxgi_ready_for_wgc_fallback(
            true,
            8,
            Some(Duration::from_millis(4005)),
            0,
            false,
            Some(Duration::from_millis(3500)),
        ));
        assert!(!is_dxgi_ready_for_wgc_fallback(
            true,
            9,
            Some(Duration::from_secs(4)),
            STORM_EXIT_CLEAN_FRAMES,
            false,
            Some(Duration::from_millis(1200)),
        ));
    }

    #[test]
    fn dxgi_reinit_backoff_escalates_on_failed_duplicate_output_attempts() {
        let storm = Duration::from_millis(350);
        assert_eq!(dxgi_reinit_backoff(0, false, storm), Duration::from_millis(65));
        assert_eq!(dxgi_reinit_backoff(1, false, storm), Duration::from_millis(65));
        assert_eq!(dxgi_reinit_backoff(4, false, storm), Duration::from_millis(65));
        assert_eq!(dxgi_reinit_backoff(5, false, storm), Duration::from_millis(500));
        // During storm, never retry faster than `storm_backoff`.
        assert_eq!(dxgi_reinit_backoff(0, true, storm), storm);
        assert_eq!(dxgi_reinit_backoff(1, true, storm), storm);
        assert_eq!(dxgi_reinit_backoff(5, true, storm), Duration::from_millis(500));
    }

    #[test]
    fn wgc_stall_watchdog_triggers_after_timeout_and_respects_cooldown() {
        // Below 5 s without a new frame -> never trigger recovery.
        assert!(!is_wgc_stalled_for_recovery(
            Duration::from_millis(4999),
            None,
            true,
        ));
        // Completely static desktop (`has_stall_evidence == false`) -> never churn WGC!
        assert!(!is_wgc_stalled_for_recovery(
            Duration::from_secs(60),
            None,
            false,
        ));
        // At/above 5 s without a new frame with real stall evidence and no recent recovery -> trigger.
        assert!(is_wgc_stalled_for_recovery(
            Duration::from_secs(5),
            None,
            true,
        ));
        // Inside 15 s cooldown after a recovery attempt -> stay quiet (no loop / log spam).
        assert!(!is_wgc_stalled_for_recovery(
            Duration::from_secs(12),
            Some(Duration::from_secs(14)),
            true,
        ));
        // Once 15 s cooldown elapses and still stalled with activity -> allow next recovery.
        assert!(is_wgc_stalled_for_recovery(
            Duration::from_secs(20),
            Some(Duration::from_secs(15)),
            true,
        ));
    }

    #[test]
    fn dxgi_monitor_selection_preserves_original_display_across_mode_switch() {
        let dual = [
            (r"\\.\DISPLAY2", false),
            (r"\\.\DISPLAY1", true),
        ];
        // Initial selection picks primary DISPLAY1.
        assert_eq!(select_dxgi_output_index(&dual, None, true), Some(1));

        // Even if DISPLAY1 temporarily loses (0,0) primary flag during 4:3 switch, keep DISPLAY1.
        let switched = [
            (r"\\.\DISPLAY2", true),
            (r"\\.\DISPLAY1", false),
        ];
        assert_eq!(
            select_dxgi_output_index(&switched, Some(r"\\.\DISPLAY1"), false),
            Some(1)
        );

        // If DISPLAY1 temporarily disappears mid-switch, defer instead of jumping to DISPLAY2.
        let only_display2 = [(r"\\.\DISPLAY2", false)];
        assert_eq!(
            select_dxgi_output_index(&only_display2, Some(r"\\.\DISPLAY1"), false),
            None
        );

        // Only after extended unplug timeout (`allow_fallback_to_other == true`) fall back cleanly.
        assert_eq!(
            select_dxgi_output_index(&only_display2, Some(r"\\.\DISPLAY1"), true),
            Some(0)
        );
    }

    #[test]
    fn enum_windows_proc_rejects_null_lparam_without_ub() {
        let res = unsafe { enum_windows_proc(HWND::default(), LPARAM(0)) };
        assert_eq!(res, BOOL(0));
    }

    #[test]
    fn dxgi_pointer_shape_decoder_handles_monochrome_color_and_masked_color() {
        let mut out = Vec::new();

        // 1. MONOCHROME (width=4, height=4 => 4x2 visible cursor; 1 byte/row pitch):
        let mono_raw = [0b0011_0000u8, 0b1111_0000, 0b0101_0000, 0b0000_0000];
        let (dw, dh) = decode_dxgi_pointer_shape_to_bgra(
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            4,
            4,
            1,
            &mono_raw,
            &mut out,
        )
        .expect("monochrome decode");
        assert_eq!((dw, dh), (4, 2));
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[255, 255, 255, 255]);
        assert_eq!(&out[8..12], &[0, 0, 0, 0]);
        assert_eq!(&out[12..16], &[255, 255, 255, 255]);

        // 2. COLOR (2x1 BGRA with alpha)
        let color_raw = [10u8, 20, 30, 128, 40, 50, 60, 255];
        let (dw, dh) = decode_dxgi_pointer_shape_to_bgra(
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32,
            2,
            1,
            8,
            &color_raw,
            &mut out,
        )
        .expect("color decode");
        assert_eq!((dw, dh), (2, 1));
        assert_eq!(out, color_raw);

        // 3. MASKED_COLOR (alpha==0 -> opaque; alpha==0xFF & RGB==0 -> transparent; alpha==0xFF & RGB!=0 -> opaque)
        let masked_raw = [
            10u8, 20, 30, 0x00,
            0, 0, 0, 0xFF,
            200, 210, 220, 0xFF,
        ];
        let (dw, dh) = decode_dxgi_pointer_shape_to_bgra(
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32,
            3,
            1,
            12,
            &masked_raw,
            &mut out,
        )
        .expect("masked color decode");
        assert_eq!((dw, dh), (3, 1));
        assert_eq!(&out[0..4], &[10, 20, 30, 255]);
        assert_eq!(&out[4..8], &[0, 0, 0, 0]);
        assert_eq!(&out[8..12], &[200, 210, 220, 255]);

        // 4. Short / invalid buffers must return None safely (no panic)
        assert!(
            decode_dxgi_pointer_shape_to_bgra(
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32,
                32,
                32,
                128,
                &[0u8; 16],
                &mut out,
            )
            .is_none()
        );
    }

    #[test]
    fn win32_cursor_pos_maps_and_scales_relative_to_monitor_rect() {
        let mon_1080 = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(map_win32_cursor_pos(100, 200, 5, 10, mon_1080, 1920, 1080), Some((95, 190)));
        // 1920x1080 desktop rect mapped onto 1280x960 capture surface
        assert_eq!(map_win32_cursor_pos(960, 540, 0, 0, mon_1080, 1280, 960), Some((640, 480)));
        // Cursor on secondary monitor to the right -> None
        assert_eq!(map_win32_cursor_pos(2100, 500, 0, 0, mon_1080, 1920, 1080), None);
    }
}
