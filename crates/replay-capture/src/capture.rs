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
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, E_FAIL, HWND, LPARAM, POINT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
    DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIDevice, IDXGIOutput,
    IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetSystemMetrics, GetWindowLongW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SM_CXSCREEN,
    SM_CYSCREEN, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, IInspectable, Interface, PWSTR};

/// Standard backoff interval between DXGI Desktop Duplication reinitialization retries during
/// fullscreen / resolution mode switches & Alt-Tab (gives DWM & NVIDIA drivers a 200 ms settle
/// window instead of hammering `DuplicateOutput` on every 16 ms tick).
const REINIT_BACKOFF: Duration = Duration::from_millis(200);
/// Longer backoff when `DXGI_ERROR_DEVICE_REMOVED` / `DEVICE_RESET` / `DEVICE_HUNG` is reported.
const DEVICE_LOST_REINIT_BACKOFF: Duration = Duration::from_millis(300);
/// Sliding window duration used to detect repeated DXGI mode-switch / `ACCESS_LOST` failures.
const ACCESS_LOST_STORM_WINDOW: Duration = Duration::from_secs(5);
/// Number of `DXGI_ERROR_ACCESS_LOST` / `E_FAIL` / `DEVICE_RESET` events within
/// `ACCESS_LOST_STORM_WINDOW` that triggers an automatic safe fallback from DXGI to WGC.
const ACCESS_LOST_STORM_THRESHOLD: usize = 3;
/// Number of consecutive `DuplicateOutput` failures before automatically falling back to WGC.
const REINIT_FAIL_WGC_THRESHOLD: u32 = 3;
/// Quiet settle period after the latest DXGI error before constructing `WgcCapturer::new`,
/// preventing WinRT `CreateForMonitor` from colliding with an in-progress fullscreen transition.
const STORM_WGC_SETTLE_DELAY: Duration = Duration::from_millis(250);
/// Cooldown before retrying an automatic DXGI -> WGC fallback if WGC creation failed once.
const WGC_FALLBACK_RETRY_COOLDOWN: Duration = Duration::from_secs(15);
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

