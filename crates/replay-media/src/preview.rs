use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use image::{ImageBuffer, Rgba, RgbaImage, imageops::FilterType};
use tracing::{debug, warn};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFMediaBuffer, IMFSourceReader, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION, MFAudioFormat_Float, MFCreateAttributes,
    MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video,
    MFSTARTUP_FULL, MFShutdown, MFStartup, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{GUID, HSTRING, Interface};

const THUMB_WIDTH: u32 = 320;
const THUMB_HEIGHT: u32 = 180;
const PREVIEW_MAX_WIDTH: u32 = 1920;
const PREVIEW_AUDIO_RATE: u32 = 48_000;
const PREVIEW_AUDIO_CHANNELS: u16 = 2;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

/// RAII guard for COM MTA + Media Foundation on worker threads.
struct MfWorkerGuard {
    com_ok: bool,
    mf_ok: bool,
}

impl MfWorkerGuard {
    fn init() -> Result<Self> {
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK or S_FALSE both need a matching CoUninitialize; RPC_E_CHANGED_MODE does not.
        let com_ok = com_hr.is_ok();
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed in preview worker")?;
        }
        Ok(Self {
            com_ok,
            mf_ok: true,
        })
    }
}

impl Drop for MfWorkerGuard {
    fn drop(&mut self) {
        if self.mf_ok {
            unsafe {
                let _ = MFShutdown();
            }
        }
        if self.com_ok {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct OpenedReader {
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    stride: i32,
    duration_secs: f64,
}

fn open_video_reader(path: &Path) -> Result<OpenedReader> {
    if !path.exists() {
        bail!("Файл не найден: {}", path.display());
    }

    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs_opt, 2).context("MFCreateAttributes failed")?;
    }
    let attrs = attrs_opt.context("MFCreateAttributes returned None")?;
    unsafe {
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
    }

    let url = HSTRING::from(path.as_os_str());
    let reader = unsafe {
        MFCreateSourceReaderFromURL(&url, &attrs)
            .with_context(|| format!("MFCreateSourceReaderFromURL failed for {}", path.display()))?
    };

    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .context("Failed to select video stream in IMFSourceReader")?;

        let out_type = MFCreateMediaType().context("MFCreateMediaType failed")?;
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &out_type,
            )
            .context("Failed to configure MFVideoFormat_RGB32 on IMFSourceReader")?;
    }

    let (width, height, stride) = query_reader_geometry(&reader)?;
    let duration_secs = query_reader_duration_secs(&reader);

    Ok(OpenedReader {
        reader,
        width,
        height,
        stride,
        duration_secs,
    })
}

fn query_reader_geometry(reader: &IMFSourceReader) -> Result<(u32, u32, i32)> {
    let mt = unsafe {
        reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .context("GetCurrentMediaType failed")?
    };
    let packed = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE).context("Missing MF_MT_FRAME_SIZE")? };
    let width = (packed >> 32) as u32;
    let height = (packed & 0xFFFF_FFFF) as u32;
    if width == 0 || height == 0 {
        bail!("Invalid decoded video frame size: {width}x{height}");
    }
    let stride = unsafe {
        mt.GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or((width * 4) as i32)
    };
    Ok((width, height, stride))
}

fn query_reader_duration_secs(reader: &IMFSourceReader) -> f64 {
    let pv = unsafe {
        reader.GetPresentationAttribute(
            MF_SOURCE_READER_MEDIASOURCE.0 as u32,
            &MF_PD_DURATION,
        )
    };
    let Ok(pv) = pv else {
        return 0.0;
    };
    if let Ok(hns) = i64::try_from(&pv) {
        if hns > 0 {
            return hns as f64 / 10_000_000.0;
        }
    }
    if let Ok(hns) = u64::try_from(&pv) {
        if hns > 0 {
            return hns as f64 / 10_000_000.0;
        }
    }
    0.0
}

fn seek_reader_secs(reader: &IMFSourceReader, secs: f64) -> Result<()> {
    let hns = (secs.max(0.0) * 10_000_000.0).round() as i64;
    let pv = PROPVARIANT::from(hns);
    unsafe {
        reader
            .SetCurrentPosition(&GUID::zeroed(), &pv)
            .context("IMFSourceReader::SetCurrentPosition failed")
    }
}

struct DecodedRgbaFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    pts_secs: f64,
}

enum ReadFrameOutcome {
    Frame(DecodedRgbaFrame),
    EndOfStream,
}

fn read_next_rgba_frame(
    opened: &mut OpenedReader,
    max_width: u32,
) -> Result<ReadFrameOutcome> {
    for _ in 0..8 {
        let mut flags = 0u32;
        let mut timestamp_hns = 0i64;
        let mut sample_opt = None;

        unsafe {
            opened
                .reader
                .ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp_hns),
                    Some(&mut sample_opt),
                )
                .context("IMFSourceReader::ReadSample failed")?;
        }

        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
            if let Ok((w, h, s)) = query_reader_geometry(&opened.reader) {
                opened.width = w;
                opened.height = h;
                opened.stride = s;
            }
        }

        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            return Ok(ReadFrameOutcome::EndOfStream);
        }

        let Some(sample) = sample_opt else {
            continue;
        };

        let buffer: IMFMediaBuffer = unsafe {
            sample
                .ConvertToContiguousBuffer()
                .context("ConvertToContiguousBuffer failed")?
        };

        let (rgba, out_w, out_h) = extract_rgba_from_buffer(
            &buffer,
            opened.width,
            opened.height,
            opened.stride,
            max_width,
        )?;

        return Ok(ReadFrameOutcome::Frame(DecodedRgbaFrame {
            width: out_w,
            height: out_h,
            rgba,
            pts_secs: (timestamp_hns.max(0) as f64) / 10_000_000.0,
        }));
    }

    Ok(ReadFrameOutcome::EndOfStream)
}

