use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts,
};
use windows::core::{HSTRING, PCWSTR};

const GITHUB_OWNER_REPO: &str = "zhnx11/rust-replay";
const RELEASE_ASSET_NAME: &str = "rust-replay.exe";
const FALLBACK_RELEASE_URL: &str = "https://github.com/zhnx11/rust-replay/releases/latest";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct AvailableUpdate {
    pub version: String,
    pub tag_name: String,
    pub release_url: String,
    pub download_url: Option<String>,
    pub expected_size: u64,
}

#[derive(Debug, Clone)]
pub enum UpdateCheckOutcome {
    UpToDate { latest_tag: String },
    UpdateAvailable(AvailableUpdate),
}

#[derive(Debug, Default)]
pub struct DownloadProgress {
    pub downloaded: AtomicU64,
    pub total: AtomicU64,
}

impl DownloadProgress {
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return None;
        }
        let dl = self.downloaded.load(Ordering::Relaxed);
        Some((dl as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }

    pub fn downloaded_mb(&self) -> f64 {
        self.downloaded.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0)
    }

    pub fn total_mb(&self) -> f64 {
        self.total.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0)
    }
}

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Removes any leftover `rust-replay.exe.old` (or `.new`) left behind by a prior self-update.
pub fn cleanup_old_binary() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old_path = exe.with_file_name("rust-replay.exe.old");
    if old_path.exists() {
        match std::fs::remove_file(&old_path) {
            Ok(()) => info!(path = %old_path.display(), "Cleaned up previous rust-replay.exe.old"),
            Err(err) => warn!(
                path = %old_path.display(),
                error = %err,
                "Could not remove rust-replay.exe.old on startup"
            ),
        }
    }
    let stale_new = exe.with_file_name("rust-replay.exe.new");
    if stale_new.exists() {
        let _ = std::fs::remove_file(&stale_new);
    }
}

