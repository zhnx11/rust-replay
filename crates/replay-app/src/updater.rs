use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Write};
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

/// Builds a sibling path preserving the actual running executable filename (for example
/// `rust-replay (1).exe` -> `rust-replay (1).exe.old` / `rust-replay (1).exe.new`).
fn sibling_with_suffix(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from(RELEASE_ASSET_NAME));
    name.push(suffix);
    exe.with_file_name(name)
}

/// Removes any leftover `.old` / `.new` binaries left behind by a prior self-update
/// (both for the actual exe filename such as `rust-replay (1).exe.old` and legacy `rust-replay.exe.old`).
pub fn cleanup_old_binary() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old_candidates = [
        sibling_with_suffix(&exe, ".old"),
        exe.with_file_name("rust-replay.exe.old"),
    ];
    for old_path in old_candidates {
        if old_path.exists() {
            match std::fs::remove_file(&old_path) {
                Ok(()) => info!(path = %old_path.display(), "Cleaned up previous backup binary"),
                Err(err) => warn!(
                    path = %old_path.display(),
                    error = %err,
                    "Could not remove previous backup binary on startup"
                ),
            }
        }
    }
    for stale_new in [
        sibling_with_suffix(&exe, ".new"),
        exe.with_file_name("rust-replay.exe.new"),
    ] {
        if stale_new.exists() {
            let _ = std::fs::remove_file(&stale_new);
        }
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

/// Downloads the updated `rust-replay.exe` to `<current_exe>.new`, validates its exact byte size
/// and PE header + section table integrity, and returns the path to the staged `.new` file.
pub fn download_update_binary(
    download_url: &str,
    expected_size: u64,
    progress: Arc<DownloadProgress>,
    on_progress: Arc<dyn Fn() + Send + Sync>,
) -> Result<PathBuf> {
    let current_exe = std::env::current_exe().context("Не удалось определить путь текущего .exe")?;
    let staged_path = sibling_with_suffix(&current_exe, ".new");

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
        file.sync_all()
            .context("Ошибка синхронизации файла обновления на диск")?;
        drop(file);

        if total_written < 64 * 1024 || !header_checked {
            bail!("Скачанный файл слишком мал ({total_written} Б) или повреждён");
        }
        validate_downloaded_pe_binary(&staged_path, expected_size, content_len)?;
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

/// Verifies that a downloaded Windows PE executable is complete (matches expected/HTTP size when
/// known) and structurally valid (`MZ`, `e_lfanew`, `PE\0\0`, PE32/PE32+ optional header, and all
/// section raw byte ranges fit within the downloaded file). Prevents swapping a truncated download
/// over the user's running `.exe` (which causes Windows `Unknown Hard Error` on relaunch).
fn validate_downloaded_pe_binary(
    path: &Path,
    expected_size: u64,
    content_len: u64,
) -> Result<()> {
    let file_len = std::fs::metadata(path)
        .context("Не удалось прочитать размер скачанного файла обновления")?
        .len();
    if expected_size > 0 && file_len != expected_size {
        bail!(
            "Скачанный файл обрезан: получено {file_len} Б, ожидалось {expected_size} Б"
        );
    }
    if content_len > 0 && file_len != content_len {
        bail!(
            "Скачанный файл неполный: получено {file_len} Б из {content_len} Б"
        );
    }
    if file_len < 1024 {
        bail!("Скачанный файл слишком мал для PE-образа ({file_len} Б)");
    }

    let mut f = File::open(path).context("Не удалось открыть скачанный файл для проверки PE")?;
    let header_read_len = (file_len as usize).min(16 * 1024);
    let mut hdr = vec![0u8; header_read_len];
    f.read_exact(&mut hdr)
        .context("Не удалось прочитать PE-заголовок обновления")?;

    if &hdr[0..2] != b"MZ" {
        bail!("Отсутствует DOS-сигнатура MZ");
    }
    let pe_off = u32::from_le_bytes(hdr[0x3C..0x40].try_into().unwrap_or([0; 4])) as usize;
    if pe_off < 0x40 || pe_off + 24 > hdr.len() {
        bail!("Некорректное смещение PE-заголовка ({pe_off})");
    }
    if &hdr[pe_off..pe_off + 4] != b"PE\0\0" {
        bail!("Отсутствует сигнатура PE\\0\\0");
    }
    let num_sections =
        u16::from_le_bytes(hdr[pe_off + 6..pe_off + 8].try_into().unwrap_or([0; 2])) as usize;
    let opt_hdr_size =
        u16::from_le_bytes(hdr[pe_off + 20..pe_off + 22].try_into().unwrap_or([0; 2])) as usize;
    let opt_off = pe_off + 24;
    if opt_hdr_size < 2 || opt_off + opt_hdr_size > hdr.len() {
        bail!("Повреждён Optional Header PE");
    }
    let opt_magic = u16::from_le_bytes(hdr[opt_off..opt_off + 2].try_into().unwrap_or([0; 2]));
    if opt_magic != 0x10B && opt_magic != 0x20B {
        bail!("Неизвестный формат PE Optional Header (0x{opt_magic:04X})");
    }

    let sec_table_off = opt_off + opt_hdr_size;
    let sec_table_end = sec_table_off.saturating_add(num_sections.saturating_mul(40));
    if num_sections == 0 || sec_table_end > hdr.len() {
        bail!("Повреждена таблица секций PE (секций: {num_sections})");
    }
    for i in 0..num_sections {
        let s = sec_table_off + i * 40;
        let raw_size = u32::from_le_bytes(hdr[s + 16..s + 20].try_into().unwrap_or([0; 4])) as u64;
        let raw_ptr = u32::from_le_bytes(hdr[s + 20..s + 24].try_into().unwrap_or([0; 4])) as u64;
        if raw_size > 0 && raw_ptr.saturating_add(raw_size) > file_len {
            bail!(
                "Секция PE #{i} выходит за пределы файла ({} > {file_len} Б) — бинарник повреждён",
                raw_ptr.saturating_add(raw_size)
            );
        }
    }
    Ok(())
}

/// Atomically swaps `<current_exe>` -> `<current_exe>.old`, moves `staged_new` -> `<current_exe>`,
/// and spawns the new executable with `--relaunch` (preserving original CLI arguments) so it waits
/// briefly for the old process to release the single-instance mutex and then deletes `.old`.
pub fn apply_staged_update_and_relaunch(staged_new: &Path) -> Result<()> {
    let current_exe = std::env::current_exe().context("Не удалось определить путь текущего .exe")?;
    let old_exe = sibling_with_suffix(&current_exe, ".old");

    if !staged_new.exists() {
        bail!("Файл обновления {} не найден", staged_new.display());
    }
    // Re-validate PE structure right before swap so we never replace a working binary with junk.
    validate_downloaded_pe_binary(staged_new, 0, 0)?;

    // Remove any leftover .old from an earlier update first.
    if old_exe.exists() {
        let _ = std::fs::remove_file(&old_exe);
    }

    // On Windows, a running .exe can be renamed while running, allowing the new .exe to take its place.
    match std::fs::rename(&current_exe, &old_exe) {
        Ok(()) => {
            if let Err(err) = std::fs::rename(staged_new, &current_exe) {
                // Roll back so the user is never left without the executable!
                let _ = std::fs::rename(&old_exe, &current_exe);
                return Err(err).context("Не удалось переименовать обновлённый .exe");
            }
            info!(
                exe = %current_exe.display(),
                "Swapped executable cleanly; launching updated version"
            );

            let mut cmd = Command::new(&current_exe);
            for arg in std::env::args_os().skip(1) {
                if arg != "--relaunch" {
                    cmd.arg(arg);
                }
            }
            cmd.arg("--relaunch");
            cmd.spawn()
                .context("Обновление установлено, но не удалось перезапустить rust-replay")?;
            Ok(())
        }
        Err(rename_err) => {
            // Fallback if antivirus briefly locks renaming the running binary: run a hidden
            // PowerShell one-liner that waits for our PID to exit, replaces the .exe via
            // `-LiteralPath` (safe with spaces, parentheses `(1)`, and brackets), and relaunches.
            warn!(
                error = %rename_err,
                "Direct .exe rename blocked; falling back to PID-wait PowerShell self-replace"
            );
            let script = build_ps_fallback_script(std::process::id(), staged_new, &current_exe);
            Command::new("powershell.exe")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .context("Не удалось запустить фоновый скрипт замены rust-replay.exe")?;
            Ok(())
        }
    }
}

fn build_ps_fallback_script(pid: u32, staged_new: &Path, current_exe: &Path) -> String {
    let esc = |p: &Path| p.to_string_lossy().replace('\'', "''");
    format!(
        "try {{ Wait-Process -Id {pid} -Timeout 15 -ErrorAction SilentlyContinue }} catch {{}}; \
         Start-Sleep -Milliseconds 400; \
         Move-Item -Force -LiteralPath '{}' -Destination '{}' -ErrorAction Stop; \
         Start-Process -FilePath '{}' -ArgumentList '--relaunch'",
        esc(staged_new),
        esc(current_exe),
        esc(current_exe),
    )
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

    #[test]
    fn sibling_paths_and_ps_script_preserve_parenthesized_exe_name() {
        let exe = PathBuf::from(r"C:\Users\Test\Downloads\rust-replay (1).exe");
        assert_eq!(
            sibling_with_suffix(&exe, ".old"),
            PathBuf::from(r"C:\Users\Test\Downloads\rust-replay (1).exe.old")
        );
        let staged = sibling_with_suffix(&exe, ".new");
        let script = build_ps_fallback_script(4242, &staged, &exe);
        assert!(script.contains("-LiteralPath"));
        assert!(script.contains("-ErrorAction Stop"));
        assert!(script.contains("rust-replay (1).exe"));
    }

    #[test]
    fn pe_validator_accepts_current_exe_and_rejects_truncated_download() {
        let current_exe = std::env::current_exe().expect("current_exe");
        let real_len = std::fs::metadata(&current_exe).expect("metadata").len();
        assert!(validate_downloaded_pe_binary(&current_exe, real_len, real_len).is_ok());
        assert!(
            validate_downloaded_pe_binary(&current_exe, real_len + 1024, 0).is_err(),
            "Size mismatch vs expected_size must be rejected"
        );

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let trunc_path = std::env::temp_dir().join(format!("rust-replay-trunc-{unique}.exe"));
        let mut raw = vec![0u8; 4096];
        {
            let mut src = File::open(&current_exe).expect("open current_exe");
            src.read_exact(&mut raw).expect("read header");
        }
        std::fs::write(&trunc_path, &raw).expect("write truncated exe");
        assert!(
            validate_downloaded_pe_binary(&trunc_path, 0, 0).is_err(),
            "Truncated PE whose section table points past EOF must be rejected"
        );
        let _ = std::fs::remove_file(&trunc_path);
    }
}