fn extract_rgba_from_buffer(
    buffer: &IMFMediaBuffer,
    width: u32,
    height: u32,
    default_stride: i32,
    max_width: u32,
) -> Result<(Vec<u8>, u32, u32)> {
    let w = width as usize;
    let h = height as usize;

    // Prefer IMF2DBuffer::Lock2D when available because hardware decoders may return strided surfaces.
    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
        let mut scanline0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        if unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }.is_ok() && !scanline0.is_null() {
            let result = convert_bgrx_2d_to_rgba(scanline0, pitch, w, h, max_width);
            unsafe {
                let _ = buf2d.Unlock2D();
            }
            return Ok(result);
        }
    }

    let mut data_ptr = std::ptr::null_mut();
    let mut cur_len = 0u32;
    unsafe {
        buffer
            .Lock(&mut data_ptr, None, Some(&mut cur_len))
            .context("IMFMediaBuffer::Lock failed")?;
    }
    let result = if !data_ptr.is_null() && cur_len as usize >= w * h * 4 {
        let abs_stride = default_stride.unsigned_abs().max(width * 4) as usize;
        let top_down = default_stride >= 0;
        let raw = unsafe { std::slice::from_raw_parts(data_ptr as *const u8, cur_len as usize) };
        Ok(convert_bgrx_slice_to_rgba(raw, abs_stride, top_down, w, h, max_width))
    } else {
        Err(anyhow::anyhow!("Decoded RGB32 buffer smaller than expected frame"))
    };
    unsafe {
        let _ = buffer.Unlock();
    }
    result
}

fn convert_bgrx_2d_to_rgba(
    scanline0: *const u8,
    pitch: i32,
    w: usize,
    h: usize,
    max_width: u32,
) -> (Vec<u8>, u32, u32) {
    let (out_w, out_h) = compute_downscale_size(w as u32, h as u32, max_width);
    let ow = out_w as usize;
    let oh = out_h as usize;
    let mut rgba = vec![0u8; ow * oh * 4];

    if ow == w && oh == h {
        for y in 0..h {
            let src_row = unsafe { scanline0.offset((y as isize) * (pitch as isize)) };
            let dst_row = &mut rgba[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let si = x * 4;
                dst_row[si] = unsafe { *src_row.add(si + 2) };
                dst_row[si + 1] = unsafe { *src_row.add(si + 1) };
                dst_row[si + 2] = unsafe { *src_row.add(si) };
                dst_row[si + 3] = 255;
            }
        }
        return (rgba, out_w, out_h);
    }

    // Fast fixed-point bilinear downscale so 1440p/4K UI & code text stays crisp (no jagged drops).
    let scale_x = ((w as u64) << 16) / (ow as u64);
    let scale_y = ((h as u64) << 16) / (oh as u64);
    let max_x = w.saturating_sub(1);
    let max_y = h.saturating_sub(1);

    for dy in 0..oh {
        let fy = (dy as u64) * scale_y;
        let y0 = ((fy >> 16) as usize).min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let wy1 = ((fy & 0xFFFF) >> 8) as u32;
        let wy0 = 256 - wy1;
        let row0 = unsafe { scanline0.offset((y0 as isize) * (pitch as isize)) };
        let row1 = unsafe { scanline0.offset((y1 as isize) * (pitch as isize)) };
        let dst_row = &mut rgba[dy * ow * 4..(dy + 1) * ow * 4];

        for dx in 0..ow {
            let fx = (dx as u64) * scale_x;
            let x0 = ((fx >> 16) as usize).min(max_x);
            let x1 = (x0 + 1).min(max_x);
            let wx1 = ((fx & 0xFFFF) >> 8) as u32;
            let wx0 = 256 - wx1;

            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;

            let i0 = x0 * 4;
            let i1 = x1 * 4;
            unsafe {
                let b = (*row0.add(i0) as u32 * w00
                    + *row0.add(i1) as u32 * w10
                    + *row1.add(i0) as u32 * w01
                    + *row1.add(i1) as u32 * w11)
                    >> 16;
                let g = (*row0.add(i0 + 1) as u32 * w00
                    + *row0.add(i1 + 1) as u32 * w10
                    + *row1.add(i0 + 1) as u32 * w01
                    + *row1.add(i1 + 1) as u32 * w11)
                    >> 16;
                let r = (*row0.add(i0 + 2) as u32 * w00
                    + *row0.add(i1 + 2) as u32 * w10
                    + *row1.add(i0 + 2) as u32 * w01
                    + *row1.add(i1 + 2) as u32 * w11)
                    >> 16;
                let di = dx * 4;
                dst_row[di] = r as u8;
                dst_row[di + 1] = g as u8;
                dst_row[di + 2] = b as u8;
                dst_row[di + 3] = 255;
            }
        }
    }

    (rgba, out_w, out_h)
}