/// Queries GitHub Releases API (`https://api.github.com/repos/zhnx11/rust-replay/releases/latest`)
/// using native Windows WinHTTP (5–8 s timeouts, system proxy, TLS 1.3, zero extra crates).
pub fn check_latest_release(current_version: &str) -> Result<UpdateCheckOutcome> {
    let ua = HSTRING::from(format!("rust-replay/{current_version}"));
    let session = unsafe {
        WinHttpOpen(
            &ua,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if session.is_null() {
        bail!("WinHttpOpen failed");
    }
    let _session = WinHttpHandle(session);
    unsafe {
        let _ = WinHttpSetTimeouts(session, 5_000, 6_000, 8_000, 8_000);
    }

    let host = HSTRING::from("api.github.com");
    let connect = unsafe { WinHttpConnect(session, &host, 443, 0) };
    if connect.is_null() {
        bail!("Не удалось подключиться к api.github.com");
    }
    let _connect = WinHttpHandle(connect);

    let method = HSTRING::from("GET");
    let path = HSTRING::from(format!("/repos/{GITHUB_OWNER_REPO}/releases/latest"));
    let request = unsafe {
        WinHttpOpenRequest(
            connect,
            &method,
            &path,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    };
    if request.is_null() {
        bail!("WinHttpOpenRequest failed");
    }
    let _request = WinHttpHandle(request);

    let extra_headers: Vec<u16> = "Accept: application/vnd.github+json\r\n"
        .encode_utf16()
        .collect();
    unsafe {
        WinHttpSendRequest(request, Some(&extra_headers), None, 0, 0, 0)
            .context("Нет соединения с GitHub")?;
        WinHttpReceiveResponse(request, std::ptr::null_mut())
            .context("GitHub не ответил на запрос")?;
    }

    let status_code = query_http_status(request);
    if status_code == 404 {
        return Ok(UpdateCheckOutcome::UpToDate {
            latest_tag: format!("v{current_version}"),
        });
    }
    if status_code != 200 {
        bail!("GitHub API вернул HTTP {status_code}");
    }

    let mut body = Vec::with_capacity(8192);
    loop {
        let mut avail: u32 = 0;
        unsafe {
            WinHttpQueryDataAvailable(request, &mut avail)
                .context("WinHttpQueryDataAvailable failed")?;
        }
        if avail == 0 {
            break;
        }
        let to_read = avail.min(16 * 1024) as usize;
        let start = body.len();
        body.resize(start + to_read, 0);
        let mut read: u32 = 0;
        unsafe {
            WinHttpReadData(
                request,
                body[start..].as_mut_ptr() as *mut c_void,
                to_read as u32,
                &mut read,
            )
            .context("WinHttpReadData failed")?;
        }
        body.truncate(start + read as usize);
        if body.len() > 512 * 1024 {
            break;
        }
    }

    let json = String::from_utf8_lossy(&body);
    let tag_name = extract_json_string_field(&json, "tag_name")
        .context("Не удалось прочитать версию релиза на GitHub")?;
    let release_url = extract_json_string_field(&json, "html_url")
        .unwrap_or_else(|| FALLBACK_RELEASE_URL.to_string());

    if !is_newer_semver(&tag_name, current_version) {
        return Ok(UpdateCheckOutcome::UpToDate {
            latest_tag: tag_name,
        });
    }

    let clean_version = tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    let (download_url, expected_size) = find_release_exe_asset(&json);

    Ok(UpdateCheckOutcome::UpdateAvailable(AvailableUpdate {
        version: clean_version,
        tag_name,
        release_url,
        download_url,
        expected_size,
    }))
}

/// Downloads the updated `rust-replay.exe` to `<exe_dir>\rust-replay.exe.new`, validates the PE
/// header (`MZ`), and returns the path to the staged `.new` file.
pub fn download_update_binary(
    download_url: &str,
    expected_size: u64,
    progress: Arc<DownloadProgress>,
    on_progress: Arc<dyn Fn() + Send + Sync>,
) -> Result<PathBuf> {
    let current_exe = std::env::current_exe().context("Не удалось определить путь текущего .exe")?;
    let staged_path = current_exe.with_file_name("rust-replay.exe.new");

    if expected_size > 0 {
        progress.total.store(expected_size, Ordering::Relaxed);
    }
    progress.downloaded.store(0, Ordering::Relaxed);

    let (host_str, port, path_str, is_https) = parse_http_url(download_url)?;

    let ua = HSTRING::from(format!("rust-replay/{}", env!("CARGO_PKG_VERSION")));
    let session = unsafe {
        WinHttpOpen(
            &ua,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if session.is_null() {
        bail!("WinHttpOpen failed");
    }
    let _session = WinHttpHandle(session);
    unsafe {
        let _ = WinHttpSetTimeouts(session, 8_000, 10_000, 15_000, 30_000);
    }

    let host = HSTRING::from(host_str.as_str());
    let connect = unsafe { WinHttpConnect(session, &host, port, 0) };
    if connect.is_null() {
        bail!("Не удалось подключиться к {host_str}");
    }
    let _connect = WinHttpHandle(connect);

    let method = HSTRING::from("GET");
    let path = HSTRING::from(path_str.as_str());
    let flags = if is_https {
        WINHTTP_FLAG_SECURE
    } else {
        WINHTTP_OPEN_REQUEST_FLAGS(0)
    };
    let request = unsafe {
        WinHttpOpenRequest(
            connect,
            &method,
            &path,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    };
    if request.is_null() {
        bail!("WinHttpOpenRequest failed");
    }
    let _request = WinHttpHandle(request);

    unsafe {
        WinHttpSendRequest(request, None, None, 0, 0, 0)
            .context("Не удалось начать скачивание обновления")?;
        WinHttpReceiveResponse(request, std::ptr::null_mut())
            .context("Сервер не ответил при скачивании обновления")?;
    }

    let status_code = query_http_status(request);
    if status_code != 200 {
        bail!("Сервер скачивания вернул HTTP {status_code}");
    }

    let content_len = query_content_length(request);
    if content_len > 0 {
        progress.total.store(content_len, Ordering::Relaxed);
    }

    let download_result = (|| -> Result<u64> {
        let mut file = File::create(&staged_path).with_context(|| {
            format!(
                "Нет прав записи для {} (попробуйте перенести папку из Program Files)",
                staged_path.display()
            )
        })?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut total_written = 0u64;
        let mut header_checked = false;
        let mut last_notify = std::time::Instant::now();

        loop {
            let mut avail: u32 = 0;
            unsafe {
                WinHttpQueryDataAvailable(request, &mut avail)
                    .context("WinHttpQueryDataAvailable failed during download")?;
            }
            if avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buf.len());
            let mut read: u32 = 0;
            unsafe {
                WinHttpReadData(
                    request,
                    buf.as_mut_ptr() as *mut c_void,
                    to_read as u32,
                    &mut read,
                )
                .context("WinHttpReadData failed during download")?;
            }
            if read == 0 {
                break;
            }
            let chunk = &buf[..read as usize];
            if !header_checked {
                if chunk.len() < 2 || &chunk[0..2] != b"MZ" {
                    bail!("Скачанный файл не является валидным Windows-бинарником (ожидался заголовок MZ)");
                }
                header_checked = true;
            }
            file.write_all(chunk)
                .context("Ошибка записи файла обновления на диск")?;
            total_written += read as u64;
            progress.downloaded.store(total_written, Ordering::Relaxed);
            if last_notify.elapsed() >= std::time::Duration::from_millis(80) {
                last_notify = std::time::Instant::now();
                on_progress();
            }
        }

        file.flush().context("Ошибка сброса буфера файла обновления")?;
        if total_written < 64 * 1024 || !header_checked {
            bail!("Скачанный файл слишком мал ({total_written} Б) или повреждён");
        }
        Ok(total_written)
    })();

    if let Err(err) = download_result {
        let _ = std::fs::remove_file(&staged_path);
        return Err(err);
    }

    on_progress();
    info!(
        path = %staged_path.display(),
        bytes = progress.downloaded.load(Ordering::Relaxed),
        "Downloaded and verified updated rust-replay.exe.new"
    );
    Ok(staged_path)
}

/// Atomically swaps `rust-replay.exe` -> `rust-replay.exe.old`, moves `staged_new` -> `rust-replay.exe`,
/// and spawns the new executable with `--relaunch` (preserving original CLI arguments) so it waits
/// briefly for the old process to release the single-instance mutex and then deletes `.old`.
pub fn apply_staged_update_and_relaunch(staged_new: &Path) -> Result<()> {
    let current_exe = std::env::current_exe().context("Не удалось определить путь текущего .exe")?;
    let old_exe = current_exe.with_file_name("rust-replay.exe.old");

    if !staged_new.exists() {
        bail!("Файл обновления {} не найден", staged_new.display());
    }

    // Remove any leftover .old from an earlier update first.
    if old_exe.exists() {
        let _ = std::fs::remove_file(&old_exe);
    }

    // On Windows, a running .exe can be renamed while running, allowing the new .exe to take its place.
    match std::fs::rename(&current_exe, &old_exe) {
        Ok(()) => {
            if let Err(err) = std::fs::rename(staged_new, &current_exe) {
                // Roll back so the user is never left without rust-replay.exe!
                let _ = std::fs::rename(&old_exe, &current_exe);
                return Err(err).context("Не удалось переименовать rust-replay.exe.new в rust-replay.exe");
            }
            info!(
                exe = %current_exe.display(),
                "Swapped rust-replay.exe cleanly; launching updated version"
            );

            let mut cmd = Command::new(&current_exe);
            for arg in std::env::args_os().skip(1) {
                if arg != "--relaunch" {
                    cmd.arg(arg);
                }
            }
            cmd.arg("--relaunch");
            cmd.spawn()
                .context("Обновление установлено, но не удалось перезапустить rust-replay.exe")?;
            Ok(())
        }
        Err(rename_err) => {
            // Fallback if antivirus briefly locks renaming the running binary: run a hidden
            // PowerShell one-liner that waits for our PID to exit, replaces the .exe, and relaunches.
            warn!(
                error = %rename_err,
                "Direct .exe rename blocked; falling back to PID-wait PowerShell self-replace"
            );
            let pid = std::process::id();
            let esc = |p: &Path| p.to_string_lossy().replace('\'', "''");
            let script = format!(
                "try {{ Wait-Process -Id {pid} -Timeout 15 -ErrorAction SilentlyContinue }} catch {{}}; \
                 Start-Sleep -Milliseconds 300; \
                 Move-Item -Force -Path '{}' -Destination '{}'; \
                 Start-Process -FilePath '{}' -ArgumentList '--relaunch'",
                esc(staged_new),
                esc(&current_exe),
                esc(&current_exe),
            );
            Command::new("powershell.exe")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .context("Не удалось запустить фоновый скрипт замены rust-replay.exe")?;
            Ok(())
        }
    }
}

fn query_http_status(request: *mut c_void) -> u32 {
    let mut status_code: u32 = 0;
    let mut status_size = std::mem::size_of::<u32>() as u32;
    let _ = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status_code as *mut u32 as *mut c_void),
            &mut status_size,
            std::ptr::null_mut(),
        )
    };
    status_code
}

fn query_content_length(request: *mut c_void) -> u64 {
    let mut len: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    if unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut len as *mut u32 as *mut c_void),
            &mut size,
            std::ptr::null_mut(),
        )
    }
    .is_ok()
    {
        return len as u64;
    }
    0
}