/// Outcome of a single capture attempt.
pub enum CaptureOutcome<'a> {
    /// A fresh desktop/game frame was copied into the GPU-resident VRAM texture.
    NewFrame {
        texture: &'a ID3D11Texture2D,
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
                    match DxgiCapturer::new(device.clone(), context.clone()) {
                        Ok(dxgi) => {
                            return Ok(Self {
                                backend: CaptureBackend::Dxgi(dxgi),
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
                    let dxgi = DxgiCapturer::new_deferred(device, context)?;
                    return Ok(Self {
                        backend: CaptureBackend::Dxgi(dxgi),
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
                    capture_cursor,
                    last_wgc_fallback_attempt: None,
                })
            }
            CaptureBackendChoice::Wgc => {
                match WgcCapturer::new(device.clone(), context.clone(), capture_cursor) {
                    Ok(wgc) => Ok(Self {
                        backend: CaptureBackend::Wgc(wgc),
                        capture_cursor,
                        last_wgc_fallback_attempt: None,
                    }),
                    Err(err) => {
                        warn!(
                            error = %err,
                            "Windows.Graphics.Capture unavailable; falling back to DXGI Desktop Duplication"
                        );
                        let dxgi = DxgiCapturer::new(device, context)?;
                        Ok(Self {
                            backend: CaptureBackend::Dxgi(dxgi),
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

// ── Fallback Backend: DXGI Desktop Duplication ───────────────────────────────────────────────────

struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: Option<IDXGIOutputDuplication>,
    /// Preserves the originally selected monitor output (e.g. `\\.\DISPLAY1`) across transient
    /// `DXGI_ERROR_ACCESS_LOST` / fullscreen resolution switches so capture never jumps to `DISPLAY2`.
    preferred_output_name: Option<String>,
    /// Persistent GPU-side VRAM texture holding the most recent acquired frame (zero CPU access).
    frame_texture: ID3D11Texture2D,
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
    reinit_attempts: u32,
    consecutive_reinit_failures: u32,
    last_error_code: u32,
    last_error_reason: &'static str,
    immediate_wgc_fallback: bool,
    access_lost_events: u64,
    awaiting_first_frame_after_reinit: bool,
}

impl DxgiCapturer {
    fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self> {
        let (duplication, width, height, format, output_name) =
            Self::create_duplication(&device, None, true, false)?;
        let frame_texture = create_frame_texture(&device, width, height, format)?;

        info!(
            backend = "DXGI",
            device = %output_name,
            src_width = width,
            src_height = height,
            format = format.0,
            "DXGI Desktop Duplication initialized on primary monitor"
        );

        Ok(Self {
            device,
            context,
            duplication: Some(duplication),
            preferred_output_name: Some(output_name),
            frame_texture,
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
            reinit_attempts: 0,
            consecutive_reinit_failures: 0,
            last_error_code: 0,
            last_error_reason: "",
            immediate_wgc_fallback: false,
            access_lost_events: 0,
            awaiting_first_frame_after_reinit: false,
        })
    }

    fn new_deferred(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self> {
        let (width, height) = primary_monitor_dimensions();
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        let frame_texture = create_frame_texture(&device, width, height, format)?;
        Ok(Self {
            device,
            context,
            duplication: None,
            preferred_output_name: None,
            frame_texture,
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
            self.recent_access_lost.len(),
            self.consecutive_reinit_failures,
            self.immediate_wgc_fallback,
            self.last_access_lost
                .or(self.last_reinit_attempt)
                .map(|t| t.elapsed()),
        ) {
            let reason = if !self.last_error_reason.is_empty() {
                self.last_error_reason
            } else if self.consecutive_reinit_failures >= REINIT_FAIL_WGC_THRESHOLD {
                "repeated_duplicate_output_failure"
            } else {
                "repeated_dxgi_access_lost"
            };
            Some((reason, self.last_error_code))
        } else {
            None
        }
    }

    fn maybe_exit_storm(&mut self) {
        if self.in_access_lost_storm {
            if let Some(last) = self.last_access_lost {
                if last.elapsed() >= ACCESS_LOST_STORM_WINDOW {
                    info!(
                        backend = "DXGI",
                        suppressed_events = self.storm_suppressed_events,
                        src_width = self.width,
                        src_height = self.height,
                        format = self.format.0,
                        "Exited DXGI_ERROR_ACCESS_LOST storm — stable capture restored"
                    );
                    self.in_access_lost_storm = false;
                    self.storm_started_at = None;
                    self.storm_suppressed_events = 0;
                    self.storm_backoff = Duration::from_millis(250);
                    self.recent_access_lost.clear();
                }
            }
        }
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<CaptureOutcome<'_>> {
        if self.duplication.is_none() {
            // Escalate backoff cleanly to 500 ms during extended screen unavailability
            // (Windows Lock Screen Win+L, Sleep/Hibernate, UAC secure desktop) to keep CPU & logs quiet.
            let active_backoff = if self.reinit_attempts >= 5 {
                Duration::from_millis(500)
            } else if self.in_access_lost_storm {
                self.storm_backoff
            } else {
                REINIT_BACKOFF
            };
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
                            self.context.CopyResource(&self.frame_texture, &desktop_tex);
                            // CRITICAL: Submit CopyResource to WDDM BEFORE dropping `desktop_tex`
                            // and calling `dup.ReleaseFrame()`, so DWM / NVIDIA never reclaims or
                            // destroys the acquired desktop surface mid-copy during a mode switch!
                            self.context.Flush();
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
                            self.maybe_exit_storm();
                            return Ok(CaptureOutcome::NewFrame {
                                texture: &self.frame_texture,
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
                    self.maybe_exit_storm();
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

        Ok(CaptureOutcome::CursorOnly {
            cached: self.has_frame.then_some(&self.frame_texture),
            cursor_only_skipped,
        })
    }

    fn invalidate_duplication(&mut self, code: windows::core::HRESULT, reason: &'static str) {
        let now = Instant::now();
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
                    "Entering DXGI_ERROR_ACCESS_LOST storm (>= {} events in 5s); scheduling safe WGC fallback",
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

        // Drop stale duplication cleanly and flush queued CopyResource commands (without ClearState)
        // before applying the settle backoff (200-300 ms) so we never tight-loop mid-Alt-Tab.
        self.duplication = None;
        unsafe {
            self.context.Flush();
        }
        self.has_frame = false;
        self.reinit_attempts = 0;
        self.awaiting_first_frame_after_reinit = true;
        self.last_reinit_attempt = Some(now);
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
            Ok((duplication, new_w, new_h, new_fmt, output_name)) => {
                if self.preferred_output_name.is_none() || allow_monitor_fallback {
                    self.preferred_output_name = Some(output_name);
                }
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
    ) -> Result<(IDXGIOutputDuplication, u32, u32, DXGI_FORMAT, String)> {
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

        let mut candidates: Vec<(IDXGIOutput, u32, u32, String, bool)> = Vec::new();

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
                candidates.push((output, width, height, name, is_primary));
            }
        }

        let summary: Vec<(&str, bool)> = candidates
            .iter()
            .map(|(_, _, _, name, is_primary)| (name.as_str(), *is_primary))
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

        let (output, coord_w, coord_h, name, _) = candidates.swap_remove(chosen_idx);

        // Prefer standard `IDXGIOutput1::DuplicateOutput` (strictly stable `B8G8R8A8_UNORM`,
        // avoiding NVIDIA `DuplicateOutput1` format-flip instability on R8G8B8A8/R10G10B10A2
        // during CS2 4:3 exclusive fullscreen transitions). Only fall back to `DuplicateOutput1`
        // locked strictly to `B8G8R8A8_UNORM` if `DuplicateOutput` fails.
        let output1: IDXGIOutput1 = output
            .cast()
            .context("Failed to cast IDXGIOutput to IDXGIOutput1")?;
        let duplication = match unsafe { output1.DuplicateOutput(device) } {
            Ok(dup) => dup,
            Err(dup_err) => {
                if let Ok(output5) = output.cast::<IDXGIOutput5>() {
                    let formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
                    match unsafe { output5.DuplicateOutput1(device, 0, &formats) } {
                        Ok(dup) => dup,
                        Err(_) => {
                            return Err(dup_err).context("IDXGIOutput1::DuplicateOutput failed");
                        }
                    }
                } else {
                    return Err(dup_err).context("IDXGIOutput1::DuplicateOutput failed");
                }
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
        let format = if dupl_desc.ModeDesc.Format.0 != 0 {
            dupl_desc.ModeDesc.Format
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };

        if quiet_log {
            debug!(
                device = %name,
                src_width = width,
                src_height = height,
                format = format.0,
                "Selected primary monitor output for DXGI Desktop Duplication"
            );
        } else {
            info!(
                device = %name,
                src_width = width,
                src_height = height,
                format = format.0,
                "Selected primary monitor output for DXGI Desktop Duplication"
            );
        }

        Ok((duplication, width, height, format, name))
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

fn is_dxgi_ready_for_wgc_fallback(
    recent_events: usize,
    consecutive_reinit_failures: u32,
    immediate_fatal: bool,
    since_last_error: Option<Duration>,
) -> bool {
    let triggered = immediate_fatal
        || recent_events >= ACCESS_LOST_STORM_THRESHOLD
        || consecutive_reinit_failures >= REINIT_FAIL_WGC_THRESHOLD;
    if !triggered {
        return false;
    }
    since_last_error.is_some_and(|d| d >= STORM_WGC_SETTLE_DELAY)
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
        // 1-2 isolated ACCESS_LOST events stay on DXGI without unnecessary fallback.
        assert!(!is_dxgi_ready_for_wgc_fallback(
            1,
            0,
            false,
            Some(Duration::from_secs(1)),
        ));
        assert!(!is_dxgi_ready_for_wgc_fallback(
            2,
            2,
            false,
            Some(Duration::from_secs(1)),
        ));
        // Even with >= 3 events, wait for the 250 ms settle window so DWM finishes the flip.
        assert!(!is_dxgi_ready_for_wgc_fallback(
            3,
            0,
            false,
            Some(Duration::from_millis(80)),
        ));
        // >= 3 ACCESS_LOST events in 5s after 250 ms settle triggers safe WGC fallback.
        assert!(is_dxgi_ready_for_wgc_fallback(
            3,
            0,
            false,
            Some(Duration::from_millis(300)),
        ));
        // >= 3 consecutive DuplicateOutput failures triggers safe WGC fallback.
        assert!(is_dxgi_ready_for_wgc_fallback(
            0,
            3,
            false,
            Some(Duration::from_millis(300)),
        ));
        // Fatal E_FAIL / DEVICE_RESET triggers WGC fallback once settled.
        assert!(is_dxgi_ready_for_wgc_fallback(
            1,
            0,
            true,
            Some(Duration::from_millis(300)),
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
}