fn convert_bgrx_slice_to_rgba(
    raw: &[u8],
    abs_stride: usize,
    top_down: bool,
    w: usize,
    h: usize,
    max_width: u32,
) -> (Vec<u8>, u32, u32) {
    let (out_w, out_h) = compute_downscale_size(w as u32, h as u32, max_width);
    let ow = out_w as usize;
    let oh = out_h as usize;
    let mut rgba = vec![0u8; ow * oh * 4];

    if ow == w && oh == h {
        for y in 0..h {
            let row_idx = if top_down { y } else { h - 1 - y };
            let row_start = row_idx.saturating_mul(abs_stride);
            if row_start + w * 4 > raw.len() {
                continue;
            }
            let src_row = &raw[row_start..row_start + w * 4];
            let dst_row = &mut rgba[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let si = x * 4;
                dst_row[si] = src_row[si + 2];
                dst_row[si + 1] = src_row[si + 1];
                dst_row[si + 2] = src_row[si];
                dst_row[si + 3] = 255;
            }
        }
        return (rgba, out_w, out_h);
    }

    let scale_x = ((w as u64) << 16) / (ow as u64);
    let scale_y = ((h as u64) << 16) / (oh as u64);
    let max_x = w.saturating_sub(1);
    let max_y = h.saturating_sub(1);

    for dy in 0..oh {
        let fy = (dy as u64) * scale_y;
        let y0 = ((fy >> 16) as usize).min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let wy1 = ((fy & 0xFFFF) >> 8) as u32;
        let wy0 = 256 - wy1;
        let r0_idx = if top_down { y0 } else { h - 1 - y0 };
        let r1_idx = if top_down { y1 } else { h - 1 - y1 };
        let s0 = r0_idx.saturating_mul(abs_stride);
        let s1 = r1_idx.saturating_mul(abs_stride);
        if s0 + w * 4 > raw.len() || s1 + w * 4 > raw.len() {
            continue;
        }
        let row0 = &raw[s0..s0 + w * 4];
        let row1 = &raw[s1..s1 + w * 4];
        let dst_row = &mut rgba[dy * ow * 4..(dy + 1) * ow * 4];

        for dx in 0..ow {
            let fx = (dx as u64) * scale_x;
            let x0 = ((fx >> 16) as usize).min(max_x);
            let x1 = (x0 + 1).min(max_x);
            let wx1 = ((fx & 0xFFFF) >> 8) as u32;
            let wx0 = 256 - wx1;

            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;

            let i0 = x0 * 4;
            let i1 = x1 * 4;
            let b = (row0[i0] as u32 * w00
                + row0[i1] as u32 * w10
                + row1[i0] as u32 * w01
                + row1[i1] as u32 * w11)
                >> 16;
            let g = (row0[i0 + 1] as u32 * w00
                + row0[i1 + 1] as u32 * w10
                + row1[i0 + 1] as u32 * w01
                + row1[i1 + 1] as u32 * w11)
                >> 16;
            let r = (row0[i0 + 2] as u32 * w00
                + row0[i1 + 2] as u32 * w10
                + row1[i0 + 2] as u32 * w01
                + row1[i1 + 2] as u32 * w11)
                >> 16;
            let di = dx * 4;
            dst_row[di] = r as u8;
            dst_row[di + 1] = g as u8;
            dst_row[di + 2] = b as u8;
            dst_row[di + 3] = 255;
        }
    }

    (rgba, out_w, out_h)
}

fn compute_downscale_size(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if max_width == 0 || width <= max_width {
        return (width.max(1), height.max(1));
    }
    let scale = max_width as f64 / width as f64;
    let out_h = ((height as f64 * scale).round() as u32).max(1);
    (max_width, out_h)
}

// ---------------------------------------------------------------------------
// Background Thumbnail Generator & Disk Cache (`%TEMP%\rust-replay-thumbs`)
// ---------------------------------------------------------------------------

pub struct ReadyThumbnail {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

struct ThumbJob {
    path: PathBuf,
    file_size: u64,
    modified_secs: u64,
}

/// Asynchronous background thumbnail service with persistent disk cache in
/// `%TEMP%\rust-replay-thumbs` keyed by `(path, modified_time, file_size)`.
pub struct ThumbnailService {
    tx: Option<mpsc::Sender<ThumbJob>>,
    rx: mpsc::Receiver<ReadyThumbnail>,
    in_flight: HashSet<PathBuf>,
    failed: HashSet<PathBuf>,
    worker: Option<JoinHandle<()>>,
}

impl ThumbnailService {
    pub fn new(on_ready: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (job_tx, job_rx) = mpsc::channel::<ThumbJob>();
        let (ready_tx, ready_rx) = mpsc::channel::<ReadyThumbnail>();

        let cache_dir = std::env::temp_dir().join("rust-replay-thumbs");
        let _ = std::fs::create_dir_all(&cache_dir);

        let worker = thread::Builder::new()
            .name("replay-thumbs".to_string())
            .spawn(move || {
                let _mf = match MfWorkerGuard::init() {
                    Ok(g) => g,
                    Err(err) => {
                        warn!(error = %err, "ThumbnailService failed to initialize Media Foundation");
                        return;
                    }
                };

                while let Ok(job) = job_rx.recv() {
                    match load_or_generate_thumbnail(&cache_dir, &job) {
                        Ok((w, h, rgba)) => {
                            let _ = ready_tx.send(ReadyThumbnail {
                                path: job.path,
                                width: w,
                                height: h,
                                rgba,
                            });
                            on_ready();
                        }
                        Err(err) => {
                            debug!(
                                path = %job.path.display(),
                                error = %err,
                                "Failed to generate clip thumbnail"
                            );
                        }
                    }
                }
            })
            .ok();

        Self {
            tx: Some(job_tx),
            rx: ready_rx,
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            worker,
        }
    }

    pub fn request(&mut self, path: PathBuf, file_size: u64, modified: SystemTime) {
        if self.in_flight.contains(&path) || self.failed.contains(&path) {
            return;
        }
        let modified_secs = modified
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(ref tx) = self.tx {
            if tx
                .send(ThumbJob {
                    path: path.clone(),
                    file_size,
                    modified_secs,
                })
                .is_ok()
            {
                self.in_flight.insert(path);
            }
        }
    }

    pub fn poll_ready(&mut self) -> Vec<ReadyThumbnail> {
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            self.in_flight.remove(&item.path);
            out.push(item);
        }
        out
    }