fn parse_http_url(url: &str) -> Result<(String, u16, String, bool)> {
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("Неподдерживаемый URL загрузки: {url}");
    };

    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p_str)) if p_str.chars().all(|c| c.is_ascii_digit()) => {
            let p = p_str.parse::<u16>().unwrap_or(if is_https { 443 } else { 80 });
            (h.to_string(), p)
        }
        _ => (host_port.to_string(), if is_https { 443 } else { 80 }),
    };
    if host.is_empty() {
        bail!("Пустой хост в URL загрузки: {url}");
    }
    Ok((host, port, path.to_string(), is_https))
}

/// Scans the `"assets": [ ... ]` JSON array in a GitHub Release payload for `rust-replay.exe`,
/// returning `(Some(browser_download_url), size)`.
fn find_release_exe_asset(json: &str) -> (Option<String>, u64) {
    let Some(assets_pos) = json.find("\"assets\"") else {
        return (None, 0);
    };
    let slice = &json[assets_pos..];
    let Some(arr_start) = slice.find('[') else {
        return (None, 0);
    };
    let bytes = slice.as_bytes();
    let mut i = arr_start + 1;
    let mut in_str = false;
    let mut escaped = false;
    let mut depth = 0i32;
    let mut obj_start: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'{' => {
                    if depth == 0 {
                        obj_start = Some(i);
                    }
                    depth += 1;
                }
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        if let Some(start) = obj_start.take() {
                            let obj = &slice[start..=i];
                            if let Some(name) = extract_json_string_field(obj, "name") {
                                if name.eq_ignore_ascii_case(RELEASE_ASSET_NAME) {
                                    let url =
                                        extract_json_string_field(obj, "browser_download_url");
                                    let size = extract_json_u64_field(obj, "size").unwrap_or(0);
                                    return (url, size);
                                }
                            }
                        }
                    }
                }
                b']' if depth == 0 => break,
                _ => {}
            }
        }
        i += 1;
    }
    (None, 0)
}