    pub fn clear_tracking(&mut self) {
        self.in_flight.clear();
        self.failed.clear();
    }
}

impl Drop for ThumbnailService {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn thumbnail_cache_path(cache_dir: &Path, job: &ThumbJob) -> PathBuf {
    // Stable FNV-1a 64-bit hash over normalized path + modified timestamp + size.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let lower = job.path.to_string_lossy().to_lowercase();
    mix(&mut hash, lower.as_bytes());
    mix(&mut hash, &job.file_size.to_le_bytes());
    mix(&mut hash, &job.modified_secs.to_le_bytes());
    cache_dir.join(format!("thumb_{hash:016x}.png"))
}

fn load_or_generate_thumbnail(cache_dir: &Path, job: &ThumbJob) -> Result<(u32, u32, Vec<u8>)> {
    let cache_file = thumbnail_cache_path(cache_dir, job);
    if cache_file.exists() {
        if let Ok(img) = image::open(&cache_file) {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            if w > 0 && h > 0 {
                return Ok((w, h, rgba.into_raw()));
            }
        }
    }

    let mut opened = open_video_reader(&job.path)?;

    // Try multiple candidate timestamps (0.5s, 1.0s, 2.0s, 0.0s) so clips whose first frame
    // fails to decode or starts black (e.g. LightBrowser / fade-in) still get a crisp preview.
    let dur = opened.duration_secs;
    let mut candidates: Vec<f64> = Vec::with_capacity(4);
    for &t in &[0.5_f64, 1.0, 2.0, 0.0] {
        if t == 0.0 || dur <= 0.0 || t < dur - 0.1 {
            candidates.push(t);
        }
    }
    if candidates.is_empty() {
        candidates.push(0.0);
    }

    let mut fallback_frame: Option<DecodedRgbaFrame> = None;
    let mut chosen_frame: Option<DecodedRgbaFrame> = None;

    for &t in &candidates {
        if t > 0.01 {
            let _ = seek_reader_secs(&opened.reader, t);
        } else {
            let _ = seek_reader_secs(&opened.reader, 0.0);
        }
        if let Ok(ReadFrameOutcome::Frame(frame)) = read_next_rgba_frame(&mut opened, 640) {
            if !is_frame_nearly_black(&frame.rgba) {
                chosen_frame = Some(frame);
                break;
            }
            if fallback_frame.is_none() {
                fallback_frame = Some(frame);
            }
        }
    }

    let frame = chosen_frame
        .or(fallback_frame)
        .context("No video frames found for thumbnail")?;
    drop(opened);

    let thumb_img = fit_to_16_9_thumbnail(&frame.rgba, frame.width, frame.height)?;

    // Save to cache atomically so half-written PNGs are never read.
    let tmp_file = cache_file.with_extension("png.tmp");
    if thumb_img.save(&tmp_file).is_ok() {
        let _ = std::fs::rename(&tmp_file, &cache_file);
    }

    let (w, h) = thumb_img.dimensions();
    Ok((w, h, thumb_img.into_raw()))
}

fn is_frame_nearly_black(rgba: &[u8]) -> bool {
    let pixel_count = rgba.len() / 4;
    if pixel_count == 0 {
        return true;
    }
    let step = (pixel_count / 256).max(1);
    let mut sum = 0u64;
    let mut samples = 0u64;
    let mut idx = 0usize;
    while idx < pixel_count {
        let base = idx * 4;
        let luma = (rgba[base] as u64 * 299
            + rgba[base + 1] as u64 * 587
            + rgba[base + 2] as u64 * 114)
            / 1000;
        sum += luma;
        samples += 1;
        idx += step;
    }
    samples == 0 || (sum / samples) < 6
}

fn fit_to_16_9_thumbnail(rgba: &[u8], src_w: u32, src_h: u32) -> Result<RgbaImage> {
    let src: RgbaImage = ImageBuffer::from_raw(src_w, src_h, rgba.to_vec())
        .context("Invalid RGBA buffer dimensions for thumbnail")?;

    let src_aspect = src_w as f32 / src_h.max(1) as f32;
    let dst_aspect = THUMB_WIDTH as f32 / THUMB_HEIGHT as f32;

    if (src_aspect - dst_aspect).abs() < 0.04 {
        return Ok(image::imageops::resize(
            &src,
            THUMB_WIDTH,
            THUMB_HEIGHT,
            FilterType::Triangle,
        ));
    }

    // Preserve aspect ratio with deep charcoal bars for ultrawide or 4:3 clips.
    let (fit_w, fit_h) = if src_aspect > dst_aspect {
        let h = ((THUMB_WIDTH as f32 / src_aspect).round() as u32).clamp(1, THUMB_HEIGHT);
        (THUMB_WIDTH, h)
    } else {
        let w = ((THUMB_HEIGHT as f32 * src_aspect).round() as u32).clamp(1, THUMB_WIDTH);
        (w, THUMB_HEIGHT)
    };

    let resized = image::imageops::resize(&src, fit_w, fit_h, FilterType::Triangle);
    let mut canvas = RgbaImage::from_pixel(THUMB_WIDTH, THUMB_HEIGHT, Rgba([11, 12, 16, 255]));
    let ox = (THUMB_WIDTH - fit_w) / 2;
    let oy = (THUMB_HEIGHT - fit_h) / 2;
    image::imageops::overlay(&mut canvas, &resized, ox as i64, oy as i64);
    Ok(canvas)
}

// ---------------------------------------------------------------------------
// Built-in In-Window Video Preview Player (`IMFSourceReader` -> RGBA frames)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PreviewStateSnapshot {
    pub playing: bool,
    pub finished: bool,
    pub has_audio: bool,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
    pub error: Option<String>,
}

pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub seq: u64,
}

enum PreviewCmd {
    Play,
    Pause,
    TogglePlay,
    Seek(f64),
    Stop,
}

enum PreviewAudioCmd {
    Play,
    Pause,
    Seek { secs: f64, playing: bool },
    Stop,
}

struct SharedPreviewState {
    playing: bool,
    finished: bool,
    has_audio: bool,
    position_secs: f64,
    duration_secs: f64,
    width: u32,
    height: u32,
    frame_seq: u64,
    latest_rgba: Vec<u8>,
    error: Option<String>,
}

/// On-demand background video + WASAPI audio preview player backed by native Windows Media
/// Foundation (`IMFSourceReader`). Dropping this struct cleanly stops both decoder threads,
/// resets WASAPI immediately, and frees all COM/MF resources (zero background RAM/VRAM).
pub struct VideoPreviewPlayer {
    path: PathBuf,
    cmd_tx: mpsc::Sender<PreviewCmd>,
    stop_flag: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedPreviewState>>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    audio_thread: Option<JoinHandle<()>>,
}

impl VideoPreviewPlayer {
    pub fn open(
        path: PathBuf,
        initial_volume: f32,
        initial_muted: bool,
        on_frame: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<PreviewCmd>();
        let (audio_tx, audio_rx) = mpsc::channel::<PreviewAudioCmd>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let volume_bits = Arc::new(AtomicU32::new(initial_volume.clamp(0.0, 1.0).to_bits()));
        let muted = Arc::new(AtomicBool::new(initial_muted));
        let shared = Arc::new(Mutex::new(SharedPreviewState {
            playing: true,
            finished: false,
            has_audio: false,
            position_secs: 0.0,
            duration_secs: 0.0,
            width: 0,
            height: 0,
            frame_seq: 0,
            latest_rgba: Vec::new(),
            error: None,
        }));

        let audio_path = path.clone();
        let audio_stop = Arc::clone(&stop_flag);
        let audio_shared = Arc::clone(&shared);
        let audio_vol = Arc::clone(&volume_bits);
        let audio_muted = Arc::clone(&muted);
        let audio_notify = Arc::clone(&on_frame);

        let audio_thread = thread::Builder::new()
            .name("replay-preview-audio".to_string())
            .spawn(move || {
                run_preview_audio_thread(
                    audio_path,
                    audio_rx,
                    audio_stop,
                    audio_shared,
                    audio_vol,
                    audio_muted,
                    audio_notify,
                );
            })
            .ok();

        let thread_path = path.clone();
        let thread_stop = Arc::clone(&stop_flag);
        let thread_shared = Arc::clone(&shared);

        let thread = thread::Builder::new()
            .name("replay-preview".to_string())
            .spawn(move || {
                run_preview_thread(
                    thread_path,
                    cmd_rx,
                    audio_tx,
                    thread_stop,
                    thread_shared,
                    on_frame,
                );
            })
            .ok();

        Self {
            path,
            cmd_tx,
            stop_flag,
            shared,
            volume_bits,
            muted,
            thread,
            audio_thread,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn play(&self) {
        let _ = self.cmd_tx.send(PreviewCmd::Play);
    }

    pub fn pause(&self) {
        let _ = self.cmd_tx.send(PreviewCmd::Pause);
    }

    pub fn toggle_play(&self) {
        let _ = self.cmd_tx.send(PreviewCmd::TogglePlay);
    }

    pub fn seek(&self, secs: f64) {
        let _ = self.cmd_tx.send(PreviewCmd::Seek(secs.max(0.0)));
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> PreviewStateSnapshot {
        let g = self.shared.lock().unwrap();
        PreviewStateSnapshot {
            playing: g.playing,
            finished: g.finished,
            has_audio: g.has_audio,
            position_secs: g.position_secs,
            duration_secs: g.duration_secs,
            width: g.width,
            height: g.height,
            frame_seq: g.frame_seq,
            error: g.error.clone(),
        }
    }

    pub fn take_frame_if_newer(&self, last_seq: u64) -> Option<PreviewFrame> {
        let g = self.shared.lock().unwrap();
        if g.frame_seq == 0 || g.frame_seq == last_seq || g.latest_rgba.is_empty() {
            return None;
        }
        Some(PreviewFrame {
            width: g.width,
            height: g.height,
            rgba: g.latest_rgba.clone(),
            seq: g.frame_seq,
        })
    }
}

impl Drop for VideoPreviewPlayer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.cmd_tx.send(PreviewCmd::Stop);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        if let Some(ah) = self.audio_thread.take() {
            let _ = ah.join();
        }
    }
}

fn publish_preview_frame(
    shared: &Arc<Mutex<SharedPreviewState>>,
    frame: DecodedRgbaFrame,
    playing: bool,
    finished: bool,
    on_frame: &Arc<dyn Fn() + Send + Sync>,
) {
    {
        let mut g = shared.lock().unwrap();
        g.width = frame.width;
        g.height = frame.height;
        g.latest_rgba = frame.rgba;
        g.position_secs = frame.pts_secs;
        if frame.pts_secs > g.duration_secs {
            g.duration_secs = frame.pts_secs;
        }
        g.playing = playing;
        g.finished = finished;
        g.frame_seq = g.frame_seq.saturating_add(1);
    }
    on_frame();
}

fn run_preview_thread(
    path: PathBuf,
    cmd_rx: mpsc::Receiver<PreviewCmd>,
    audio_tx: mpsc::Sender<PreviewAudioCmd>,
    stop_flag: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedPreviewState>>,
    on_frame: Arc<dyn Fn() + Send + Sync>,
) {
    let _mf = match MfWorkerGuard::init() {
        Ok(g) => g,
        Err(err) => {
            shared.lock().unwrap().error = Some(format!("Ошибка Media Foundation: {err:#}"));
            let _ = audio_tx.send(PreviewAudioCmd::Stop);
            on_frame();
            return;
        }
    };

    let mut opened = match open_video_reader(&path) {
        Ok(r) => r,
        Err(err) => {
            shared.lock().unwrap().error = Some(format!("Не удалось открыть видео: {err:#}"));
            shared.lock().unwrap().playing = false;
            let _ = audio_tx.send(PreviewAudioCmd::Stop);
            on_frame();
            return;
        }
    };

    {
        let mut g = shared.lock().unwrap();
        g.duration_secs = opened.duration_secs;
    }

    let mut playing = true;
    let mut finished = false;
    let mut anchor_wall = Instant::now();
    let mut anchor_pts = 0.0f64;

    // Decode first frame immediately so UI paints right away.
    match read_next_rgba_frame(&mut opened, PREVIEW_MAX_WIDTH) {
        Ok(ReadFrameOutcome::Frame(frame)) => {
            anchor_pts = frame.pts_secs;
            anchor_wall = Instant::now();
            publish_preview_frame(&shared, frame, playing, false, &on_frame);
        }
        Ok(ReadFrameOutcome::EndOfStream) => {
            playing = false;
            finished = true;
            {
                let mut g = shared.lock().unwrap();
                g.playing = false;
                g.finished = true;
            }
            on_frame();
        }
        Err(err) => {
            let mut g = shared.lock().unwrap();
            g.playing = false;
            g.error = Some(format!("Ошибка декодирования: {err:#}"));
            on_frame();
            return;
        }
    }

    while !stop_flag.load(Ordering::SeqCst) {
        // Drain pending commands (coalescing rapid scrub Seek commands to the latest target).
        let mut pending_seek: Option<f64> = None;
        let mut stop_now = false;

        let handle_cmd = |cmd: PreviewCmd,
                          playing: &mut bool,
                          finished: &mut bool,
                          pending_seek: &mut Option<f64>,
                          stop_now: &mut bool,
                          anchor_wall: &mut Instant,
                          anchor_pts: &mut f64,
                          shared: &Arc<Mutex<SharedPreviewState>>| {
            match cmd {
                PreviewCmd::Stop => *stop_now = true,
                PreviewCmd::Play => {
                    if *finished {
                        *pending_seek = Some(0.0);
                        *finished = false;
                    }
                    *playing = true;
                    *anchor_pts = shared.lock().unwrap().position_secs;
                    *anchor_wall = Instant::now();
                }
                PreviewCmd::Pause => {
                    *playing = false;
                }
                PreviewCmd::TogglePlay => {
                    if *playing {
                        *playing = false;
                    } else {
                        if *finished {
                            *pending_seek = Some(0.0);
                            *finished = false;
                        }
                        *playing = true;
                        *anchor_pts = shared.lock().unwrap().position_secs;
                        *anchor_wall = Instant::now();
                    }
                }
                PreviewCmd::Seek(secs) => {
                    *pending_seek = Some(secs);
                    *finished = false;
                }
            }
        };

        if !playing {
            match cmd_rx.recv_timeout(Duration::from_millis(40)) {
                Ok(cmd) => handle_cmd(
                    cmd,
                    &mut playing,
                    &mut finished,
                    &mut pending_seek,
                    &mut stop_now,
                    &mut anchor_wall,
                    &mut anchor_pts,
                    &shared,
                ),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            handle_cmd(
                cmd,
                &mut playing,
                &mut finished,
                &mut pending_seek,
                &mut stop_now,
                &mut anchor_wall,
                &mut anchor_pts,
                &shared,
            );
        }

        if stop_now || stop_flag.load(Ordering::SeqCst) {
            break;
        }

        if let Some(target_secs) = pending_seek {
            let clamped = if opened.duration_secs > 0.0 {
                target_secs.clamp(0.0, (opened.duration_secs - 0.05).max(0.0))
            } else {
                target_secs.max(0.0)
            };
            let _ = audio_tx.send(PreviewAudioCmd::Seek {
                secs: clamped,
                playing,
            });
            if let Err(err) = seek_reader_secs(&opened.reader, clamped) {
                warn!(error = %err, target_secs = clamped, "Preview seek failed");
            } else if let Ok(ReadFrameOutcome::Frame(frame)) =
                read_next_rgba_frame(&mut opened, PREVIEW_MAX_WIDTH)
            {
                anchor_pts = frame.pts_secs;
                anchor_wall = Instant::now();
                publish_preview_frame(&shared, frame, playing, false, &on_frame);
            }
            continue;
        }

        {
            let mut g = shared.lock().unwrap();
            let play_changed = g.playing != playing;
            if play_changed || g.finished != finished {
                g.playing = playing;
                g.finished = finished;
                drop(g);
                if play_changed {
                    let _ = audio_tx.send(if playing {
                        PreviewAudioCmd::Play
                    } else {
                        PreviewAudioCmd::Pause
                    });
                }
                on_frame();
            }
        }

        if !playing {
            continue;
        }

        // Decode next frame and pace it smoothly to real-time playback speed.
        match read_next_rgba_frame(&mut opened, PREVIEW_MAX_WIDTH) {
            Ok(ReadFrameOutcome::Frame(frame)) => {
                let target_elapsed = (frame.pts_secs - anchor_pts).max(0.0);
                // Re-anchor if timestamps jump backward or by >2s.
                if frame.pts_secs < anchor_pts || target_elapsed > 2.0 {
                    anchor_pts = frame.pts_secs;
                    anchor_wall = Instant::now();
                } else {
                    loop {
                        if stop_flag.load(Ordering::SeqCst) {
                            break;
                        }
                        let elapsed = anchor_wall.elapsed().as_secs_f64();
                        let remaining = target_elapsed - elapsed;
                        if remaining <= 0.002 {
                            break;
                        }
                        let sleep_ms = (remaining * 1000.0).min(12.0).max(1.0) as u64;
                        match cmd_rx.recv_timeout(Duration::from_millis(sleep_ms)) {
                            Ok(cmd) => {
                                handle_cmd(
                                    cmd,
                                    &mut playing,
                                    &mut finished,
                                    &mut pending_seek,
                                    &mut stop_now,
                                    &mut anchor_wall,
                                    &mut anchor_pts,
                                    &shared,
                                );
                                break;
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                stop_now = true;
                                break;
                            }
                        }
                    }
                }

                if stop_now || stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                if let Some(target_secs) = pending_seek {
                    let _ = audio_tx.send(PreviewAudioCmd::Seek {
                        secs: target_secs,
                        playing,
                    });
                    let _ = seek_reader_secs(&opened.reader, target_secs);
                    if let Ok(ReadFrameOutcome::Frame(seek_frame)) =
                        read_next_rgba_frame(&mut opened, PREVIEW_MAX_WIDTH)
                    {
                        anchor_pts = seek_frame.pts_secs;
                        anchor_wall = Instant::now();
                        publish_preview_frame(&shared, seek_frame, playing, false, &on_frame);
                    }
                    continue;
                }

                if !playing {
                    let _ = audio_tx.send(PreviewAudioCmd::Pause);
                }

                publish_preview_frame(&shared, frame, playing, false, &on_frame);
            }
            Ok(ReadFrameOutcome::EndOfStream) => {
                playing = false;
                finished = true;
                let _ = audio_tx.send(PreviewAudioCmd::Pause);
                {
                    let mut g = shared.lock().unwrap();
                    g.playing = false;
                    g.finished = true;
                    if g.duration_secs > 0.0 {
                        g.position_secs = g.duration_secs;
                    }
                }
                on_frame();
            }
            Err(err) => {
                let mut g = shared.lock().unwrap();
                g.playing = false;
                g.error = Some(format!("Ошибка декодирования кадра: {err:#}"));
                let _ = audio_tx.send(PreviewAudioCmd::Pause);
                on_frame();
                break;
            }
        }
    }

    let _ = audio_tx.send(PreviewAudioCmd::Stop);
    // Explicitly drop IMFSourceReader BEFORE MfWorkerGuard calls MFShutdown/CoUninitialize.
    drop(opened);
}

// ---------------------------------------------------------------------------
// Preview Audio Thread (`MF_SOURCE_READER_FIRST_AUDIO_STREAM` -> WASAPI)
// ---------------------------------------------------------------------------

fn open_audio_reader(path: &Path) -> Result<IMFSourceReader> {
    let url = HSTRING::from(path.as_os_str());
    let reader = unsafe {
        MFCreateSourceReaderFromURL(&url, None)
            .with_context(|| format!("Audio MFCreateSourceReaderFromURL failed for {}", path.display()))?
    };

    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true)
            .context("No audio stream in clip")?;

        let out_type = MFCreateMediaType().context("MFCreateMediaType(Audio) failed")?;
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, PREVIEW_AUDIO_RATE)?;
        out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, PREVIEW_AUDIO_CHANNELS as u32)?;
        out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
        let block_align = (PREVIEW_AUDIO_CHANNELS as u32) * 4;
        out_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
        out_type.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            PREVIEW_AUDIO_RATE * block_align,
        )?;

        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                None,
                &out_type,
            )
            .context("Failed to configure Float32 48kHz stereo on audio IMFSourceReader")?;
    }

    Ok(reader)
}