fn extract_json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim_start();
    let after_quote = after_colon.strip_prefix('"')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in after_quote.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn extract_json_u64_field(json: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim_start();
    let digits: String = after_colon
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u64>().ok()
}

fn parse_semver_tuple(raw: &str) -> Option<(u32, u32, u32)> {
    let clean = raw.trim().trim_start_matches(['v', 'V']);
    let base = clean.split('-').next()?;
    let mut parts = base.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor, patch))
}

fn is_newer_semver(candidate: &str, current: &str) -> bool {
    match (parse_semver_tuple(candidate), parse_semver_tuple(current)) {
        (Some(cand), Some(curr)) => cand > curr,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_same_newer_and_older() {
        assert!(!is_newer_semver("0.4.3", "0.4.3"));
        assert!(!is_newer_semver("v0.4.3", "0.4.3"));
        assert!(!is_newer_semver("v0.4.2", "0.4.3"));
        assert!(!is_newer_semver("v0.4.3-rc1", "0.4.3"));
        assert!(is_newer_semver("0.4.4", "0.4.3"));
        assert!(is_newer_semver("v0.4.4", "0.4.3"));
        assert!(is_newer_semver("v0.4.10", "0.4.3"));
        assert!(is_newer_semver("v0.5.0", "0.4.3"));
        assert!(is_newer_semver("v1.0.0", "0.4.3"));
        assert!(!is_newer_semver("invalid", "0.4.3"));
    }

    #[test]
    fn release_json_asset_parser_finds_rust_replay_exe() {
        let sample = r#"{
            "tag_name": "v0.4.4",
            "html_url": "https://github.com/zhnx11/rust-replay/releases/tag/v0.4.4",
            "assets": [
                {"name": "SHA256SUMS.txt", "size": 128, "browser_download_url": "https://example.com/sums"},
                {"name": "rust-replay.exe", "size": 5242880, "browser_download_url": "https://github.com/zhnx11/rust-replay/releases/download/v0.4.4/rust-replay.exe"}
            ]
        }"#;
        assert_eq!(
            extract_json_string_field(sample, "tag_name").as_deref(),
            Some("v0.4.4")
        );
        let (url, size) = find_release_exe_asset(sample);
        assert_eq!(
            url.as_deref(),
            Some("https://github.com/zhnx11/rust-replay/releases/download/v0.4.4/rust-replay.exe")
        );
        assert_eq!(size, 5_242_880);
    }

    #[test]
    fn download_to_unreachable_endpoint_returns_err_cleanly_without_panic() {
        let prog = Arc::new(DownloadProgress::default());
        let res = download_update_binary(
            "http://127.0.0.1:1/rust-replay.exe",
            0,
            prog,
            Arc::new(|| {}),
        );
        assert!(res.is_err(), "Unreachable endpoint must fail cleanly");
    }
}