fn open_wasapi_render_client() -> Result<(IAudioClient, IAudioRenderClient, u32)> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator) failed")?
    };
    let device = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("GetDefaultAudioEndpoint(eRender, eConsole) failed")?
    };
    let audio_client: IAudioClient = unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) failed")?
    };

    let block_align = PREVIEW_AUDIO_CHANNELS * 4;
    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
        nChannels: PREVIEW_AUDIO_CHANNELS,
        nSamplesPerSec: PREVIEW_AUDIO_RATE,
        nAvgBytesPerSec: PREVIEW_AUDIO_RATE * (block_align as u32),
        nBlockAlign: block_align,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    // 120 ms shared-mode render buffer with automatic Windows PCM/SRC conversion.
    let buffer_duration_hns = 1_200_000i64;
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    unsafe {
        audio_client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                buffer_duration_hns,
                0,
                &wfx,
                None,
            )
            .context("IAudioClient::Initialize(shared render) failed")?;
    }

    let buffer_frames = unsafe {
        audio_client
            .GetBufferSize()
            .context("IAudioClient::GetBufferSize failed")?
    };
    let render_client: IAudioRenderClient = unsafe {
        audio_client
            .GetService()
            .context("IAudioClient::GetService(IAudioRenderClient) failed")?
    };

    Ok((audio_client, render_client, buffer_frames))
}

fn read_audio_samples_f32(reader: &IMFSourceReader, dst: &mut VecDeque<f32>) -> Result<bool> {
    let mut flags = 0u32;
    let mut sample_opt = None;
    unsafe {
        reader
            .ReadSample(
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample_opt),
            )
            .context("Audio IMFSourceReader::ReadSample failed")?;
    }
    if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
        return Ok(false);
    }
    let Some(sample) = sample_opt else {
        return Ok(true);
    };
    let buffer: IMFMediaBuffer = unsafe {
        sample
            .ConvertToContiguousBuffer()
            .context("Audio ConvertToContiguousBuffer failed")?
    };
    let mut data_ptr = std::ptr::null_mut();
    let mut cur_len = 0u32;
    unsafe {
        buffer
            .Lock(&mut data_ptr, None, Some(&mut cur_len))
            .context("Audio IMFMediaBuffer::Lock failed")?;
    }
    if !data_ptr.is_null() && cur_len >= 4 {
        let bytes = unsafe { std::slice::from_raw_parts(data_ptr as *const u8, cur_len as usize) };
        for chunk in bytes.chunks_exact(4) {
            dst.push_back(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
    }
    unsafe {
        let _ = buffer.Unlock();
    }
    Ok(true)
}

fn stop_and_reset_wasapi(audio_client: &IAudioClient, started: &mut bool, queue: &mut VecDeque<f32>) {
    if *started {
        unsafe {
            let _ = audio_client.Stop();
        }
        *started = false;
    }
    unsafe {
        let _ = audio_client.Reset();
    }
    queue.clear();
}

fn run_preview_audio_thread(
    path: PathBuf,
    cmd_rx: mpsc::Receiver<PreviewAudioCmd>,
    stop_flag: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedPreviewState>>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    on_state: Arc<dyn Fn() + Send + Sync>,
) {
    let _mf = match MfWorkerGuard::init() {
        Ok(g) => g,
        Err(_) => return,
    };

    let reader = match open_audio_reader(&path) {
        Ok(r) => r,
        Err(err) => {
            debug!(path = %path.display(), error = %err, "Clip has no decodable audio track for preview");
            return;
        }
    };

    let (audio_client, render_client, buffer_frames) = match open_wasapi_render_client() {
        Ok(v) => v,
        Err(err) => {
            warn!(error = %err, "Failed to initialize WASAPI render client for preview");
            drop(reader);
            return;
        }
    };

    {
        shared.lock().unwrap().has_audio = true;
    }
    on_state();

    let mut playing = true;
    let mut eof = false;
    let mut wasapi_started = false;
    let mut pcm_queue: VecDeque<f32> = VecDeque::with_capacity(PREVIEW_AUDIO_RATE as usize);

    while !stop_flag.load(Ordering::SeqCst) {
        let mut stop_now = false;
        let handle = |cmd: PreviewAudioCmd,
                      stop_now: &mut bool,
                      playing: &mut bool,
                      eof: &mut bool,
                      wasapi_started: &mut bool,
                      pcm_queue: &mut VecDeque<f32>| match cmd {
            PreviewAudioCmd::Stop => *stop_now = true,
            PreviewAudioCmd::Play => {
                *playing = true;
            }
            PreviewAudioCmd::Pause => {
                *playing = false;
                stop_and_reset_wasapi(&audio_client, wasapi_started, pcm_queue);
            }
            PreviewAudioCmd::Seek {
                secs,
                playing: want_play,
            } => {
                stop_and_reset_wasapi(&audio_client, wasapi_started, pcm_queue);
                let _ = seek_reader_secs(&reader, secs);
                *eof = false;
                *playing = want_play;
            }
        };

        if !playing || eof {
            match cmd_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(cmd) => handle(
                    cmd,
                    &mut stop_now,
                    &mut playing,
                    &mut eof,
                    &mut wasapi_started,
                    &mut pcm_queue,
                ),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            handle(
                cmd,
                &mut stop_now,
                &mut playing,
                &mut eof,
                &mut wasapi_started,
                &mut pcm_queue,
            );
        }
        if stop_now || stop_flag.load(Ordering::SeqCst) {
            break;
        }
        if !playing || eof {
            continue;
        }

        let padding = unsafe { audio_client.GetCurrentPadding().unwrap_or(buffer_frames) };
        let avail_frames = buffer_frames.saturating_sub(padding);
        let needed_samples = (avail_frames as usize) * (PREVIEW_AUDIO_CHANNELS as usize);

        while !eof && pcm_queue.len() < needed_samples {
            match read_audio_samples_f32(&reader, &mut pcm_queue) {
                Ok(true) => {}
                Ok(false) => {
                    eof = true;
                    break;
                }
                Err(_) => {
                    eof = true;
                    break;
                }
            }
        }

        let ready_frames = (pcm_queue.len() / PREVIEW_AUDIO_CHANNELS as usize) as u32;
        let to_write = avail_frames.min(ready_frames);
        if to_write > 0 {
            let gain = if muted.load(Ordering::Relaxed) {
                0.0f32
            } else {
                f32::from_bits(volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
            };
            if let Ok(dst_ptr) = unsafe { render_client.GetBuffer(to_write) } {
                let sample_count = (to_write as usize) * (PREVIEW_AUDIO_CHANNELS as usize);
                let dst_slice =
                    unsafe { std::slice::from_raw_parts_mut(dst_ptr as *mut f32, sample_count) };
                for slot in dst_slice.iter_mut() {
                    let s = pcm_queue.pop_front().unwrap_or(0.0);
                    *slot = (s * gain).clamp(-1.0, 1.0);
                }
                unsafe {
                    let _ = render_client.ReleaseBuffer(to_write, 0);
                }
                if !wasapi_started {
                    if unsafe { audio_client.Start() }.is_ok() {
                        wasapi_started = true;
                    }
                }
            }
        }

        match cmd_rx.recv_timeout(Duration::from_millis(8)) {
            Ok(cmd) => handle(
                cmd,
                &mut stop_now,
                &mut playing,
                &mut eof,
                &mut wasapi_started,
                &mut pcm_queue,
            ),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    stop_and_reset_wasapi(&audio_client, &mut wasapi_started, &mut pcm_queue);
    drop(render_client);
    drop(audio_client);
    drop(reader);
}
