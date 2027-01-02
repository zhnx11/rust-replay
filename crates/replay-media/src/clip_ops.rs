use std::io::{BufRead, BufReader, Read};
use std::mem::ManuallyDrop;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{E_NOTIMPL, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncH264CABACEnable,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMF2DBuffer, IMFActivate, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager,
    IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFSinkWriter,
    IMFSourceReader, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NO_WAIT, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SAMPLE_SIZE, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_PD_DURATION,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ANY_STREAM, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_TRANSCODE_CONTAINERTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MFAudioFormat_AAC, MFAudioFormat_Float, MFAudioFormat_PCM, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL, MFMediaType_Audio,
    MFMediaType_Video, MFNominalRange_0_255, MFNominalRange_16_235, MFSampleExtension_CleanPoint,
    MFSTARTUP_FULL, MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFTranscodeContainerType_MPEG4, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
    MFVideoTransFunc_709, MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncCommonRateControlMode_UnconstrainedVBR,
    eAVEncH264VProfile_High, eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HSTRING, Interface, PWSTR};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const OFFLINE_VRAM_POOL_SIZE: usize = 32;
const OFFLINE_MAX_IN_FLIGHT: u64 = 24;
const OFFLINE_AUDIO_RATE: u32 = 48_000;
const OFFLINE_AUDIO_CHANNELS: usize = 2;

struct OpsMfGuard {
    com_ok: bool,
}

impl OpsMfGuard {
    fn init() -> Result<Self> {
        let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)
                .context("MFStartup failed in clip processing worker")?;
        }
        Ok(Self { com_ok })
    }
}

impl Drop for OpsMfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
        if self.com_ok {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClipOpResult {
    pub output_path: PathBuf,
    pub size_bytes: u64,
    pub duration_secs: f64,
}

#[derive(Debug, Clone)]
pub struct TrimRequest {
    pub src_path: PathBuf,
    pub dst_path: PathBuf,
    pub in_secs: f64,
    pub out_secs: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressMode {
    /// Manual or preset visual quality (`10..=95`, higher = sharper & less loss).
    Quality(u32),
    /// Target file size in megabytes (e.g. `10` for Discord, `25`, `50`, or custom).
    TargetSizeMb(u32),
}

/// Separate per-track export audio balance (applies to 1-track or 2-track clips).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioMixSettings {
    /// Gain multiplier for Track 1 (Game / System), `0.0..=1.5`.
    pub game_volume: f32,
    /// Gain multiplier for Track 2 (Microphone, when present), `0.0..=1.5`.
    pub mic_volume: f32,
    /// Quick mute toggle for Track 2 (Microphone).
    pub mic_muted: bool,
}

impl Default for AudioMixSettings {
    fn default() -> Self {
        Self {
            game_volume: 1.0,
            mic_volume: 1.0,
            mic_muted: false,
        }
    }
}

/// Offline compression backend selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressBackend {
    /// Fast built-in zero-copy GPU Media Foundation pipeline (zero external dependencies).
    #[default]
    HardwareGpu,
    /// Optional external `ffmpeg` CPU `libsvtav1` ultra-compression (shown only when installed).
    FfmpegSvtAv1,
}

#[derive(Debug, Clone, Copy)]
pub struct CompressPlan {
    pub out_width: u32,
    pub out_height: u32,
    pub video_bitrate_bps: u32,
    pub audio_bitrate_kbps: u32,
    pub estimated_mb: f64,
}

#[derive(Debug, Clone)]
pub struct CompressRequest {
    pub src_path: PathBuf,
    pub dst_path: PathBuf,
    pub in_secs: Option<f64>,
    pub out_secs: Option<f64>,
    pub plan: CompressPlan,
    pub audio_mix: AudioMixSettings,
    pub backend: CompressBackend,
}

static FFMPEG_SVTAV1_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Probes `ffmpeg` in `PATH` once (with `CREATE_NO_WINDOW`) and returns its path only if
/// `libsvtav1` is compiled in.
pub fn detect_ffmpeg_svtav1_path() -> Option<PathBuf> {
    FFMPEG_SVTAV1_PATH
        .get_or_init(|| {
            let out = Command::new("ffmpeg")
                .args(["-hide_banner", "-encoders"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            if stdout.contains("libsvtav1") {
                Some(PathBuf::from("ffmpeg"))
            } else {
                None
            }
        })
        .clone()
}

/// Computes target resolution, video/audio bitrate, and estimated output file size (MB)
/// for either quality-loss slider mode or target-MB mode (e.g. Discord <= 10 MB / 25 MB).
pub fn compute_compress_plan(
    duration_secs: f64,
    src_width: u32,
    src_height: u32,
    has_audio: bool,
    mode: CompressMode,
) -> CompressPlan {
    let dur = if duration_secs.is_finite() {
        duration_secs.clamp(0.5, 86_400.0)
    } else {
        1.0
    };
    let sw = if src_width >= 320 { src_width & !1 } else { 1920 };
    let sh = if src_height >= 240 { src_height & !1 } else { 1080 };

    let (video_bps, audio_kbps) = match mode {
        CompressMode::Quality(q_raw) => {
            let q = q_raw.clamp(10, 95) as f64;
            let pixels_ratio = ((sw as f64 * sh as f64) / (1920.0 * 1080.0)).clamp(0.45, 2.2);
            let norm = (q - 10.0) / 85.0;
            let base_1080_mbps = 0.9 + 16.5 * norm.powf(1.85);
            let v_bps = (base_1080_mbps * pixels_ratio.powf(0.65) * 1_000_000.0)
                .clamp(500_000.0, 40_000_000.0) as u32;
            let a_kbps = if !has_audio {
                0
            } else if q >= 75.0 {
                192
            } else if q >= 40.0 {
                128
            } else {
                96
            };
            (v_bps, a_kbps)
        }
        CompressMode::TargetSizeMb(mb_raw) => {
            // Reserve ~10% headroom for MP4 container overhead, `aac-passthrough` (192 kbps), and
            // short-clip hardware MFT PeakVBR overshoot so e.g. 10 MB / 25 MB Discord/Telegram
            // targets strictly fit (`actual_mb <= target_mb`) without rejection.
            let target_bytes = (mb_raw.clamp(2, 2000) as f64) * 1_048_576.0 * 0.90;
            let total_kbps = (target_bytes * 8.0 / dur) / 1000.0;
            let a_kbps = if !has_audio {
                0
            } else if total_kbps < 2_200.0 {
                96
            } else if total_kbps < 5_000.0 {
                128
            } else {
                160
            };
            let v_kbps = (total_kbps - a_kbps as f64).clamp(350.0, 24_000.0);
            ((v_kbps * 1000.0).round() as u32, a_kbps)
        }
    };

    // Smart resolution scaling when bitrate per pixel is tight (< 2.5 Mbps for 1440p -> 1080p,
    // < 1.8 Mbps -> 720p) so fast gameplay stays sharp instead of blocky.
    let max_h = if video_bps < 1_800_000 {
        720
    } else if video_bps < 3_500_000 {
        1080
    } else if video_bps < 8_000_000 {
        1440
    } else {
        sh
    };
    let (out_width, out_height) = if sh > max_h {
        let scale = max_h as f64 / sh as f64;
        let nw = (((sw as f64 * scale).round() as u32).max(320)) & !1;
        let nh = (max_h.max(240)) & !1;
        (nw, nh)
    } else {
        (sw, sh)
    };

    let total_bps = video_bps as f64 + (audio_kbps as f64 * 1000.0);
    // Account for ~3.5% MP4 container overhead in UI estimate.
    let estimated_mb = (total_bps * dur * 1.035) / (8.0 * 1_048_576.0);

    CompressPlan {
        out_width,
        out_height,
        video_bitrate_bps: video_bps,
        audio_bitrate_kbps: audio_kbps,
        estimated_mb,
    }
}

/// Generates a non-colliding sibling output path (e.g. `clip_trim.mp4`, `clip_trim_2.mp4`).
pub fn unique_sibling_path(src: &Path, suffix: &str) -> PathBuf {
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let first = parent.join(format!("{stem}{suffix}.mp4"));
    if !first.exists() {
        return first;
    }
    for n in 2..=999 {
        let cand = parent.join(format!("{stem}{suffix}_{n}.mp4"));
        if !cand.exists() {
            return cand;
        }
    }
    parent.join(format!("{stem}{suffix}_out.mp4"))
}

/// Helper reading the next compressed sample from a single explicit stream index on `IMFSourceReader`.
fn read_next_stream_sample(
    reader: &IMFSourceReader,
    stream_idx: u32,
) -> Result<Option<(IMFSample, i64, i64)>> {
    for _ in 0..8 {
        let mut flags = 0u32;
        let mut ts_hns = 0i64;
        let mut sample_opt = None;
        unsafe {
            reader
                .ReadSample(
                    stream_idx,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts_hns),
                    Some(&mut sample_opt),
                )
                .context("IMFSourceReader::ReadSample failed during trim")?;
        }
        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            return Ok(None);
        }
        if let Some(sample) = sample_opt {
            let dur_hns = unsafe { sample.GetSampleDuration().unwrap_or(0) }.max(0);
            return Ok(Some((sample, ts_hns, dur_hns)));
        }
    }
    Ok(None)
}

/// Performs a **100% lossless MP4 remux trim** via dedicated video + audio `IMFSourceReader`s
/// and passthrough `IMFSinkWriter` (zero video/audio re-encoding).
///
/// Crucially, video is sought to `in_hns` FIRST to discover the exact preceding IDR keyframe
/// timestamp `base_pts_hns` (`<= in_hns`), and each audio stream is then sought independently
/// to `base_pts_hns` (not `in_hns`!). This prevents the 1–4 second silent intro caused by
/// seeking a shared `IMFSourceReader` where video snaps back to the GOP keyframe while audio
/// lands at `in_hns`.
pub fn trim_clip_lossless(
    req: &TrimRequest,
    progress_permille: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    on_progress: Arc<dyn Fn() + Send + Sync>,
) -> Result<ClipOpResult> {
    if !req.src_path.exists() {
        bail!("Исходный файл не найден: {}", req.src_path.display());
    }
    let in_secs = req.in_secs.max(0.0);
    let out_secs = req.out_secs.max(in_secs + 0.2);
    let in_hns = (in_secs * 10_000_000.0).round() as i64;
    let out_hns = (out_secs * 10_000_000.0).round() as i64;
    let span_hns = (out_hns - in_hns).max(1_000_000);

    let _mf = OpsMfGuard::init()?;

    let tmp_path = req.dst_path.with_extension("trim.tmp.mp4");
    let _ = std::fs::remove_file(&tmp_path);

    let run_res = (|| -> Result<(f64, Option<f64>)> {
        let src_url = HSTRING::from(req.src_path.as_os_str());
        let video_reader: IMFSourceReader = unsafe {
            MFCreateSourceReaderFromURL(&src_url, None)
                .with_context(|| format!("Не удалось открыть клип {}", req.src_path.display()))?
        };

        // Enumerate native compressed video + audio streams (passthrough without decoding).
        let mut video_in_idx: Option<(u32, IMFMediaType)> = None;
        let mut audio_in_streams: Vec<(u32, IMFMediaType)> = Vec::new();
        unsafe {
            let _ = video_reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        }
        for idx in 0..16u32 {
            let mt = match unsafe { video_reader.GetNativeMediaType(idx, 0) } {
                Ok(t) => t,
                Err(_) => break,
            };
            let major = match unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) } {
                Ok(g) => g,
                Err(_) => continue,
            };
            if major == MFMediaType_Video && video_in_idx.is_none() {
                unsafe {
                    let _ = video_reader.SetStreamSelection(idx, true);
                }
                video_in_idx = Some((idx, mt));
            } else if major == MFMediaType_Audio && audio_in_streams.len() < 2 {
                audio_in_streams.push((idx, mt));
            }
        }

        let (vid_src_idx, vid_mt) = video_in_idx.context("В файле не найден видеопоток")?;

        let writer = create_mp4_sink_writer(&tmp_path, false)?;
        let vid_dst_idx = unsafe {
            let out_idx = writer
                .AddStream(&vid_mt)
                .context("IMFSinkWriter::AddStream(Video passthrough) failed")?;
            writer
                .SetInputMediaType(out_idx, &vid_mt, None)
                .context("IMFSinkWriter::SetInputMediaType(Video passthrough) failed")?;
            out_idx
        };

        // Open an independent `IMFSourceReader` per audio stream so we can seek audio directly to
        // video's exact landed keyframe `base_pts_hns` without any `ANY_STREAM` interleaving drops.
        struct TrimAudioStream {
            reader: IMFSourceReader,
            src_idx: u32,
            dst_idx: u32,
            next: Option<(IMFSample, i64, i64)>,
            eof: bool,
        }
        let mut audio_streams: Vec<TrimAudioStream> = Vec::new();
        for (src_idx, aud_mt) in audio_in_streams {
            let added = unsafe {
                writer.AddStream(&aud_mt).and_then(|out_idx| {
                    writer.SetInputMediaType(out_idx, &aud_mt, None)?;
                    Ok(out_idx)
                })
            };
            match added {
                Ok(dst_idx) => match unsafe { MFCreateSourceReaderFromURL(&src_url, None) } {
                    Ok(aud_reader) => {
                        unsafe {
                            let _ = aud_reader
                                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
                            let _ = aud_reader.SetStreamSelection(src_idx, true);
                        }
                        audio_streams.push(TrimAudioStream {
                            reader: aud_reader,
                            src_idx,
                            dst_idx,
                            next: None,
                            eof: false,
                        });
                    }
                    Err(err) => {
                        warn!(src_idx, error = %err, "Failed to open dedicated audio reader for trim");
                    }
                },
                Err(err) => {
                    warn!(src_idx, error = %err, "Skipping incompatible audio stream during lossless trim");
                }
            }
        }

        unsafe {
            writer
                .BeginWriting()
                .context("IMFSinkWriter::BeginWriting failed")?;
        }

        // 1. Seek video reader to `in_hns` and read the exact starting IDR keyframe first.
        let mut seek_ok = in_hns <= 500_000;
        if in_hns > 500_000 {
            let pv = PROPVARIANT::from(in_hns);
            match unsafe { video_reader.SetCurrentPosition(&GUID::zeroed(), &pv) } {
                Ok(()) => seek_ok = true,
                Err(err) => {
                    warn!(error = %err, "Seek before trim failed; scanning from start");
                }
            }
        }

        let mut next_video: Option<(IMFSample, i64, i64)> = None;
        while let Some((sample, ts_hns, dur_hns)) =
            read_next_stream_sample(&video_reader, vid_src_idx)?
        {
            if cancel.load(Ordering::Relaxed) {
                bail!("Обрезка отменена");
            }
            if seek_ok {
                // After MP4 `SetCurrentPosition` (or at 0.0), the demuxer lands directly on the
                // preceding IDR sync sample (`stss`), even if `CleanPoint` is omitted on AV1.
                next_video = Some((sample, ts_hns, dur_hns));
                break;
            }
            let is_key = unsafe {
                sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0)
            } != 0;
            if ts_hns >= in_hns && (is_key || ts_hns >= in_hns + 25_000_000) {
                next_video = Some((sample, ts_hns, dur_hns));
                break;
            }
        }

        let Some((_, base_pts_hns, _)) = next_video else {
            bail!("В выбранном диапазоне обрезки не найдено видеокадров");
        };

        // 2. Seek every audio stream directly to `base_pts_hns` (with a small 50 ms pre-roll)
        //    and advance to the first audio frame overlapping `base_pts_hns` -> audio starts at 0.0 s!
        let audio_seek_hns = (base_pts_hns - 500_000).max(0);
        for aud in &mut audio_streams {
            if audio_seek_hns > 0 {
                let pv = PROPVARIANT::from(audio_seek_hns);
                if let Err(err) = unsafe { aud.reader.SetCurrentPosition(&GUID::zeroed(), &pv) } {
                    warn!(src_idx = aud.src_idx, error = %err, "Audio seek to video keyframe failed; scanning from start");
                }
            }
            loop {
                match read_next_stream_sample(&aud.reader, aud.src_idx)? {
                    Some((sample, ts_hns, dur_hns)) => {
                        let sample_end = ts_hns.saturating_add(dur_hns.max(1));
                        if sample_end <= base_pts_hns {
                            continue;
                        }
                        aud.next = Some((sample, ts_hns, dur_hns));
                        break;
                    }
                    None => {
                        aud.eof = true;
                        break;
                    }
                }
            }
        }

        // 3. Timestamp-ordered merge of video + audio into passthrough `IMFSinkWriter`.
        let mut video_eof = false;
        let mut last_video_ts_hns: i64 = base_pts_hns;
        let mut last_video_rel_hns: i64 = 0;
        let mut video_packets_written: u64 = 0;
        let mut first_audio_rel_hns: Option<i64> = None;
        let mut last_notify = Instant::now();

        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("Обрезка отменена");
            }

            // Pick the stream with the earliest pending timestamp for clean MP4 interleaving.
            let vid_ts = next_video.as_ref().map(|(_, ts, _)| *ts);
            let mut earliest_aud: Option<(usize, i64)> = None;
            let audio_end_limit = if video_eof {
                last_video_ts_hns.saturating_add(500_000)
            } else {
                out_hns.saturating_add(500_000)
            };
            for (idx, aud) in audio_streams.iter().enumerate() {
                if let Some((_, ats, _)) = aud.next {
                    if ats <= audio_end_limit
                        && earliest_aud.is_none_or(|(_, best)| ats < best)
                    {
                        earliest_aud = Some((idx, ats));
                    }
                }
            }

            let write_audio_idx = match (vid_ts, earliest_aud) {
                (Some(vts), Some((aidx, ats))) => {
                    if ats <= vts {
                        Some(aidx)
                    } else {
                        None
                    }
                }
                (None, Some((aidx, _))) => Some(aidx),
                (Some(_), None) => None,
                (None, None) => break,
            };

            if let Some(aidx) = write_audio_idx {
                let aud = &mut audio_streams[aidx];
                if let Some((sample, ts_hns, _)) = aud.next.take() {
                    let rel_pts = (ts_hns - base_pts_hns).max(0);
                    if first_audio_rel_hns.is_none() {
                        first_audio_rel_hns = Some(rel_pts);
                    }
                    unsafe {
                        let _ = sample.SetSampleTime(rel_pts);
                        let _ = writer.WriteSample(aud.dst_idx, &sample);
                    }
                    if !aud.eof {
                        match read_next_stream_sample(&aud.reader, aud.src_idx)? {
                            Some(next_s) => aud.next = Some(next_s),
                            None => aud.eof = true,
                        }
                    }
                }
            } else if let Some((sample, ts_hns, _)) = next_video.take() {
                if ts_hns > out_hns && video_packets_written > 0 {
                    video_eof = true;
                    continue;
                }
                let rel_pts = (ts_hns - base_pts_hns).max(0);
                last_video_ts_hns = ts_hns;
                last_video_rel_hns = rel_pts;
                unsafe {
                    let _ = sample.SetSampleTime(rel_pts);
                    writer
                        .WriteSample(vid_dst_idx, &sample)
                        .context("IMFSinkWriter::WriteSample(Video) failed")?;
                }
                video_packets_written += 1;

                let frac = ((ts_hns - base_pts_hns).max(0) as f64
                    / (out_hns - base_pts_hns).max(span_hns) as f64)
                    .clamp(0.0, 0.99);
                progress_permille.store((frac * 1000.0) as u32, Ordering::Relaxed);
                if last_notify.elapsed() >= Duration::from_millis(60) {
                    last_notify = Instant::now();
                    on_progress();
                }

                if !video_eof {
                    match read_next_stream_sample(&video_reader, vid_src_idx)? {
                        Some(next_v) => next_video = Some(next_v),
                        None => video_eof = true,
                    }
                }
            }
        }

        if video_packets_written == 0 {
            bail!("В выбранном диапазоне обрезки не найдено видеокадров");
        }

        unsafe {
            writer
                .Finalize()
                .context("IMFSinkWriter::Finalize failed after trim")?;
        }
        drop(writer);
        drop(audio_streams);
        drop(video_reader);

        let actual_dur = (last_video_rel_hns as f64 / 10_000_000.0).max(0.1);
        let first_aud_ms = first_audio_rel_hns.map(|h| h as f64 / 10_000.0);
        Ok((actual_dur, first_aud_ms))
    })();

    let (duration_secs, first_audio_ms) = match run_res {
        Ok(d) => d,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    // Atomic replacement (if replacing original, remove destination first after closing preview).
    if req.dst_path.exists() {
        std::fs::remove_file(&req.dst_path).with_context(|| {
            format!(
                "Не удалось заменить исходный файл {} (возможно, он открыт другой программой)",
                req.dst_path.display()
            )
        })?;
    }
    if let Err(err) = std::fs::rename(&tmp_path, &req.dst_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "Не удалось сохранить обрезанный клип в {}",
                req.dst_path.display()
            )
        });
    }

    let size_bytes = std::fs::metadata(&req.dst_path).map(|m| m.len()).unwrap_or(0);
    progress_permille.store(1000, Ordering::Relaxed);
    on_progress();

    info!(
        src = %req.src_path.display(),
        dst = %req.dst_path.display(),
        in_secs = format_args!("{:.2}", in_secs),
        out_secs = format_args!("{:.2}", out_secs),
        duration_secs = format_args!("{:.2}", duration_secs),
        first_audio_ms = format_args!("{:.1}", first_audio_ms.unwrap_or(-1.0)),
        size_mb = format_args!("{:.2}", size_bytes as f64 / (1024.0 * 1024.0)),
        "Lossless clip trim completed cleanly"
    );

    Ok(ClipOpResult {
        output_path: req.dst_path.clone(),
        size_bytes,
        duration_secs,
    })
}

/// Transcodes and compresses an MP4 clip at maximum hardware speed using:
/// 1. **Zero-copy VRAM GPU pipeline** (`DXVA IMFSourceReader` -> `ID3D11VideoProcessor` NV12
///    scaler -> pipelined offline Hardware MFT with `AVLowLatencyMode=false`, `QualityVsSpeed=85`,
///    `PeakConstrainedVBR`, `CABAC` -> passthrough `IMFSinkWriter`), with multi-track audio mixing.
/// 2. **Optional `ffmpeg` `libsvtav1`** backend when explicitly requested by the user.
/// 3. **Automatic fallback** to legacy `IMFSinkWriter` (HW then Windows software H.264) on older GPUs.
pub fn compress_clip(
    req: &CompressRequest,
    progress_permille: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    on_progress: Arc<dyn Fn() + Send + Sync>,
) -> Result<ClipOpResult> {
    if !req.src_path.exists() {
        bail!("Исходный файл не найден: {}", req.src_path.display());
    }

    let t0 = Instant::now();
    let tmp_path = req.dst_path.with_extension("compress.tmp.mp4");
    let _ = std::fs::remove_file(&tmp_path);

    let (duration_secs, backend_used) = if req.backend == CompressBackend::FfmpegSvtAv1 {
        match compress_clip_ffmpeg_svtav1(req, &tmp_path, &progress_permille, &cancel, &on_progress)
        {
            Ok(d) => (d, "ffmpeg-svtav1"),
            Err(err) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
        }
    } else {
        let _mf = OpsMfGuard::init()?;

        let run_res = match compress_clip_gpu_zero_copy_pass(
            req,
            &tmp_path,
            &progress_permille,
            &cancel,
            &on_progress,
        ) {
            Ok(d) => Ok((d, "gpu-zero-copy")),
            Err(gpu_err) if !cancel.load(Ordering::Relaxed) => {
                warn!(
                    error = %format!("{gpu_err:#}"),
                    "Zero-copy GPU offline compression unavailable; falling back to legacy IMFSinkWriter pass"
                );
                let _ = std::fs::remove_file(&tmp_path);
                progress_permille.store(0, Ordering::Relaxed);
                match compress_clip_legacy_cpu_pass(
                    req,
                    &tmp_path,
                    true,
                    &progress_permille,
                    &cancel,
                    &on_progress,
                ) {
                    Ok(d) => Ok((d, "legacy-hw-sinkwriter")),
                    Err(hw_err) if !cancel.load(Ordering::Relaxed) => {
                        warn!(
                            error = %format!("{hw_err:#}"),
                            "Legacy HW IMFSinkWriter pass failed; retrying with Windows software H.264 encoder"
                        );
                        let _ = std::fs::remove_file(&tmp_path);
                        progress_permille.store(0, Ordering::Relaxed);
                        compress_clip_legacy_cpu_pass(
                            req,
                            &tmp_path,
                            false,
                            &progress_permille,
                            &cancel,
                            &on_progress,
                        )
                        .map(|d| (d, "software-h264"))
                    }
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        };

        match run_res {
            Ok(pair) => pair,
            Err(err) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
        }
    };

    if req.dst_path.exists() {
        if let Err(err) = std::fs::remove_file(&req.dst_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).with_context(|| {
                format!(
                    "Не удалось заменить исходный файл {} (возможно, он открыт другой программой)",
                    req.dst_path.display()
                )
            });
        }
    }
    if let Err(err) = std::fs::rename(&tmp_path, &req.dst_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "Не удалось сохранить сжатый клип в {}",
                req.dst_path.display()
            )
        });
    }

    let size_bytes = std::fs::metadata(&req.dst_path).map(|m| m.len()).unwrap_or(0);
    let elapsed_secs = t0.elapsed().as_secs_f64();
    progress_permille.store(1000, Ordering::Relaxed);
    on_progress();

    info!(
        backend = backend_used,
        src = %req.src_path.display(),
        dst = %req.dst_path.display(),
        out_res = format_args!("{}x{}", req.plan.out_width, req.plan.out_height),
        video_kbps = req.plan.video_bitrate_bps / 1000,
        audio_kbps = req.plan.audio_bitrate_kbps,
        duration_secs = format_args!("{:.2}", duration_secs),
        elapsed_secs = format_args!("{:.2}", elapsed_secs),
        speed_x = format_args!("{:.1}x", duration_secs / elapsed_secs.max(0.01)),
        size_mb = format_args!("{:.2}", size_bytes as f64 / (1024.0 * 1024.0)),
        "Clip compression completed cleanly"
    );

    Ok(ClipOpResult {
        output_path: req.dst_path.clone(),
        size_bytes,
        duration_secs,
    })
}

/// Runs the untouched v0.4.5 legacy CPU/IMFSinkWriter pass directly for apples-to-apples
/// BEFORE vs AFTER benchmarking in `--test-compress`.
pub fn compress_clip_legacy_for_benchmark(
    req: &CompressRequest,
    progress_permille: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    on_progress: Arc<dyn Fn() + Send + Sync>,
) -> Result<ClipOpResult> {
    if !req.src_path.exists() {
        bail!("Исходный файл не найден: {}", req.src_path.display());
    }
    let _mf = OpsMfGuard::init()?;
    let tmp_path = req.dst_path.with_extension("legacy.tmp.mp4");
    let _ = std::fs::remove_file(&tmp_path);
    let dur = match compress_clip_legacy_cpu_pass(
        req,
        &tmp_path,
        true,
        &progress_permille,
        &cancel,
        &on_progress,
    ) {
        Ok(d) => d,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };
    if req.dst_path.exists() {
        let _ = std::fs::remove_file(&req.dst_path);
    }
    if let Err(err) = std::fs::rename(&tmp_path, &req.dst_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    let size_bytes = std::fs::metadata(&req.dst_path).map(|m| m.len()).unwrap_or(0);
    Ok(ClipOpResult {
        output_path: req.dst_path.clone(),
        size_bytes,
        duration_secs: dur,
    })
}

// ---------------------------------------------------------------------------
// Zero-Copy GPU Offline Transcoder (DXVA -> VideoProcessor NV12 -> Offline HW MFT -> MP4)
// ---------------------------------------------------------------------------

struct SendTex(ID3D11Texture2D);
unsafe impl Send for SendTex {}

struct SendDxgiMgr(IMFDXGIDeviceManager);
unsafe impl Send for SendDxgiMgr {}

struct OfflineVideoJob {
    tex: SendTex,
    pts_hns: i64,
    dur_hns: i64,
}

struct OfflineEncodedPacket {
    data: Vec<u8>,
    pts_hns: i64,
    dur_hns: i64,
    is_keyframe: bool,
}

struct OfflineGpuScaler {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    dxgi_manager: IMFDXGIDeviceManager,
    enumerator: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    cached_in_views: Vec<((usize, u32), ID3D11VideoProcessorInputView)>,
    cfg_src_w: u32,
    cfg_src_h: u32,
    cfg_vis_w: u32,
    cfg_vis_h: u32,
    cfg_out_w: u32,
    cfg_out_h: u32,
    cfg_full_range: bool,
    pool_idx: usize,
    frame_idx: u32,
}

impl OfflineGpuScaler {
    fn new() -> Result<Self> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut dev_opt: Option<ID3D11Device> = None;
        let mut ctx_opt: Option<ID3D11DeviceContext> = None;
        let mut selected = D3D_FEATURE_LEVEL::default();
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev_opt),
                Some(&mut selected),
                Some(&mut ctx_opt),
            )
            .context("D3D11CreateDevice(offline GPU compress) failed")?;
        }
        let device = dev_opt.context("D3D11CreateDevice returned None")?;
        let context = ctx_opt.context("D3D11CreateDevice context returned None")?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let video_device: ID3D11VideoDevice = device.cast()?;
        let video_context: ID3D11VideoContext = context.cast()?;

        let mut token = 0u32;
        let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut token, &mut mgr_opt)?;
        }
        let dxgi_manager = mgr_opt.context("MFCreateDXGIDeviceManager returned None")?;
        unsafe {
            dxgi_manager.ResetDevice(&device, token)?;
        }

        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            dxgi_manager,
            enumerator: None,
            processor: None,
            pool: Vec::new(),
            cached_in_views: Vec::with_capacity(32),
            cfg_src_w: 0,
            cfg_src_h: 0,
            cfg_vis_w: 0,
            cfg_vis_h: 0,
            cfg_out_w: 0,
            cfg_out_h: 0,
            cfg_full_range: false,
            pool_idx: 0,
            frame_idx: 0,
        })
    }

    fn clear_input_views(&mut self) {
        self.cached_in_views.clear();
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
    }

    fn release_resources(&mut self) {
        self.clear_input_views();
        self.pool.clear();
        self.processor = None;
        self.enumerator = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_processor(
        &mut self,
        src_w: u32,
        src_h: u32,
        vis_w: u32,
        vis_h: u32,
        out_w: u32,
        out_h: u32,
        full_range: bool,
    ) -> Result<()> {
        if self.processor.is_some()
            && self.cfg_src_w == src_w
            && self.cfg_src_h == src_h
            && self.cfg_vis_w == vis_w
            && self.cfg_vis_h == vis_h
            && self.cfg_out_w == out_w
            && self.cfg_out_h == out_h
            && self.cfg_full_range == full_range
        {
            return Ok(());
        }

        self.release_resources();

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe {
            self.video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .context("CreateVideoProcessorEnumerator(offline NV12) failed")?
        };
        let processor = unsafe {
            self.video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor(offline NV12) failed")?
        };

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };

        let mut pool = Vec::with_capacity(OFFLINE_VRAM_POOL_SIZE);
        for _ in 0..OFFLINE_VRAM_POOL_SIZE {
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&tex_desc, None, Some(&mut tex_opt))
                    .context("CreateTexture2D(offline NV12 pool) failed")?;
            }
            let tex = tex_opt.context("CreateTexture2D(offline NV12) returned None")?;
            let mut view_opt: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                self.video_device
                    .CreateVideoProcessorOutputView(&tex, &enumerator, &vpov_desc, Some(&mut view_opt))
                    .context("CreateVideoProcessorOutputView(offline NV12) failed")?;
            }
            let view = view_opt.context("CreateVideoProcessorOutputView returned None")?;
            pool.push((tex, view));
        }

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: vis_w.min(src_w) as i32,
            bottom: vis_h.min(src_h) as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: out_w as i32,
            bottom: out_h as i32,
        };

        unsafe {
            self.video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.video_context
                .VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            self.video_context
                .VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            self.video_context
                .VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
            self.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            if let Ok(vc1) = self.video_context.cast::<ID3D11VideoContext1>() {
                let cs = if full_range {
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709
                } else {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                };
                vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, cs);
                vc1.VideoProcessorSetOutputColorSpace1(&processor, cs);
            } else {
                let nom_range = if full_range { 2u32 } else { 1u32 };
                let cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (nom_range << 4),
                };
                self.video_context
                    .VideoProcessorSetStreamColorSpace(&processor, 0, &cs);
                self.video_context
                    .VideoProcessorSetOutputColorSpace(&processor, &cs);
            }
        }

        self.enumerator = Some(enumerator);
        self.processor = Some(processor);
        self.pool = pool;
        self.cfg_src_w = src_w;
        self.cfg_src_h = src_h;
        self.cfg_vis_w = vis_w;
        self.cfg_vis_h = vis_h;
        self.cfg_out_w = out_w;
        self.cfg_out_h = out_h;
        self.cfg_full_range = full_range;
        self.pool_idx = 0;
        Ok(())
    }

    fn blit_dxva_sample_to_nv12(
        &mut self,
        sample: &IMFSample,
        vis_w: u32,
        vis_h: u32,
        out_w: u32,
        out_h: u32,
        full_range: bool,
    ) -> Result<ID3D11Texture2D> {
        let buf = unsafe {
            sample
                .GetBufferByIndex(0)
                .context("IMFSample::GetBufferByIndex(0) failed")?
        };
        let dxgi_buf: IMFDXGIBuffer = buf
            .cast()
            .context("Decoded sample is not a DXVA IMFDXGIBuffer surface")?;
        let mut raw_tex: *mut std::ffi::c_void = std::ptr::null_mut();
        unsafe {
            dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex)?;
        }
        if raw_tex.is_null() {
            bail!("DXVA IMFDXGIBuffer returned null ID3D11Texture2D");
        }
        let src_tex: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
        let subresource_idx = unsafe { dxgi_buf.GetSubresourceIndex().unwrap_or(0) };

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut desc) };
        if desc.Width < 2 || desc.Height < 2 {
            bail!("Invalid DXVA decoded texture dimensions {}x{}", desc.Width, desc.Height);
        }

        let eff_w = vis_w.clamp(2, desc.Width);
        let eff_h = vis_h.clamp(2, desc.Height);
        self.ensure_processor(
            desc.Width,
            desc.Height,
            eff_w,
            eff_h,
            out_w,
            out_h,
            full_range,
        )?;

        let idx = self.pool_idx;
        self.pool_idx = (self.pool_idx + 1) % self.pool.len();
        let (out_tex, out_view) = &self.pool[idx];

        // Fast path: when source is already 1:1 NV12 with no scaling needed (e.g. 1440p -> 1440p
        // in Balanced / High presets), copy directly via hardware VRAM DMA (`CopySubresourceRegion`)
        // instead of running a full `ID3D11VideoProcessor::VideoProcessorBlt` shader pass!
        // Explicitly verify D3D11 NV12 CopySubresourceRegion invariants (even box, single mip/sample,
        // valid array slice) so odd/non-standard decoder surfaces fall through safely to VideoProcessorBlt.
        if desc.Format == DXGI_FORMAT_NV12
            && desc.MipLevels == 1
            && desc.SampleDesc.Count == 1
            && subresource_idx < desc.ArraySize.max(1)
            && eff_w == out_w
            && eff_h == out_h
            && out_w.is_multiple_of(2)
            && out_h.is_multiple_of(2)
            && desc.Width >= out_w
            && desc.Height >= out_h
        {
            let src_box = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: out_w,
                bottom: out_h,
                back: 1,
            };
            unsafe {
                self.context.CopySubresourceRegion(
                    out_tex,
                    0,
                    0,
                    0,
                    0,
                    &src_tex,
                    subresource_idx,
                    Some(&src_box),
                );
                self.context.Flush();
            }
            self.frame_idx = self.frame_idx.wrapping_add(1);
            return Ok(out_tex.clone());
        }

        let key = (raw_tex as usize, subresource_idx);
        let in_view = if let Some((_, v)) = self.cached_in_views.iter().find(|(k, _)| *k == key) {
            v.clone()
        } else {
            let enumerator = self.enumerator.as_ref().context("Missing VP enumerator")?;
            let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: subresource_idx,
                    },
                },
            };
            let mut view_opt = None;
            unsafe {
                self.video_device
                    .CreateVideoProcessorInputView(&src_tex, enumerator, &vpiv_desc, Some(&mut view_opt))
                    .context("CreateVideoProcessorInputView(offline) failed")?;
            }
            let view = view_opt.context("CreateVideoProcessorInputView returned None")?;
            if self.cached_in_views.len() >= 32 {
                self.cached_in_views.clear();
            }
            self.cached_in_views.push((key, view.clone()));
            view
        };

        let processor = self.processor.as_ref().context("Missing VideoProcessor")?;

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(in_view)),
            ..Default::default()
        };
        let blt_res = unsafe {
            self.video_context.VideoProcessorBlt(
                processor,
                out_view,
                self.frame_idx,
                std::slice::from_ref(&stream),
            )
        };
        let mut stream = stream;
        unsafe {
            ManuallyDrop::drop(&mut stream.pInputSurface);
            ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
        }
        blt_res.context("VideoProcessorBlt(offline NV12->NV12) failed")?;
        self.frame_idx = self.frame_idx.wrapping_add(1);

        // Flush GPU queue so the dedicated MFT encoder thread sees the completed NV12 surface.
        unsafe {
            self.context.Flush();
        }
        Ok(out_tex.clone())
    }
}

impl Drop for OfflineGpuScaler {
    fn drop(&mut self) {
        self.release_resources();
    }
}

/// Selects a fast hardware `CODECAPI_AVEncCommonQualityVsSpeed` tier for offline GPU compression.
/// On AMD AMF MFTs (`AMDh264Encoder` / `AMDh265Encoder`), `QualityVsSpeed >= 74` (previously `85`)
/// activates slow multi-pass Pre-Analysis (~0.8x realtime at 1440p60 on RX 9070 XT). Keeping AMD
/// at `50` and NVIDIA/Intel at `60` unlocks multi-x VCN/NVENC/QSV throughput while preserving
/// PeakConstrainedVBR + 2s VBV + CABAC visual sharpness.
#[inline]
fn select_offline_quality_vs_speed(mft_name: &str) -> u32 {
    let lower = mft_name.to_ascii_lowercase();
    if lower.contains("amd") || lower.contains("radeon") {
        50
    } else {
        60
    }
}

/// Dedicated offline hardware video MFT (`H.264 High` -> `HEVC Main`) configured for fast,
/// high-efficiency offline transcoding (`PeakConstrainedVBR`, 2s VBV, `CABAC=true`, monotonic
/// `DefaultBPictureCount=0` for 100% seekable MP4s, fast vendor-tuned `QualityVsSpeed`).
/// Completely isolated from real-time `encoder.rs` / `engine.rs`.
struct OfflineHwMft {
    mft: Option<IMFTransform>,
    event_gen: Option<IMFMediaEventGenerator>,
    activate: IMFActivate,
    mft_name: String,
    #[allow(dead_code)]
    subtype: GUID,
    out_w: u32,
    out_h: u32,
    fps_num: u32,
    fps_den: u32,
    bitrate_bps: u32,
    full_range: bool,
    in_stream_id: u32,
    out_stream_id: u32,
    is_async: bool,
    mft_provides_samples: bool,
    out_buf_size: u32,
    pending_input_reqs: u32,
    output_media_type: IMFMediaType,
    output_type_finalized: bool,
    drained: bool,
}

impl OfflineHwMft {
    #[allow(clippy::too_many_arguments)]
    fn new(
        dxgi_manager: &IMFDXGIDeviceManager,
        out_w: u32,
        out_h: u32,
        fps_num: u32,
        fps_den: u32,
        bitrate_bps: u32,
        gop_frames: u32,
        full_range: bool,
    ) -> Result<Self> {
        let mut last_err: Option<anyhow::Error> = None;
        for (subtype, profile, label) in [
            (
                MFVideoFormat_H264,
                Some(eAVEncH264VProfile_High.0 as u32),
                "H.264",
            ),
            (
                MFVideoFormat_HEVC,
                Some(eAVEncH265VProfile_Main_420_8.0 as u32),
                "HEVC",
            ),
        ] {
            let candidates = enumerate_hw_video_mfts(subtype)?;
            for (name, act) in candidates {
                match Self::try_init(
                    act,
                    name.clone(),
                    dxgi_manager,
                    subtype,
                    profile,
                    out_w,
                    out_h,
                    fps_num,
                    fps_den,
                    bitrate_bps,
                    gop_frames,
                    full_range,
                ) {
                    Ok(enc) => {
                        let qvs = select_offline_quality_vs_speed(&enc.mft_name);
                        info!(
                            codec = label,
                            mft = %enc.mft_name,
                            out_res = format_args!("{out_w}x{out_h}"),
                            video_kbps = bitrate_bps / 1000,
                            qvs,
                            is_async = enc.is_async,
                            "Offline zero-copy GPU MFT ready (PeakVBR, fast HW QualityVsSpeed)"
                        );
                        return Ok(enc);
                    }
                    Err(err) => {
                        debug!(codec = label, mft = %name, error = %err, "Offline HW MFT candidate failed");
                        last_err = Some(err);
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("No working offline hardware MFT found")))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_init(
        activate: IMFActivate,
        mft_name: String,
        dxgi_manager: &IMFDXGIDeviceManager,
        subtype: GUID,
        profile: Option<u32>,
        out_w: u32,
        out_h: u32,
        fps_num: u32,
        fps_den: u32,
        bitrate_bps: u32,
        gop_frames: u32,
        full_range: bool,
    ) -> Result<Self> {
        let mft: IMFTransform = unsafe { activate.ActivateObject()? };
        let init_res = (|| -> Result<Self> {
            let attrs = unsafe { mft.GetAttributes()? };
            let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) } != 0;
            if is_async {
                unsafe {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                }
            }
            unsafe {
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_manager.as_raw() as usize)
                    .context("Offline MFT_MESSAGE_SET_D3D_MANAGER failed")?;
            }

            let mut in_ids = [0u32; 1];
            let mut out_ids = [0u32; 1];
            let (in_stream_id, out_stream_id) =
                match unsafe { mft.GetStreamIDs(&mut in_ids, &mut out_ids) } {
                    Ok(()) => (in_ids[0], out_ids[0]),
                    Err(e) if e.code() == E_NOTIMPL => (0, 0),
                    Err(e) => return Err(e.into()),
                };

            Self::apply_offline_codec_api(&mft, &mft_name, subtype, bitrate_bps, gop_frames);

            let out_mt = build_compressed_video_type_with_range(
                subtype,
                profile,
                out_w,
                out_h,
                fps_num,
                fps_den,
                bitrate_bps,
                full_range,
                false,
            )?;
            if unsafe { mft.SetOutputType(out_stream_id, &out_mt, 0) }.is_err() {
                let relaxed = build_compressed_video_type_with_range(
                    subtype,
                    None,
                    out_w,
                    out_h,
                    fps_num,
                    fps_den,
                    bitrate_bps,
                    full_range,
                    true,
                )?;
                unsafe { mft.SetOutputType(out_stream_id, &relaxed, 0)? };
            }

            let in_mt = build_nv12_media_type_with_range(out_w, out_h, fps_num, fps_den, full_range, false)?;
            if unsafe { mft.SetInputType(in_stream_id, &in_mt, 0) }.is_err() {
                let relaxed =
                    build_nv12_media_type_with_range(out_w, out_h, fps_num, fps_den, full_range, true)?;
                unsafe { mft.SetInputType(in_stream_id, &relaxed, 0)? };
            }

            Self::apply_offline_codec_api(&mft, &mft_name, subtype, bitrate_bps, gop_frames);

            let out_info = unsafe { mft.GetOutputStreamInfo(out_stream_id)? };
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let mft_provides_samples = (out_info.dwFlags & provides) != 0;

            let event_gen = if is_async {
                Some(mft.cast::<IMFMediaEventGenerator>()?)
            } else {
                None
            };

            unsafe {
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            }

            let current_out = Self::snapshot_output_type(
                &mft,
                out_stream_id,
                fps_num,
                fps_den,
                full_range,
            )?;

            Ok(Self {
                mft: Some(mft),
                event_gen,
                activate: activate.clone(),
                mft_name,
                subtype,
                out_w,
                out_h,
                fps_num,
                fps_den,
                bitrate_bps,
                full_range,
                in_stream_id,
                out_stream_id,
                is_async,
                mft_provides_samples,
                out_buf_size: out_info.cbSize.max(1024 * 1024),
                pending_input_reqs: 0,
                output_media_type: current_out,
                output_type_finalized: false,
                drained: false,
            })
        })();

        if init_res.is_err() {
            unsafe {
                let _ = activate.ShutdownObject();
            }
        }
        init_res
    }

    fn apply_offline_codec_api(
        mft: &IMFTransform,
        mft_name: &str,
        subtype: GUID,
        bitrate_bps: u32,
        gop_frames: u32,
    ) {
        let Ok(api) = mft.cast::<ICodecAPI>() else {
            return;
        };
        let max_bps = ((bitrate_bps as u64) * 115 / 100).min(u32::MAX as u64) as u32;
        let vbv_bytes = ((bitrate_bps as u64) * 2 / 8).clamp(256 * 1024, 24 * 1024 * 1024) as u32;
        let target_qvs: u32 = select_offline_quality_vs_speed(mft_name);
        let low_latency = false;

        unsafe {
            // PeakConstrainedVBR (best quality-per-MB under target size caps), fallback UnconstrainedVBR -> CBR.
            if api
                .SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32),
                )
                .is_err()
                && api
                    .SetValue(
                        &CODECAPI_AVEncCommonRateControlMode,
                        &VARIANT::from(eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32),
                    )
                    .is_err()
            {
                let _ = api.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
            }
            let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate_bps));
            let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(max_bps));
            let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(vbv_bytes));
            let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(gop_frames));
            // Keep B-frames = 0 for guaranteed monotonic PTS == DTS & universal MP4 seeking.
            let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
            // Offline mode: PeakVBR + 2s VBV + CABAC + highest full-speed hardware quality tier.
            let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(low_latency));
            if api
                .SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &VARIANT::from(target_qvs))
                .is_err()
            {
                let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &VARIANT::from(70u32));
            }
            if subtype == MFVideoFormat_H264 {
                let _ = api.SetValue(&CODECAPI_AVEncH264CABACEnable, &VARIANT::from(true));
            }
        }
    }

    fn snapshot_output_type(
        mft: &IMFTransform,
        out_stream_id: u32,
        fps_num: u32,
        fps_den: u32,
        full_range: bool,
    ) -> Result<IMFMediaType> {
        let cur = unsafe { mft.GetOutputCurrentType(out_stream_id)? };
        let cloned = unsafe { MFCreateMediaType()? };
        unsafe {
            cur.CopyAllItems(&cloned)?;
            let _ = cloned.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = cloned.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = cloned.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            let _ = cloned.SetUINT32(
                &MF_MT_VIDEO_NOMINAL_RANGE,
                if full_range {
                    MFNominalRange_0_255.0 as u32
                } else {
                    MFNominalRange_16_235.0 as u32
                },
            );
            if cloned.GetUINT64(&MF_MT_FRAME_RATE).is_err() {
                let _ = cloned.SetUINT64(&MF_MT_FRAME_RATE, pack_pair(fps_num, fps_den));
            }
            if cloned.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO).is_err() {
                let _ = cloned.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_pair(1, 1));
            }
        }
        Ok(cloned)
    }

    fn encode_surface(
        &mut self,
        tex: &ID3D11Texture2D,
        pts_hns: i64,
        dur_hns: i64,
        out_pkts: &mut Vec<OfflineEncodedPacket>,
    ) -> Result<()> {
        if self.is_async {
            self.poll_async_nonblocking(out_pkts)?;
            while self.pending_input_reqs == 0 {
                self.wait_async_event(out_pkts)?;
            }
        }

        let sample = unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
            let buf2d: IMF2DBuffer = buffer.cast()?;
            let len = buf2d.GetContiguousLength()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_hns)?;
            sample.SetSampleDuration(dur_hns)?;
            sample
        };

        let mft = self.mft.as_ref().context("Offline MFT shut down")?;
        unsafe {
            mft.ProcessInput(self.in_stream_id, &sample, 0)
                .with_context(|| {
                    format!(
                        "Offline MFT ProcessInput failed ({} {}x{} @ {} kbps)",
                        self.mft_name,
                        self.out_w,
                        self.out_h,
                        self.bitrate_bps / 1000
                    )
                })?;
        }
        if self.is_async {
            self.pending_input_reqs = self.pending_input_reqs.saturating_sub(1);
            self.poll_async_nonblocking(out_pkts)?;
        } else {
            while self.pull_one_output(out_pkts)? {}
        }
        Ok(())
    }

    fn drain(&mut self, out_pkts: &mut Vec<OfflineEncodedPacket>) -> Result<()> {
        if self.drained {
            return Ok(());
        }
        self.drained = true;
        let Some(ref mft) = self.mft else {
            return Ok(());
        };
        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        if self.is_async {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let Some(ref eg) = self.event_gen else {
                    break;
                };
                match unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(ev) => {
                        let ty = unsafe { ev.GetType()? };
                        if ty == METransformHaveOutput.0 as u32 {
                            self.pull_one_output(out_pkts)?;
                        } else if ty == METransformDrainComplete.0 as u32 {
                            break;
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        } else {
            while self.pull_one_output(out_pkts)? {}
        }
        Ok(())
    }

    fn poll_async_nonblocking(&mut self, out_pkts: &mut Vec<OfflineEncodedPacket>) -> Result<()> {
        loop {
            let Some(ref eg) = self.event_gen else {
                return Ok(());
            };
            match unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    let ty = unsafe { ev.GetType()? };
                    self.handle_event(ty, out_pkts)?;
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn wait_async_event(&mut self, out_pkts: &mut Vec<OfflineEncodedPacket>) -> Result<()> {
        let eg = self.event_gen.as_ref().context("Missing event generator")?;
        let ev = unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
        let ty = unsafe { ev.GetType()? };
        self.handle_event(ty, out_pkts)
    }

    fn handle_event(&mut self, ty: u32, out_pkts: &mut Vec<OfflineEncodedPacket>) -> Result<()> {
        if ty == METransformNeedInput.0 as u32 {
            self.pending_input_reqs += 1;
        } else if ty == METransformHaveOutput.0 as u32 {
            self.pull_one_output(out_pkts)?;
        }
        Ok(())
    }

    fn pull_one_output(&mut self, out_pkts: &mut Vec<OfflineEncodedPacket>) -> Result<bool> {
        let prealloc = if self.mft_provides_samples {
            None
        } else {
            unsafe {
                let s = MFCreateSample()?;
                let b = MFCreateMemoryBuffer(self.out_buf_size)?;
                s.AddBuffer(&b)?;
                Some(s)
            }
        };
        let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.out_stream_id,
            pSample: ManuallyDrop::new(prealloc),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        let mft = self.mft.as_ref().context("Offline MFT shut down")?;
        let res = unsafe { mft.ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status) };
        let sample_opt = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
        let _events = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };

        match res {
            Ok(()) => {
                if (out_buf.dwStatus & MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE.0 as u32) != 0 {
                    if let Ok(mt) = Self::snapshot_output_type(
                        mft,
                        self.out_stream_id,
                        self.fps_num,
                        self.fps_den,
                        self.full_range,
                    ) {
                        self.output_media_type = mt;
                    }
                }
                if let Some(sample) = sample_opt {
                    if !self.output_type_finalized {
                        if let Ok(mt) = Self::snapshot_output_type(
                            mft,
                            self.out_stream_id,
                            self.fps_num,
                            self.fps_den,
                            self.full_range,
                        ) {
                            self.output_media_type = mt;
                        }
                        self.output_type_finalized = true;
                    }
                    let pkt = extract_offline_packet(&sample, self.fps_num, self.fps_den)?;
                    if !pkt.data.is_empty() {
                        out_pkts.push(pkt);
                    }
                    return Ok(true);
                }
                Ok(false)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let new_mt = unsafe { mft.GetOutputAvailableType(self.out_stream_id, 0)? };
                unsafe { mft.SetOutputType(self.out_stream_id, &new_mt, 0)? };
                if let Ok(mt) = Self::snapshot_output_type(
                    mft,
                    self.out_stream_id,
                    self.fps_num,
                    self.fps_den,
                    self.full_range,
                ) {
                    self.output_media_type = mt;
                }
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for OfflineHwMft {
    fn drop(&mut self) {
        if !self.drained {
            let mut sink = Vec::new();
            let _ = self.drain(&mut sink);
        }
        if let Some(ref mft) = self.mft {
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
        }
        self.event_gen.take();
        self.mft.take();
        unsafe {
            let _ = self.activate.ShutdownObject();
        }
    }
}

fn extract_offline_packet(
    sample: &IMFSample,
    fps_num: u32,
    fps_den: u32,
) -> Result<OfflineEncodedPacket> {
    let default_dur = ((10_000_000u64 * fps_den as u64) / fps_num.max(1) as u64).max(1) as i64;
    let pts_hns = unsafe { sample.GetSampleTime().unwrap_or(0) };
    let dur_hns = unsafe { sample.GetSampleDuration().unwrap_or(default_dur) };
    let is_keyframe =
        unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) } != 0;
    let buf = unsafe { sample.ConvertToContiguousBuffer()? };
    let mut ptr = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe { buf.Lock(&mut ptr, None, Some(&mut len))? };
    let data = if !ptr.is_null() && len > 0 {
        unsafe { std::slice::from_raw_parts(ptr, len as usize).to_vec() }
    } else {
        Vec::new()
    };
    unsafe {
        let _ = buf.Unlock();
    }
    Ok(OfflineEncodedPacket {
        data,
        pts_hns,
        dur_hns,
        is_keyframe,
    })
}

fn enumerate_hw_video_mfts(output_subtype: GUID) -> Result<Vec<(String, IMFActivate)>> {
    let info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_subtype,
    };
    let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&info),
            &mut ptr,
            &mut count,
        )?;
    }
    let mut out = Vec::with_capacity(count as usize);
    if !ptr.is_null() {
        let slice = unsafe { std::slice::from_raw_parts_mut(ptr, count as usize) };
        for slot in slice.iter_mut() {
            if let Some(act) = slot.take() {
                if let Ok(attrs) = act.cast::<IMFAttributes>() {
                    let name = read_attr_string(&attrs, &MFT_FRIENDLY_NAME_Attribute)
                        .unwrap_or_else(|| "<HW MFT>".to_string());
                    out.push((name, act));
                }
            }
        }
        unsafe { CoTaskMemFree(Some(ptr as *const _)) };
    }
    Ok(out)
}

fn read_attr_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut ptr = PWSTR::null();
    let mut len = 0u32;
    if unsafe { attrs.GetAllocatedString(key, &mut ptr, &mut len) }.is_err() || ptr.is_null() {
        return None;
    }
    let text = unsafe {
        let slice = std::slice::from_raw_parts(ptr.0, len as usize);
        String::from_utf16_lossy(slice)
    };
    unsafe { CoTaskMemFree(Some(ptr.0 as *const _)) };
    Some(text)
}

/// Decoded and mixed 48 kHz stereo PCM-16 audio anchored to its exact source timestamp `start_hns`
/// (with internal timestamp gaps > 5 ms filled with silence and overlaps trimmed).
struct MixedAudioTrack {
    start_hns: i64,
    pcm: Vec<i16>,
}

#[inline]
fn hns_to_audio_frames(hns: i64) -> usize {
    if hns <= 0 {
        return 0;
    }
    (((hns as f64) / 10_000_000.0) * (OFFLINE_AUDIO_RATE as f64)).round() as usize
}

#[inline]
fn audio_frames_to_hns(frames: usize) -> i64 {
    ((frames as i128 * 10_000_000i128) / (OFFLINE_AUDIO_RATE as i128)) as i64
}

/// Aligns a decoded `MixedAudioTrack` to the exact `video_origin_hns` (timestamp of the very first
/// encoded video frame normalized to `pts = 0`) so video and audio start at the identical instant:
/// - If audio starts later than video (`audio.start_hns > video_origin_hns`), prepends exact silence.
/// - If audio starts earlier than video (`audio.start_hns < video_origin_hns`), trims leading samples.
/// - Optionally caps trailing audio to `max_duration_hns` so audio never runs far past video.
fn align_audio_pcm_to_video_origin(
    audio: MixedAudioTrack,
    video_origin_hns: i64,
    max_duration_hns: Option<i64>,
) -> Vec<i16> {
    if audio.pcm.is_empty() {
        return Vec::new();
    }
    let delta_hns = audio.start_hns - video_origin_hns;
    let mut aligned = if delta_hns > 0 {
        // Guard against absurd/corrupted metadata gaps (> 30 s).
        let pad_frames = hns_to_audio_frames(delta_hns.min(300_000_000));
        let pad_samples = pad_frames * OFFLINE_AUDIO_CHANNELS;
        let mut out = Vec::with_capacity(pad_samples + audio.pcm.len());
        out.resize(pad_samples, 0i16);
        out.extend_from_slice(&audio.pcm);
        out
    } else if delta_hns < 0 {
        let trim_frames = hns_to_audio_frames(-delta_hns);
        let trim_samples = (trim_frames * OFFLINE_AUDIO_CHANNELS).min(audio.pcm.len());
        audio.pcm[trim_samples..].to_vec()
    } else {
        audio.pcm
    };

    if let Some(max_dur) = max_duration_hns {
        let max_samples = hns_to_audio_frames(max_dur.max(0)) * OFFLINE_AUDIO_CHANNELS;
        if aligned.len() > max_samples {
            aligned.truncate(max_samples);
        }
    }
    aligned
}

/// Decodes 1 or 2 audio streams from `src_path` in `[in_hns, out_hns]` into a timestamp-anchored
/// 48 kHz stereo `MixedAudioTrack` using `AudioMixSettings` (Game + Mic gains & Mic mute).
/// Preserves exact sample timing across leading offsets and mid-stream gaps so audio never leads
/// video after re-encoding. Returns `Ok(None)` if the clip has no audio or all tracks are muted.
fn decode_and_mix_audio_pcm16(
    src_path: &Path,
    in_hns: i64,
    out_hns: Option<i64>,
    mix: AudioMixSettings,
    cancel: &AtomicBool,
    extra_cancel: Option<&AtomicBool>,
) -> Result<Option<MixedAudioTrack>> {
    let is_cancelled = || {
        cancel.load(Ordering::Relaxed)
            || extra_cancel.is_some_and(|c| c.load(Ordering::Relaxed))
    };
    let _mf = OpsMfGuard::init()?;
    let url = HSTRING::from(src_path.as_os_str());
    let reader: IMFSourceReader = unsafe { MFCreateSourceReaderFromURL(&url, None)? };

    let mut audio_ids: Vec<u32> = Vec::new();
    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
    }
    for idx in 0..16u32 {
        let Ok(mt) = (unsafe { reader.GetNativeMediaType(idx, 0) }) else {
            break;
        };
        if let Ok(major) = unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) } {
            if major == MFMediaType_Audio && audio_ids.len() < 2 {
                audio_ids.push(idx);
            }
        }
    }
    if audio_ids.is_empty() {
        return Ok(None);
    }

    let game_gain = mix.game_volume.clamp(0.0, 1.5);
    let mic_gain = if mix.mic_muted {
        0.0
    } else {
        mix.mic_volume.clamp(0.0, 1.5)
    };
    let use_t1 = game_gain > 0.001;
    let use_t2 = audio_ids.len() >= 2 && mic_gain > 0.001;
    if !use_t1 && !use_t2 {
        return Ok(None);
    }

    let float_mt = build_float32_48k_stereo_type()?;
    let mut active_tracks: Vec<(u32, f32)> = Vec::new();
    if use_t1 {
        let id = audio_ids[0];
        if unsafe {
            reader.SetStreamSelection(id, true).is_ok()
                && reader.SetCurrentMediaType(id, None, &float_mt).is_ok()
        } {
            active_tracks.push((id, game_gain));
        }
    }
    if use_t2 {
        let id = audio_ids[1];
        if unsafe {
            reader.SetStreamSelection(id, true).is_ok()
                && reader.SetCurrentMediaType(id, None, &float_mt).is_ok()
        } {
            active_tracks.push((id, mic_gain));
        }
    }
    if active_tracks.is_empty() {
        return Ok(None);
    }

    if in_hns > 500_000 {
        let pv = PROPVARIANT::from(in_hns);
        let _ = unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pv) };
    }

    // Tolerance for small AAC frame rounding jitter before inserting silence / trimming overlap.
    const GAP_TOLERANCE_HNS: i64 = 50_000; // 5 ms

    // Fast 1-track streaming path: encode Float32 -> PCM16 directly without allocating an
    // intermediate full-clip `Vec<f32>` (~66% less peak RAM for single-track clips).
    if active_tracks.len() == 1 {
        let (target_id, gain) = active_tracks[0];
        let mut mixed_i16: Vec<i16> = Vec::with_capacity(48_000 * 2 * 10);
        let mut track_start_hns: Option<i64> = None;
        loop {
            if is_cancelled() {
                bail!("Сжатие отменено");
            }
            let mut s_idx = 0u32;
            let mut flags = 0u32;
            let mut ts_hns = 0i64;
            let mut sample_opt = None;
            unsafe {
                reader.ReadSample(
                    target_id,
                    0,
                    Some(&mut s_idx),
                    Some(&mut flags),
                    Some(&mut ts_hns),
                    Some(&mut sample_opt),
                )?;
            }
            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                break;
            }
            let Some(sample) = sample_opt else {
                continue;
            };
            if out_hns.is_some_and(|end| ts_hns > end + 500_000) {
                break;
            }

            let buf: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer()? };
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            unsafe { buf.Lock(&mut ptr, None, Some(&mut len))? };
            if !ptr.is_null() && len >= 4 {
                let raw = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
                let total_frames = (raw.len() / 4) / OFFLINE_AUDIO_CHANNELS;
                let sample_end_hns = ts_hns + audio_frames_to_hns(total_frames);
                if sample_end_hns > in_hns {
                    let mut skip_frames = if ts_hns < in_hns {
                        hns_to_audio_frames(in_hns - ts_hns)
                    } else {
                        0
                    }
                    .min(total_frames);
                    let max_frames = if let Some(end) = out_hns {
                        if sample_end_hns > end {
                            hns_to_audio_frames((end - ts_hns).max(0))
                        } else {
                            total_frames
                        }
                    } else {
                        total_frames
                    }
                    .min(total_frames);

                    if max_frames > skip_frames {
                        let chunk_start_hns = ts_hns + audio_frames_to_hns(skip_frames);
                        let origin = *track_start_hns.get_or_insert(chunk_start_hns);
                        let cur_frames = mixed_i16.len() / OFFLINE_AUDIO_CHANNELS;
                        let expected_hns = origin + audio_frames_to_hns(cur_frames);
                        let drift_hns = chunk_start_hns - expected_hns;
                        if drift_hns > GAP_TOLERANCE_HNS {
                            let pad_frames = hns_to_audio_frames(drift_hns.min(100_000_000));
                            mixed_i16.resize(mixed_i16.len() + pad_frames * OFFLINE_AUDIO_CHANNELS, 0);
                        } else if drift_hns < -GAP_TOLERANCE_HNS {
                            let overlap_frames = hns_to_audio_frames(-drift_hns);
                            skip_frames = skip_frames.saturating_add(overlap_frames).min(max_frames);
                        }

                        if max_frames > skip_frames {
                            let start_byte = skip_frames * OFFLINE_AUDIO_CHANNELS * 4;
                            let end_byte = max_frames * OFFLINE_AUDIO_CHANNELS * 4;
                            for chunk in raw[start_byte..end_byte].chunks_exact(4) {
                                let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                                let sum = if v.is_finite() { v * gain } else { 0.0 };
                                let clamped = if sum.abs() > 0.95 {
                                    sum.signum() * (0.95 + 0.05 * ((sum.abs() - 0.95) * 4.0).tanh())
                                } else {
                                    sum
                                }
                                .clamp(-1.0, 1.0);
                                mixed_i16.push((clamped * 32767.0).round() as i16);
                            }
                        }
                    }
                }
            }
            unsafe {
                let _ = buf.Unlock();
            }
        }
        drop(reader);
        return Ok(if mixed_i16.is_empty() {
            None
        } else {
            Some(MixedAudioTrack {
                start_hns: track_start_hns.unwrap_or(in_hns),
                pcm: mixed_i16,
            })
        });
    }

    let mut tracks_f32: Vec<Vec<f32>> = vec![Vec::with_capacity(48_000 * 2 * 10); active_tracks.len()];
    let mut track_starts_hns: Vec<Option<i64>> = vec![None; active_tracks.len()];
    let mut tracks_done: Vec<bool> = vec![false; active_tracks.len()];

    loop {
        if is_cancelled() {
            bail!("Сжатие отменено");
        }
        if tracks_done.iter().all(|&d| d) {
            break;
        }
        let mut s_idx = 0u32;
        let mut flags = 0u32;
        let mut ts_hns = 0i64;
        let mut sample_opt = None;
        unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_ANY_STREAM.0 as u32,
                0,
                Some(&mut s_idx),
                Some(&mut flags),
                Some(&mut ts_hns),
                Some(&mut sample_opt),
            )?;
        }
        let Some(pos) = active_tracks.iter().position(|&(id, _)| id == s_idx) else {
            continue;
        };
        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            tracks_done[pos] = true;
            continue;
        }
        let Some(sample) = sample_opt else {
            continue;
        };
        if out_hns.is_some_and(|end| ts_hns > end + 500_000) {
            tracks_done[pos] = true;
            continue;
        }

        let buf: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer()? };
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { buf.Lock(&mut ptr, None, Some(&mut len))? };
        if !ptr.is_null() && len >= 4 {
            let raw = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
            let total_frames = (raw.len() / 4) / OFFLINE_AUDIO_CHANNELS;
            let sample_end_hns = ts_hns + audio_frames_to_hns(total_frames);
            if sample_end_hns > in_hns {
                let mut skip_frames = if ts_hns < in_hns {
                    hns_to_audio_frames(in_hns - ts_hns)
                } else {
                    0
                }
                .min(total_frames);
                let max_frames = if let Some(end) = out_hns {
                    if sample_end_hns > end {
                        hns_to_audio_frames((end - ts_hns).max(0))
                    } else {
                        total_frames
                    }
                } else {
                    total_frames
                }
                .min(total_frames);

                if max_frames > skip_frames {
                    let chunk_start_hns = ts_hns + audio_frames_to_hns(skip_frames);
                    let origin = *track_starts_hns[pos].get_or_insert(chunk_start_hns);
                    let dst = &mut tracks_f32[pos];
                    let cur_frames = dst.len() / OFFLINE_AUDIO_CHANNELS;
                    let expected_hns = origin + audio_frames_to_hns(cur_frames);
                    let drift_hns = chunk_start_hns - expected_hns;
                    if drift_hns > GAP_TOLERANCE_HNS {
                        let pad_frames = hns_to_audio_frames(drift_hns.min(100_000_000));
                        dst.resize(dst.len() + pad_frames * OFFLINE_AUDIO_CHANNELS, 0.0);
                    } else if drift_hns < -GAP_TOLERANCE_HNS {
                        let overlap_frames = hns_to_audio_frames(-drift_hns);
                        skip_frames = skip_frames.saturating_add(overlap_frames).min(max_frames);
                    }

                    if max_frames > skip_frames {
                        let start_byte = skip_frames * OFFLINE_AUDIO_CHANNELS * 4;
                        let end_byte = max_frames * OFFLINE_AUDIO_CHANNELS * 4;
                        for chunk in raw[start_byte..end_byte].chunks_exact(4) {
                            let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                            dst.push(if v.is_finite() { v } else { 0.0 });
                        }
                    }
                }
            }
        }
        unsafe {
            let _ = buf.Unlock();
        }
    }

    drop(reader);

    let Some(common_start_hns) = track_starts_hns.iter().copied().flatten().min() else {
        return Ok(None);
    };
    let track_sample_offsets: Vec<usize> = track_starts_hns
        .iter()
        .map(|s| {
            let delta = s.unwrap_or(common_start_hns).saturating_sub(common_start_hns);
            hns_to_audio_frames(delta.min(300_000_000)) * OFFLINE_AUDIO_CHANNELS
        })
        .collect();
    let max_samples = tracks_f32
        .iter()
        .enumerate()
        .map(|(idx, v)| track_sample_offsets[idx] + v.len())
        .max()
        .unwrap_or(0);
    if max_samples == 0 {
        return Ok(None);
    }

    let mut mixed_i16 = Vec::with_capacity(max_samples);
    for i in 0..max_samples {
        let mut sum = 0.0f32;
        for (t_idx, &(_, gain)) in active_tracks.iter().enumerate() {
            let off = track_sample_offsets[t_idx];
            if i >= off {
                if let Some(&s) = tracks_f32[t_idx].get(i - off) {
                    sum += s * gain;
                }
            }
        }
        // Soft limiter prevents harsh digital clipping when game + mic peak together.
        let clamped = if sum.abs() > 0.95 {
            sum.signum() * (0.95 + 0.05 * ((sum.abs() - 0.95) * 4.0).tanh())
        } else {
            sum
        }
        .clamp(-1.0, 1.0);
        mixed_i16.push((clamped * 32767.0).round() as i16);
    }

    Ok(Some(MixedAudioTrack {
        start_hns: common_start_hns,
        pcm: mixed_i16,
    }))
}

fn write_compressed_video_packet(
    writer: &IMFSinkWriter,
    stream_idx: u32,
    pkt: &OfflineEncodedPacket,
) -> Result<()> {
    let len = u32::try_from(pkt.data.len()).context("Encoded packet > u32::MAX")?;
    unsafe {
        let buf = MFCreateMemoryBuffer(len)?;
        let mut ptr = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(pkt.data.as_ptr(), ptr, pkt.data.len());
        buf.Unlock()?;
        buf.SetCurrentLength(len)?;

        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(pkt.pts_hns)?;
        sample.SetSampleDuration(pkt.dur_hns)?;
        if pkt.is_keyframe {
            let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
        }
        writer.WriteSample(stream_idx, &sample)?;
    }
    Ok(())
}

struct SendOfflineMediaType(IMFMediaType);
unsafe impl Send for SendOfflineMediaType {}

struct PassthroughAudioTrack {
    media_type: SendOfflineMediaType,
    packets: Vec<OfflineEncodedPacket>,
}

enum OfflineAudioPayload {
    Pcm(MixedAudioTrack),
    PassthroughAac(PassthroughAudioTrack),
}

impl OfflineAudioPayload {
    fn is_non_empty(&self) -> bool {
        match self {
            OfflineAudioPayload::Pcm(m) => !m.pcm.is_empty(),
            OfflineAudioPayload::PassthroughAac(p) => !p.packets.is_empty(),
        }
    }

    fn mode_label(&self) -> &'static str {
        match self {
            OfflineAudioPayload::Pcm(_) => "pcm-reencode",
            OfflineAudioPayload::PassthroughAac(_) => "aac-passthrough",
        }
    }
}

/// Checks whether a clip's single AAC audio stream can be copied losslessly without decoding and
/// re-encoding (e.g. `Balanced` / `High` presets where `audio_bitrate_kbps >= 128` and default
/// 1.0x volume balance is selected). Tight Discord presets (`< 128 kbps`) and 2-track mixes still
/// decode and re-encode to hit their target size or custom audio balance.
#[inline]
fn should_try_aac_passthrough(audio_bitrate_kbps: u32, audio_mix: AudioMixSettings) -> bool {
    audio_bitrate_kbps >= 128 && (audio_mix.game_volume - 1.0).abs() < 0.01
}

/// Attempts zero-decode AAC packet extraction when the source has exactly 1 compatible AAC audio
/// stream (`<= 256 kbps`). Returns `Ok(None)` when remixing or re-encoding is needed so caller
/// falls back transparently to `decode_and_mix_audio_pcm16`.
fn try_extract_passthrough_aac(
    src_path: &Path,
    in_hns: i64,
    out_hns: Option<i64>,
    cancel: &Arc<AtomicBool>,
    child_cancel: Option<&AtomicBool>,
) -> Result<Option<PassthroughAudioTrack>> {
    let is_cancelled = || {
        cancel.load(Ordering::Relaxed)
            || child_cancel.is_some_and(|c| c.load(Ordering::Relaxed))
    };
    let src_url = HSTRING::from(src_path.as_os_str());
    let reader: IMFSourceReader = unsafe { MFCreateSourceReaderFromURL(&src_url, None)? };

    let mut audio_streams: Vec<(u32, IMFMediaType)> = Vec::new();
    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
    }
    for idx in 0..16u32 {
        let mt = match unsafe { reader.GetNativeMediaType(idx, 0) } {
            Ok(t) => t,
            Err(_) => break,
        };
        if unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) }.ok() == Some(MFMediaType_Audio) {
            audio_streams.push((idx, mt));
        }
    }

    if audio_streams.len() != 1 {
        return Ok(None);
    }
    let (stream_idx, native_mt) = audio_streams.remove(0);
    if unsafe { native_mt.GetGUID(&MF_MT_SUBTYPE) }.ok() != Some(MFAudioFormat_AAC) {
        return Ok(None);
    }
    // MP4 IMFSinkWriter passthrough requires raw AAC payload (`MF_MT_AAC_PAYLOAD_TYPE == 0`),
    // valid channel count, and valid sample rate; ADTS or malformed headers fall back to PCM re-encode.
    let payload_type = unsafe { native_mt.GetUINT32(&MF_MT_AAC_PAYLOAD_TYPE).unwrap_or(0) };
    let channels = unsafe { native_mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0) };
    let sample_rate = unsafe { native_mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0) };
    if payload_type != 0 || channels == 0 || sample_rate == 0 {
        return Ok(None);
    }
    let avg_bps = unsafe { native_mt.GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND).unwrap_or(0) }
        .saturating_mul(8);
    if avg_bps > 256_000 {
        return Ok(None);
    }

    let cloned_mt = unsafe { MFCreateMediaType()? };
    unsafe {
        native_mt.CopyAllItems(&cloned_mt)?;
        reader.SetStreamSelection(stream_idx, true)?;
    }

    if in_hns > 500_000 {
        let pv = PROPVARIANT::from((in_hns - 500_000).max(0));
        let _ = unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pv) };
    }

    let mut packets: Vec<OfflineEncodedPacket> = Vec::with_capacity(2048);
    let default_aac_dur: i64 = 213_333; // ~21.33 ms (1024 samples @ 48 kHz)
    loop {
        if is_cancelled() {
            bail!("Сжатие отменено");
        }
        let mut flags = 0u32;
        let mut ts_hns = 0i64;
        let mut sample_opt = None;
        unsafe {
            reader.ReadSample(
                stream_idx,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts_hns),
                Some(&mut sample_opt),
            )?;
        }
        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            continue;
        };
        let dur_hns = unsafe { sample.GetSampleDuration().unwrap_or(default_aac_dur) }.max(1);
        if ts_hns + dur_hns <= in_hns - 500_000 {
            continue;
        }
        if out_hns.is_some_and(|end| ts_hns > end + 500_000) {
            break;
        }
        let buf = unsafe { sample.ConvertToContiguousBuffer()? };
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { buf.Lock(&mut ptr, None, Some(&mut len))? };
        if !ptr.is_null() && len > 0 {
            let data = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize).to_vec() };
            packets.push(OfflineEncodedPacket {
                data,
                pts_hns: ts_hns,
                dur_hns,
                is_keyframe: true,
            });
        }
        unsafe {
            let _ = buf.Unlock();
        }
    }
    drop(reader);

    if packets.is_empty() {
        return Ok(None);
    }
    Ok(Some(PassthroughAudioTrack {
        media_type: SendOfflineMediaType(cloned_mt),
        packets,
    }))
}

fn prepare_offline_audio_payload(
    src_path: &Path,
    in_hns: i64,
    out_hns: Option<i64>,
    audio_bitrate_kbps: u32,
    audio_mix: AudioMixSettings,
    cancel: &Arc<AtomicBool>,
    child_cancel: Option<&AtomicBool>,
) -> Result<Option<OfflineAudioPayload>> {
    let _mf = OpsMfGuard::init()?;
    if should_try_aac_passthrough(audio_bitrate_kbps, audio_mix) {
        match try_extract_passthrough_aac(src_path, in_hns, out_hns, cancel, child_cancel) {
            Ok(Some(pt)) => {
                debug!(
                    packets = pt.packets.len(),
                    "Using zero-reencode AAC audio passthrough for offline compression"
                );
                return Ok(Some(OfflineAudioPayload::PassthroughAac(pt)));
            }
            Ok(None) => {}
            Err(err) => {
                if cancel.load(Ordering::Relaxed)
                    || child_cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                {
                    return Err(err);
                }
                debug!(error = %err, "AAC passthrough probe failed; falling back to PCM audio re-encode");
            }
        }
    }
    Ok(decode_and_mix_audio_pcm16(
        src_path,
        in_hns,
        out_hns,
        audio_mix,
        cancel,
        child_cancel,
    )?
    .map(OfflineAudioPayload::Pcm))
}

fn write_passthrough_aac_to_writer(
    writer: &IMFSinkWriter,
    aud_stream_idx: u32,
    track: &PassthroughAudioTrack,
    video_origin_hns: i64,
    max_duration_hns: Option<i64>,
) -> Result<()> {
    let mut last_pts: i64 = -1;
    for pkt in &track.packets {
        // Align to the nearest AAC frame boundary (`±10.6 ms` max quantization at 48 kHz) so a
        // straddling packet before `video_origin_hns` never overlaps packet 1 in MP4 `stts`.
        if pkt.pts_hns.saturating_add(pkt.dur_hns / 2) < video_origin_hns {
            continue;
        }
        let mut rel_pts = pkt.pts_hns.saturating_sub(video_origin_hns).max(0);
        if max_duration_hns.is_some_and(|lim| rel_pts > lim) {
            break;
        }
        if rel_pts <= last_pts {
            rel_pts = last_pts + 1;
        }
        last_pts = rel_pts;
        let len = u32::try_from(pkt.data.len()).context("AAC packet > u32::MAX")?;
        unsafe {
            let buf = MFCreateMemoryBuffer(len)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(pkt.data.as_ptr(), ptr, pkt.data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(len)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(rel_pts)?;
            sample.SetSampleDuration(pkt.dur_hns)?;
            writer.WriteSample(aud_stream_idx, &sample)?;
        }
    }
    Ok(())
}

fn write_mixed_audio_pcm16_to_writer(
    writer: &IMFSinkWriter,
    aud_stream_idx: u32,
    pcm: &[i16],
) -> Result<()> {
    // 960 stereo frames (20 ms @ 48 kHz) per IMFSample for smooth AAC encoding.
    const CHUNK_FRAMES: usize = 960;
    const CHUNK_SAMPLES: usize = CHUNK_FRAMES * OFFLINE_AUDIO_CHANNELS;
    let mut frame_cursor: u64 = 0;

    for chunk in pcm.chunks(CHUNK_SAMPLES) {
        let frames = (chunk.len() / OFFLINE_AUDIO_CHANNELS) as u64;
        if frames == 0 {
            break;
        }
        let byte_len = (chunk.len() * 2) as u32;
        let pts_hns = ((frame_cursor * 10_000_000) / OFFLINE_AUDIO_RATE as u64) as i64;
        let dur_hns = ((frames * 10_000_000) / OFFLINE_AUDIO_RATE as u64) as i64;
        unsafe {
            let buf = MFCreateMemoryBuffer(byte_len)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(chunk.as_ptr() as *const u8, ptr, byte_len as usize);
            buf.Unlock()?;
            buf.SetCurrentLength(byte_len)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(pts_hns)?;
            sample.SetSampleDuration(dur_hns)?;
            writer.WriteSample(aud_stream_idx, &sample)?;
        }
        frame_cursor += frames;
    }
    Ok(())
}

fn compress_clip_gpu_zero_copy_pass(
    req: &CompressRequest,
    tmp_path: &Path,
    progress_permille: &Arc<AtomicU32>,
    cancel: &Arc<AtomicBool>,
    on_progress: &Arc<dyn Fn() + Send + Sync>,
) -> Result<f64> {
    let mut scaler = OfflineGpuScaler::new()?;

    let mut r_attrs_opt: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut r_attrs_opt, 2)? };
    let r_attrs = r_attrs_opt.context("MFCreateAttributes(DXVA offline) returned None")?;
    unsafe {
        r_attrs
            .SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &scaler.dxgi_manager)
            .context("Failed to bind MF_SOURCE_READER_D3D_MANAGER")?;
        let _ = r_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
    }

    let src_url = HSTRING::from(req.src_path.as_os_str());
    let reader: IMFSourceReader = unsafe {
        MFCreateSourceReaderFromURL(&src_url, &r_attrs)
            .with_context(|| format!("DXVA SourceReader failed for {}", req.src_path.display()))?
    };

    let total_dur_secs = query_reader_duration(&reader);
    let in_secs = req.in_secs.unwrap_or(0.0).max(0.0);
    let out_secs = req
        .out_secs
        .unwrap_or(total_dur_secs.max(in_secs + 1.0))
        .max(in_secs + 0.2);
    let in_hns = (in_secs * 10_000_000.0).round() as i64;
    let out_hns = (out_secs * 10_000_000.0).round() as i64;
    let span_hns = (out_hns - in_hns).max(1_000_000);

    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .context("В файле не найден видеопоток")?;
        let nv12_mt = MFCreateMediaType()?;
        nv12_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        nv12_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader
            .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &nv12_mt)
            .context("DXVA SourceReader rejected NV12")?;
    }

    let (fps_num, fps_den) = unsafe {
        reader
            .GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
            .ok()
            .and_then(|mt| mt.GetUINT64(&MF_MT_FRAME_RATE).ok())
            .map(|p| {
                let n = (p >> 32) as u32;
                let d = (p & 0xFFFF_FFFF) as u32;
                if n > 0 && d > 0 { (n, d) } else { (60, 1) }
            })
            .unwrap_or((60, 1))
    };
    let frame_dur_hns = ((10_000_000u64 * fps_den as u64) / fps_num.max(1) as u64).max(1) as i64;

    let (mut vis_w, mut vis_h, mut full_range) = read_dxva_video_props(&reader);
    let out_w = req.plan.out_width.max(320) & !1;
    let out_h = req.plan.out_height.max(240) & !1;
    let gop_frames = ((fps_num / fps_den.max(1)).clamp(24, 90) * 2).min(180);

    // Extract passthrough AAC (or decode & mix 1-2 audio tracks) in parallel while GPU transcodes video!
    // Uses a dedicated child cancel flag + RAII join guard so `offline-audio-mix` is ALWAYS
    // cancelled and joined on every exit path (including MFT init failure or mid-stream error).
    let audio_cancel = Arc::new(AtomicBool::new(false));
    let audio_handle = if req.plan.audio_bitrate_kbps > 0 {
        let src_clone = req.src_path.clone();
        let out_opt = req.out_secs.map(|_| out_hns);
        let audio_kbps = req.plan.audio_bitrate_kbps;
        let mix = req.audio_mix;
        let cancel_parent = Arc::clone(cancel);
        let cancel_local = Arc::clone(&audio_cancel);
        Some(
            thread::Builder::new()
                .name("offline-audio-mix".to_string())
                .spawn(move || {
                    prepare_offline_audio_payload(
                        &src_clone,
                        in_hns,
                        out_opt,
                        audio_kbps,
                        mix,
                        &cancel_parent,
                        Some(cancel_local.as_ref()),
                    )
                })
                .context("Failed to spawn offline-audio-mix thread")?,
        )
    } else {
        None
    };

    struct AudioJoinGuard {
        cancel: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<Result<Option<OfflineAudioPayload>>>>,
    }
    impl AudioJoinGuard {
        fn join_into(&mut self) -> Option<OfflineAudioPayload> {
            self.handle
                .take()
                .and_then(|h| h.join().ok())
                .and_then(|r| r.ok())
                .flatten()
        }
    }
    impl Drop for AudioJoinGuard {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                self.cancel.store(true, Ordering::Relaxed);
                let _ = h.join();
            }
        }
    }

    struct FlagOnDrop(Arc<AtomicBool>);
    impl Drop for FlagOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    // Spawn dedicated GPU MFT encoder + passthrough MP4 muxer thread fed via bounded(12) channel
    // so DXVA decode + NV12 copy stay well overlapped with hardware encoding across our 32-surface VRAM pool.
    let (job_tx, job_rx) = mpsc::sync_channel::<OfflineVideoJob>(12);
    let (init_tx, init_rx) = mpsc::sync_channel::<Result<()>>(1);
    let in_flight = Arc::new(AtomicU64::new(0));
    let enc_done = Arc::new(AtomicBool::new(false));
    let video_origin_hns = Arc::new(AtomicI64::new(i64::MIN));
    let enc_in_flight = Arc::clone(&in_flight);
    let enc_done_flag = Arc::clone(&enc_done);
    let enc_video_origin = Arc::clone(&video_origin_hns);
    let enc_audio_cancel = Arc::clone(&audio_cancel);
    let enc_dxgi = SendDxgiMgr(scaler.dxgi_manager.clone());
    let enc_src_path = req.src_path.clone();
    let enc_out_hns_opt = req.out_secs.map(|_| out_hns);
    let enc_audio_mix = req.audio_mix;
    let enc_tmp_path = tmp_path.to_path_buf();
    let enc_bitrate = req.plan.video_bitrate_bps;
    let enc_audio_kbps = req.plan.audio_bitrate_kbps;
    let enc_cancel = Arc::clone(cancel);

    let enc_handle = thread::Builder::new()
        .name("offline-gpu-enc".to_string())
        .spawn(move || -> Result<u64> {
            let _done_guard = FlagOnDrop(enc_done_flag);
            let mut audio_guard = AudioJoinGuard {
                cancel: enc_audio_cancel,
                handle: audio_handle,
            };
            let _mf = match OpsMfGuard::init() {
                Ok(g) => g,
                Err(e) => {
                    let _ = init_tx.send(Err(anyhow::anyhow!("{e:#}")));
                    return Err(e);
                }
            };
            let mut mft = match OfflineHwMft::new(
                &enc_dxgi.0,
                out_w,
                out_h,
                fps_num,
                fps_den,
                enc_bitrate,
                gop_frames,
                full_range,
            ) {
                Ok(m) => m,
                Err(e) => {
                    let _ = init_tx.send(Err(anyhow::anyhow!("{e:#}")));
                    return Err(e);
                }
            };
            let _ = init_tx.send(Ok(()));

            let mut writer_opt: Option<(IMFSinkWriter, u32, Option<u32>)> = None;
            let mut pre_writer_pkts: Vec<OfflineEncodedPacket> = Vec::new();
            let mut batch_pkts: Vec<OfflineEncodedPacket> = Vec::with_capacity(8);
            let mut total_pkts_out: u64 = 0;
            let mut first_out_vid_pts: Option<i64> = None;
            let mut last_out_vid_end_hns: i64 = 0;
            let mut enc_time = Duration::ZERO;
            let mut mux_time = Duration::ZERO;
            let mut audio_join_time = Duration::ZERO;
            let mut audio_write_time = Duration::ZERO;

            let open_writer_if_ready =
                |mft: &OfflineHwMft,
                 writer_opt: &mut Option<(IMFSinkWriter, u32, Option<u32>)>,
                 audio_payload: &mut Option<OfflineAudioPayload>,
                 audio_mode_used: &mut &'static str|
                 -> Result<()> {
                    if writer_opt.is_some() || !mft.output_type_finalized {
                        return Ok(());
                    }
                    let writer = create_mp4_sink_writer(&enc_tmp_path, false)?;
                    let vid_idx = unsafe {
                        let idx = writer
                            .AddStream(&mft.output_media_type)
                            .context("Offline passthrough AddStream(Video) failed")?;
                        writer
                            .SetInputMediaType(idx, &mft.output_media_type, None)
                            .context("Offline passthrough SetInputMediaType(Video) failed")?;
                        idx
                    };
                    // Try native AAC passthrough first; if IMFSinkWriter rejects the source's AAC
                    // header, fall back seamlessly to PCM16 decode + AAC re-encode instead of
                    // silently dropping audio!
                    let mut aud_idx = match audio_payload.as_ref() {
                        Some(OfflineAudioPayload::PassthroughAac(pt))
                            if !pt.packets.is_empty() =>
                        {
                            let added = unsafe {
                                writer.AddStream(&pt.media_type.0).and_then(|idx| {
                                    writer.SetInputMediaType(idx, &pt.media_type.0, None)?;
                                    Ok(idx)
                                })
                            };
                            match added {
                                Ok(idx) => Some(idx),
                                Err(err) => {
                                    warn!(
                                        error = %err,
                                        "IMFSinkWriter rejected native AAC passthrough header; falling back to PCM -> AAC re-encode"
                                    );
                                    *audio_payload = decode_and_mix_audio_pcm16(
                                        &enc_src_path,
                                        in_hns,
                                        enc_out_hns_opt,
                                        enc_audio_mix,
                                        &enc_cancel,
                                        None,
                                    )
                                    .ok()
                                    .flatten()
                                    .map(OfflineAudioPayload::Pcm);
                                    *audio_mode_used = if audio_payload
                                        .as_ref()
                                        .is_some_and(OfflineAudioPayload::is_non_empty)
                                    {
                                        "pcm-reencode-fallback"
                                    } else {
                                        "none"
                                    };
                                    None
                                }
                            }
                        }
                        _ => None,
                    };
                    if aud_idx.is_none() {
                        if let Some(OfflineAudioPayload::Pcm(m)) = audio_payload.as_ref() {
                            if !m.pcm.is_empty() && enc_audio_kbps > 0 {
                                let pcm_in = build_pcm16_48k_stereo_type()?;
                                for kbps in [enc_audio_kbps, 128, 192] {
                                    if let Ok(aac_out) = build_aac_output_type(kbps) {
                                        let ok = unsafe {
                                            writer.AddStream(&aac_out).and_then(|idx| {
                                                writer.SetInputMediaType(idx, &pcm_in, None)?;
                                                Ok(idx)
                                            })
                                        };
                                        if let Ok(idx) = ok {
                                            aud_idx = Some(idx);
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    unsafe {
                        writer
                            .BeginWriting()
                            .context("Offline passthrough BeginWriting failed")?;
                    }
                    *writer_opt = Some((writer, vid_idx, aud_idx));
                    Ok(())
                };

            let mut flush_pkts =
                |mft: &OfflineHwMft,
                 pkts: &mut Vec<OfflineEncodedPacket>,
                 writer_opt: &mut Option<(IMFSinkWriter, u32, Option<u32>)>,
                 pre_buf: &mut Vec<OfflineEncodedPacket>,
                 audio_payload: &mut Option<OfflineAudioPayload>,
                 audio_mode_used: &mut &'static str|
                 -> Result<()> {
                    if pkts.is_empty() {
                        return Ok(());
                    }
                    let drained_n = pkts.len() as u64;
                    enc_in_flight.fetch_sub(
                        drained_n.min(enc_in_flight.load(Ordering::Relaxed)),
                        Ordering::Relaxed,
                    );
                    total_pkts_out += drained_n;

                    open_writer_if_ready(mft, writer_opt, audio_payload, audio_mode_used)?;
                    if let Some((ref writer, vid_idx, _)) = *writer_opt {
                        let mut write_rebased = |mut p: OfflineEncodedPacket| -> Result<()> {
                            let origin = *first_out_vid_pts.get_or_insert(p.pts_hns);
                            p.pts_hns = (p.pts_hns - origin).max(0);
                            last_out_vid_end_hns =
                                last_out_vid_end_hns.max(p.pts_hns + p.dur_hns.max(1));
                            write_compressed_video_packet(writer, vid_idx, &p)
                        };
                        for p in pre_buf.drain(..) {
                            write_rebased(p)?;
                        }
                        for p in pkts.drain(..) {
                            write_rebased(p)?;
                        }
                    } else {
                        pre_buf.append(pkts);
                    }
                    Ok(())
                };

            // Join audio thread lazily once the first video packet arrives (so audio prep runs in parallel).
            let mut audio_payload_opt: Option<OfflineAudioPayload> = None;
            let mut audio_joined = false;
            let mut audio_mode_used = "none";

            let ensure_audio_joined = |audio_guard: &mut AudioJoinGuard,
                                       audio_payload_opt: &mut Option<OfflineAudioPayload>,
                                       audio_joined: &mut bool,
                                       audio_mode_used: &mut &'static str| {
                if *audio_joined {
                    return;
                }
                *audio_joined = true;
                *audio_payload_opt = audio_guard.join_into();
                if let Some(ref payload) = *audio_payload_opt {
                    if payload.is_non_empty() {
                        *audio_mode_used = payload.mode_label();
                    }
                }
            };

            while let Ok(job) = job_rx.recv() {
                if enc_cancel.load(Ordering::Relaxed) {
                    bail!("Сжатие отменено");
                }
                batch_pkts.clear();
                let t_e = Instant::now();
                mft.encode_surface(&job.tex.0, job.pts_hns, job.dur_hns, &mut batch_pkts)?;
                enc_time += t_e.elapsed();
                if !batch_pkts.is_empty() && !audio_joined {
                    let t_aj = Instant::now();
                    ensure_audio_joined(
                        &mut audio_guard,
                        &mut audio_payload_opt,
                        &mut audio_joined,
                        &mut audio_mode_used,
                    );
                    audio_join_time += t_aj.elapsed();
                }
                let t_m = Instant::now();
                flush_pkts(
                    &mft,
                    &mut batch_pkts,
                    &mut writer_opt,
                    &mut pre_writer_pkts,
                    &mut audio_payload_opt,
                    &mut audio_mode_used,
                )?;
                mux_time += t_m.elapsed();
            }

            if enc_cancel.load(Ordering::Relaxed) {
                bail!("Сжатие отменено");
            }

            let t_aj = Instant::now();
            ensure_audio_joined(
                &mut audio_guard,
                &mut audio_payload_opt,
                &mut audio_joined,
                &mut audio_mode_used,
            );
            audio_join_time += t_aj.elapsed();
            batch_pkts.clear();
            let t_e = Instant::now();
            mft.drain(&mut batch_pkts)?;
            enc_time += t_e.elapsed();
            let t_m = Instant::now();
            flush_pkts(
                &mft,
                &mut batch_pkts,
                &mut writer_opt,
                &mut pre_writer_pkts,
                &mut audio_payload_opt,
                &mut audio_mode_used,
            )?;
            mux_time += t_m.elapsed();

            if let Some((writer, _, aud_idx_opt)) = writer_opt.take() {
                if let (Some(aud_idx), Some(audio_payload)) =
                    (aud_idx_opt, audio_payload_opt.take())
                {
                    let raw_v_origin = enc_video_origin.load(Ordering::Acquire);
                    let v_origin = if raw_v_origin == i64::MIN {
                        in_hns
                    } else {
                        raw_v_origin
                    };
                    let max_aud_hns = (last_out_vid_end_hns > 0)
                        .then_some(last_out_vid_end_hns + 500_000);
                    let t_aw = Instant::now();
                    match audio_payload {
                        OfflineAudioPayload::PassthroughAac(pt) => {
                            write_passthrough_aac_to_writer(
                                &writer,
                                aud_idx,
                                &pt,
                                v_origin,
                                max_aud_hns,
                            )?;
                        }
                        OfflineAudioPayload::Pcm(audio_track) => {
                            let delta_ms = (audio_track.start_hns - v_origin) as f64 / 10_000.0;
                            let aligned_pcm =
                                align_audio_pcm_to_video_origin(audio_track, v_origin, max_aud_hns);
                            debug!(
                                video_origin_ms = format_args!("{:.1}", v_origin as f64 / 10_000.0),
                                audio_delta_ms = format_args!("{:+.1}", delta_ms),
                                aligned_audio_secs = format_args!(
                                    "{:.2}",
                                    (aligned_pcm.len() / OFFLINE_AUDIO_CHANNELS) as f64
                                        / OFFLINE_AUDIO_RATE as f64
                                ),
                                "Aligned offline GPU compressed audio to exact video origin"
                            );
                            if !aligned_pcm.is_empty() {
                                write_mixed_audio_pcm16_to_writer(&writer, aud_idx, &aligned_pcm)?;
                            }
                        }
                    }
                    audio_write_time += t_aw.elapsed();
                }
                let t_fin = Instant::now();
                unsafe {
                    writer
                        .Finalize()
                        .context("Offline passthrough IMFSinkWriter::Finalize failed")?;
                }
                mux_time += t_fin.elapsed();
                drop(writer);
            } else {
                bail!("Offline GPU MFT produced no finalized video packets");
            }

            info!(
                pkts = total_pkts_out,
                audio_mode = audio_mode_used,
                enc_s = format_args!("{:.2}", enc_time.as_secs_f64()),
                mux_s = format_args!("{:.2}", mux_time.as_secs_f64()),
                audio_join_s = format_args!("{:.2}", audio_join_time.as_secs_f64()),
                audio_write_s = format_args!("{:.2}", audio_write_time.as_secs_f64()),
                "Offline GPU encoder stage breakdown"
            );

            drop(mft);
            drop(enc_dxgi);
            Ok(total_pkts_out)
        })
        .context("Failed to spawn offline-gpu-enc thread")?;

    match init_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            drop(job_tx);
            let _ = enc_handle.join();
            scaler.clear_input_views();
            drop(reader);
            return Err(e);
        }
        Err(_) => {
            drop(job_tx);
            let _ = enc_handle.join();
            scaler.clear_input_views();
            drop(reader);
            bail!("Offline GPU encoder thread exited during init");
        }
    }

    if in_hns > 500_000 {
        let pv = PROPVARIANT::from(in_hns);
        let _ = unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pv) };
    }

    let mut base_pts_hns: Option<i64> = None;
    let mut last_rel_hns: i64 = -1;
    let mut frames_sent: u64 = 0;
    let mut last_notify = Instant::now();

    let decode_res: Result<()> = (|| {
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("Сжатие отменено");
            }

            let mut flags = 0u32;
            let mut ts_hns = 0i64;
            let mut sample_opt = None;
            unsafe {
                reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut ts_hns),
                        Some(&mut sample_opt),
                    )
                    .context("DXVA ReadSample failed during offline GPU compression")?;
            }

            if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                scaler.clear_input_views();
                let (nw, nh, nfr) = read_dxva_video_props(&reader);
                vis_w = nw;
                vis_h = nh;
                full_range = nfr;
            }
            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                break;
            }
            let Some(sample) = sample_opt else {
                continue;
            };
            if ts_hns < in_hns {
                continue;
            }
            if req.out_secs.is_some() && ts_hns > out_hns && frames_sent > 0 {
                break;
            }

            // Backpressure guard so our 32-surface VRAM pool never overwrites a texture still
            // held inside AMD AMF / NVENC offline lookahead queue.
            while in_flight.load(Ordering::Relaxed) >= OFFLINE_MAX_IN_FLIGHT {
                if cancel.load(Ordering::Relaxed) {
                    audio_cancel.store(true, Ordering::Relaxed);
                    bail!("Сжатие отменено");
                }
                if enc_done.load(Ordering::Acquire) {
                    bail!("Offline GPU encoder thread stopped prematurely");
                }
                thread::sleep(Duration::from_micros(250));
            }

            let base = match base_pts_hns {
                Some(b) => b,
                None => {
                    base_pts_hns = Some(ts_hns);
                    video_origin_hns.store(ts_hns, Ordering::Release);
                    ts_hns
                }
            };
            let mut rel_pts = (ts_hns - base).max(0);
            if rel_pts <= last_rel_hns {
                rel_pts = last_rel_hns + 1;
            }
            last_rel_hns = rel_pts;

            let nv12_tex = scaler.blit_dxva_sample_to_nv12(
                &sample,
                vis_w,
                vis_h,
                out_w,
                out_h,
                full_range,
            )?;
            in_flight.fetch_add(1, Ordering::Relaxed);
            if job_tx
                .send(OfflineVideoJob {
                    tex: SendTex(nv12_tex),
                    pts_hns: rel_pts,
                    dur_hns: frame_dur_hns,
                })
                .is_err()
            {
                bail!("Offline GPU encoder thread stopped prematurely");
            }
            frames_sent += 1;

            let frac = ((ts_hns - in_hns).max(0) as f64 / span_hns as f64).clamp(0.0, 0.99);
            progress_permille.store((frac * 1000.0) as u32, Ordering::Relaxed);
            if last_notify.elapsed() >= Duration::from_millis(60) {
                last_notify = Instant::now();
                on_progress();
            }
        }
        Ok(())
    })();

    // Strict shutdown order: signal audio cancel on error -> close channel -> join encoder thread
    // (which joins audio thread) -> clear VPIV cache -> drop reader -> drop scaler!
    if decode_res.is_err() || cancel.load(Ordering::Relaxed) {
        audio_cancel.store(true, Ordering::Relaxed);
    }
    drop(job_tx);
    let enc_join_res = enc_handle
        .join()
        .map_err(|_| anyhow::anyhow!("Offline GPU encoder thread panicked"))?;

    scaler.clear_input_views();
    drop(reader);
    drop(scaler);

    decode_res?;
    let total_pkts = enc_join_res?;
    if frames_sent == 0 || total_pkts == 0 {
        bail!("Zero-copy GPU pipeline produced 0 packets");
    }

    let actual_dur = (last_rel_hns.max(0) as f64 / 10_000_000.0).max(0.1);
    Ok(actual_dur)
}

fn read_dxva_video_props(reader: &IMFSourceReader) -> (u32, u32, bool) {
    let Ok(mt) = (unsafe { reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32) })
    else {
        return (1920, 1080, false);
    };
    let packed = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0) };
    let w = ((packed >> 32) as u32).max(2);
    let h = ((packed & 0xFFFF_FFFF) as u32).max(2);
    let full = unsafe {
        mt.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)
            .map(|r| r == MFNominalRange_0_255.0 as u32)
            .unwrap_or(false)
    };
    (w, h, full)
}

// ---------------------------------------------------------------------------
// Optional `ffmpeg` SVT-AV1 Ultra-Quality Offline Backend
// ---------------------------------------------------------------------------

fn compress_clip_ffmpeg_svtav1(
    req: &CompressRequest,
    tmp_path: &Path,
    progress_permille: &Arc<AtomicU32>,
    cancel: &Arc<AtomicBool>,
    on_progress: &Arc<dyn Fn() + Send + Sync>,
) -> Result<f64> {
    let ffmpeg = detect_ffmpeg_svtav1_path()
        .context("ffmpeg с поддержкой libsvtav1 не найден в системе")?;

    let meta = crate::peek_mp4_metadata(&req.src_path);
    let clip_dur = meta.as_ref().map(|m| m.duration_secs).unwrap_or(30.0).max(1.0);
    let audio_tracks = meta.as_ref().map(|m| m.audio_track_count).unwrap_or(1);

    let in_secs = req.in_secs.unwrap_or(0.0).max(0.0);
    let span_secs = match req.out_secs {
        Some(out) => (out - in_secs).max(0.5),
        None => (clip_dur - in_secs).max(0.5),
    };

    let out_w = req.plan.out_width.max(320) & !1;
    let out_h = req.plan.out_height.max(240) & !1;
    let v_kbps = (req.plan.video_bitrate_bps / 1000).max(300);
    let buf_kbps = v_kbps * 2;
    let fps = meta.as_ref().map(|m| m.fps).filter(|&f| f > 0).unwrap_or(60);
    let gop = (fps * 2).clamp(30, 180);

    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-progress".into(),
        "pipe:1".into(),
    ];

    if in_secs > 0.05 {
        args.push("-ss".into());
        args.push(format!("{in_secs:.3}"));
    }
    args.push("-i".into());
    args.push(req.src_path.to_string_lossy().to_string());
    if req.out_secs.is_some() {
        args.push("-t".into());
        args.push(format!("{span_secs:.3}"));
    }

    // Note: SVT-AV1 v4+ explicitly rejects `-maxrate` in VBR (`-b:v`) mode (`EINVAL -22`:
    // "Max Bitrate only supported with CRF mode"), so pass `-b:v` + `-bufsize` without `-maxrate`.
    args.extend([
        "-vf".into(),
        format!("scale={out_w}:{out_h}:flags=lanczos"),
        "-c:v".into(),
        "libsvtav1".into(),
        "-preset".into(),
        "6".into(),
        "-b:v".into(),
        format!("{v_kbps}k"),
        "-bufsize".into(),
        format!("{buf_kbps}k"),
        "-g".into(),
        gop.to_string(),
        "-pix_fmt".into(),
        "yuv420p".into(),
    ]);

    let game_gain = req.audio_mix.game_volume.clamp(0.0, 1.5);
    let mic_gain = if req.audio_mix.mic_muted {
        0.0
    } else {
        req.audio_mix.mic_volume.clamp(0.0, 1.5)
    };
    let want_audio = req.plan.audio_bitrate_kbps > 0 && audio_tracks > 0;

    if want_audio && audio_tracks >= 2 && game_gain > 0.001 && mic_gain > 0.001 {
        let fc = format!(
            "[0:a:0]aresample=async=1:first_pts=0,volume={game_gain:.3}[a0];\
             [0:a:1]aresample=async=1:first_pts=0,volume={mic_gain:.3}[a1];\
             [a0][a1]amix=inputs=2:duration=longest:normalize=0[aout]"
        );
        args.extend([
            "-filter_complex".into(),
            fc,
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            "[aout]".into(),
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            format!("{}k", req.plan.audio_bitrate_kbps),
        ]);
    } else if want_audio && audio_tracks >= 2 && mic_gain > 0.001 && game_gain <= 0.001 {
        args.extend([
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            "0:a:1".into(),
            "-af".into(),
            format!("aresample=async=1:first_pts=0,volume={mic_gain:.3}"),
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            format!("{}k", req.plan.audio_bitrate_kbps),
        ]);
    } else if want_audio && game_gain > 0.001 {
        let af = if (game_gain - 1.0).abs() > 0.01 {
            format!("aresample=async=1:first_pts=0,volume={game_gain:.3}")
        } else {
            "aresample=async=1:first_pts=0".to_string()
        };
        args.extend([
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            "0:a:0".into(),
            "-af".into(),
            af,
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            format!("{}k", req.plan.audio_bitrate_kbps),
        ]);
    } else {
        args.extend(["-map".into(), "0:v:0".into(), "-an".into()]);
    }

    args.extend([
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-movflags".into(),
        "+faststart".into(),
        "-f".into(),
        "mp4".into(),
        tmp_path.to_string_lossy().to_string(),
    ]);

    let cmd_preview = format!("{} {}", ffmpeg.display(), args.join(" "));
    let mut cmd = Command::new(&ffmpeg);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .context("Не удалось запустить ffmpeg для SVT-AV1 сжатия")?;

    // Drain stderr continuously on a tiny helper thread (capped at ~4 KB tail) so ffmpeg can
    // never deadlock on a full stderr pipe and any error message is preserved for logs + UI.
    let stderr_handle = child.stderr.take().map(|mut err_pipe| {
        thread::Builder::new()
            .name("ffmpeg-stderr".to_string())
            .spawn(move || {
                const MAX_TAIL_BYTES: usize = 4096;
                let mut tail: Vec<u8> = Vec::with_capacity(MAX_TAIL_BYTES + 1024);
                let mut buf = [0u8; 1024];
                loop {
                    match err_pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            tail.extend_from_slice(&buf[..n]);
                            if tail.len() > MAX_TAIL_BYTES * 2 {
                                let keep_from = tail.len() - MAX_TAIL_BYTES;
                                tail.drain(0..keep_from);
                            }
                        }
                    }
                }
                if tail.len() > MAX_TAIL_BYTES {
                    let keep_from = tail.len() - MAX_TAIL_BYTES;
                    tail.drain(0..keep_from);
                }
                String::from_utf8_lossy(&tail).into_owned()
            })
            .ok()
    });

    let stdout = child.stdout.take();
    let mut last_notify = Instant::now();
    if let Some(out) = stdout {
        let reader = BufReader::new(out);
        for line in reader.lines().map_while(Result::ok) {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(Some(h)) = stderr_handle {
                    let _ = h.join();
                }
                bail!("Сжатие отменено");
            }
            if let Some(us_str) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = us_str.trim().parse::<i64>() {
                    let cur_secs = (us.max(0) as f64) / 1_000_000.0;
                    let frac = (cur_secs / span_secs).clamp(0.0, 0.99);
                    progress_permille.store((frac * 1000.0) as u32, Ordering::Relaxed);
                    if last_notify.elapsed() >= Duration::from_millis(80) {
                        last_notify = Instant::now();
                        on_progress();
                    }
                }
            }
        }
    }

    let status = child.wait()?;
    let stderr_tail = stderr_handle
        .flatten()
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if cancel.load(Ordering::Relaxed) {
        bail!("Сжатие отменено");
    }
    if !status.success() {
        warn!(
            code = ?status.code(),
            cmd = %cmd_preview,
            stderr_tail = %stderr_tail.trim(),
            "ffmpeg SVT-AV1 compression failed"
        );
        let ui_reason = extract_ffmpeg_error_summary(&stderr_tail);
        if ui_reason.is_empty() {
            bail!("ffmpeg SVT-AV1 завершился с кодом {:?}", status.code());
        } else {
            bail!(
                "ffmpeg SVT-AV1 ошибка ({:?}): {ui_reason}",
                status.code()
            );
        }
    }
    Ok(span_secs)
}

fn extract_ffmpeg_error_summary(stderr_tail: &str) -> String {
    let lines: Vec<&str> = stderr_tail
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if let Some(svt_err) = lines
        .iter()
        .find(|l| l.contains("Svt[error]") || l.contains("Error setting encoder"))
    {
        return svt_err.chars().take(180).collect();
    }
    if let Some(err_line) = lines
        .iter()
        .rev()
        .find(|l| l.contains("Error") || l.contains("Invalid") || l.contains("Failed"))
    {
        return err_line.chars().take(180).collect();
    }
    lines
        .last()
        .map(|l| l.chars().take(180).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Legacy CPU/IMFSinkWriter Fallback Path (kept intact for older GPUs + BEFORE benchmark)
// ---------------------------------------------------------------------------

fn compress_clip_legacy_cpu_pass(
    req: &CompressRequest,
    tmp_path: &Path,
    use_hw_writer: bool,
    progress_permille: &Arc<AtomicU32>,
    cancel: &Arc<AtomicBool>,
    on_progress: &Arc<dyn Fn() + Send + Sync>,
) -> Result<f64> {
    let mut r_attrs_opt: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut r_attrs_opt, 2).context("MFCreateAttributes failed")?;
    }
    let r_attrs = r_attrs_opt.context("MFCreateAttributes returned None")?;
    unsafe {
        let _ = r_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        let _ = r_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
    }

    let src_url = HSTRING::from(req.src_path.as_os_str());
    let reader: IMFSourceReader = unsafe {
        MFCreateSourceReaderFromURL(&src_url, &r_attrs)
            .with_context(|| format!("Не удалось открыть клип {}", req.src_path.display()))?
    };

    let total_dur_secs = query_reader_duration(&reader);
    let in_secs = req.in_secs.unwrap_or(0.0).max(0.0);
    let out_secs = req
        .out_secs
        .unwrap_or(total_dur_secs.max(in_secs + 1.0))
        .max(in_secs + 0.2);
    let in_hns = (in_secs * 10_000_000.0).round() as i64;
    let out_hns = (out_secs * 10_000_000.0).round() as i64;
    let span_hns = (out_hns - in_hns).max(1_000_000);

    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .context("В файле не найден видеопоток")?;
    }

    let (fps_num, fps_den) = unsafe {
        reader
            .GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
            .ok()
            .and_then(|mt| mt.GetUINT64(&MF_MT_FRAME_RATE).ok())
            .map(|p| {
                let n = (p >> 32) as u32;
                let d = (p & 0xFFFF_FFFF) as u32;
                if n > 0 && d > 0 { (n, d) } else { (60, 1) }
            })
            .unwrap_or((60, 1))
    };
    let frame_dur_hns = ((10_000_000u64 * fps_den as u64) / fps_num.max(1) as u64).max(1) as i64;

    let out_w = req.plan.out_width.max(320) & !1;
    let out_h = req.plan.out_height.max(240) & !1;

    let req_nv12_mt = build_nv12_media_type(out_w, out_h, fps_num, fps_den)?;
    unsafe {
        if reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &req_nv12_mt,
            )
            .is_err()
        {
            let fallback_nv12 = MFCreateMediaType()?;
            fallback_nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            fallback_nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            reader
                .SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    None,
                    &fallback_nv12,
                )
                .context("Не удалось настроить декодирование видео (NV12)")?;
        }
    }

    let (mut dec_w, mut dec_h, mut dec_stride) = read_video_nv12_layout(&reader, out_w, out_h);

    let mixed_audio_pcm = if req.plan.audio_bitrate_kbps > 0 {
        decode_and_mix_audio_pcm16(
            &req.src_path,
            in_hns,
            req.out_secs.map(|_| out_hns),
            req.audio_mix,
            cancel,
            None,
        )
        .ok()
        .flatten()
    } else {
        None
    };
    if cancel.load(Ordering::Relaxed) {
        bail!("Сжатие отменено");
    }

    let writer = create_mp4_sink_writer(tmp_path, use_hw_writer)?;
    let writer_in_nv12 = build_nv12_media_type(out_w, out_h, fps_num, fps_den)?;
    let gop_frames = ((fps_num / fps_den.max(1)).clamp(24, 120)) * 2;
    let enc_params_vbr =
        build_video_encoding_params(req.plan.video_bitrate_bps, gop_frames, false).ok();
    let enc_params_cbr =
        build_video_encoding_params(req.plan.video_bitrate_bps, gop_frames, true).ok();

    let vid_dst_idx = {
        let h264_out = build_compressed_video_type(
            MFVideoFormat_H264,
            Some(eAVEncH264VProfile_High.0 as u32),
            out_w,
            out_h,
            fps_num,
            fps_den,
            req.plan.video_bitrate_bps,
        )?;
        let h264_res = unsafe {
            writer.AddStream(&h264_out).and_then(|idx| {
                writer
                    .SetInputMediaType(idx, &writer_in_nv12, enc_params_vbr.as_ref())
                    .or_else(|_| {
                        writer.SetInputMediaType(idx, &writer_in_nv12, enc_params_cbr.as_ref())
                    })
                    .or_else(|_| writer.SetInputMediaType(idx, &writer_in_nv12, None))?;
                Ok(idx)
            })
        };
        match h264_res {
            Ok(idx) => idx,
            Err(first_err) => {
                warn!(error = %first_err, use_hw_writer, "H.264 SinkWriter config failed; trying HEVC fallback");
                let hevc_out = build_compressed_video_type(
                    MFVideoFormat_HEVC,
                    Some(eAVEncH265VProfile_Main_420_8.0 as u32),
                    out_w,
                    out_h,
                    fps_num,
                    fps_den,
                    req.plan.video_bitrate_bps,
                )?;
                unsafe {
                    let idx = writer
                        .AddStream(&hevc_out)
                        .context("IMFSinkWriter::AddStream(Video) failed")?;
                    writer
                        .SetInputMediaType(idx, &writer_in_nv12, enc_params_vbr.as_ref())
                        .or_else(|_| {
                            writer.SetInputMediaType(idx, &writer_in_nv12, enc_params_cbr.as_ref())
                        })
                        .or_else(|_| writer.SetInputMediaType(idx, &writer_in_nv12, None))
                        .context("IMFSinkWriter::SetInputMediaType(NV12) failed")?;
                    idx
                }
            }
        }
    };

    let aud_dst_idx: Option<u32> = if mixed_audio_pcm.is_some() {
        let in_aud_mt = build_pcm16_48k_stereo_type()?;
        let mut added_idx = None;
        for kbps in [req.plan.audio_bitrate_kbps, 128, 192] {
            if let Ok(aac_out) = build_aac_output_type(kbps) {
                let ok = unsafe {
                    writer.AddStream(&aac_out).and_then(|idx| {
                        writer.SetInputMediaType(idx, &in_aud_mt, None)?;
                        Ok(idx)
                    })
                };
                if let Ok(idx) = ok {
                    added_idx = Some(idx);
                    break;
                }
            }
        }
        added_idx
    } else {
        None
    };

    unsafe {
        writer
            .BeginWriting()
            .context("IMFSinkWriter::BeginWriting(Compress) failed")?;
    }

    if in_hns > 500_000 {
        let pv = PROPVARIANT::from(in_hns);
        let _ = unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pv) };
    }

    let mut base_pts_hns: Option<i64> = None;
    let mut last_vid_rel_hns: i64 = -1;
    let mut vid_frames_written: u64 = 0;
    let mut last_notify = Instant::now();

    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("Сжатие отменено");
        }

        let mut flags = 0u32;
        let mut ts_hns = 0i64;
        let mut sample_opt = None;

        unsafe {
            reader
                .ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts_hns),
                    Some(&mut sample_opt),
                )
                .context("IMFSourceReader::ReadSample failed during compression")?;
        }

        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
            let (nw, nh, ns) = read_video_nv12_layout(&reader, dec_w, dec_h);
            dec_w = nw;
            dec_h = nh;
            dec_stride = ns;
        }

        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            continue;
        };

        if ts_hns < in_hns {
            continue;
        }
        if req.out_secs.is_some() && ts_hns > out_hns && vid_frames_written > 0 {
            break;
        }
        let base = *base_pts_hns.get_or_insert(ts_hns);
        let mut rel_pts = (ts_hns - base).max(0);
        if rel_pts <= last_vid_rel_hns {
            rel_pts = last_vid_rel_hns + 1;
        }
        last_vid_rel_hns = rel_pts;

        let clean_sample = pack_nv12_sample_for_writer(
            &sample,
            dec_w,
            dec_h,
            dec_stride,
            out_w,
            out_h,
            rel_pts,
            frame_dur_hns,
        )?;

        unsafe {
            writer
                .WriteSample(vid_dst_idx, &clean_sample)
                .context("IMFSinkWriter::WriteSample(Compressed Video) failed")?;
        }
        vid_frames_written += 1;

        let frac = ((ts_hns - in_hns).max(0) as f64 / span_hns as f64).clamp(0.0, 0.99);
        progress_permille.store((frac * 1000.0) as u32, Ordering::Relaxed);
        if last_notify.elapsed() >= Duration::from_millis(60) {
            last_notify = Instant::now();
            on_progress();
        }
    }

    if vid_frames_written == 0 {
        bail!("Не удалось перекодировать ни одного видеокадра");
    }

    if let (Some(aud_idx), Some(audio_track)) = (aud_dst_idx, mixed_audio_pcm) {
        let v_origin = base_pts_hns.unwrap_or(in_hns);
        let max_aud_hns = Some(last_vid_rel_hns.max(0) + frame_dur_hns + 500_000);
        let aligned_pcm = align_audio_pcm_to_video_origin(audio_track, v_origin, max_aud_hns);
        if !aligned_pcm.is_empty() {
            write_mixed_audio_pcm16_to_writer(&writer, aud_idx, &aligned_pcm)?;
        }
    }

    unsafe {
        writer
            .Finalize()
            .context("IMFSinkWriter::Finalize failed after compression")?;
    }
    drop(writer);
    drop(reader);

    let actual_dur = (last_vid_rel_hns.max(0) as f64 / 10_000_000.0).max(0.1);
    Ok(actual_dur)
}

fn read_video_nv12_layout(
    reader: &IMFSourceReader,
    fallback_w: u32,
    fallback_h: u32,
) -> (u32, u32, usize) {
    let Ok(mt) = (unsafe { reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32) })
    else {
        return (fallback_w, fallback_h, fallback_w as usize);
    };
    let packed = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0) };
    let w = ((packed >> 32) as u32).max(2);
    let h = ((packed & 0xFFFF_FFFF) as u32).max(2);
    let raw_stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(w) as i32 };
    let stride = (raw_stride.unsigned_abs() as usize).max(w as usize);
    (w, h, stride)
}

#[allow(clippy::too_many_arguments)]
fn pack_nv12_sample_for_writer(
    src_sample: &IMFSample,
    src_w: u32,
    src_h: u32,
    default_stride: usize,
    out_w: u32,
    out_h: u32,
    pts_hns: i64,
    dur_hns: i64,
) -> Result<IMFSample> {
    let src_buf = unsafe {
        src_sample
            .ConvertToContiguousBuffer()
            .context("ConvertToContiguousBuffer failed on decoded NV12 sample")?
    };

    let dst_w = out_w as usize;
    let dst_h = out_h as usize;
    let dst_uv_h = dst_h / 2;
    let dst_len = dst_w * dst_h + dst_w * dst_uv_h;

    let dst_buf = unsafe { MFCreateMemoryBuffer(dst_len as u32)? };
    let mut dst_ptr: *mut u8 = std::ptr::null_mut();
    unsafe {
        dst_buf.Lock(&mut dst_ptr, None, None)?;
    }

    let copy_res = (|| -> Result<()> {
        if dst_ptr.is_null() {
            bail!("Destination NV12 IMFMediaBuffer::Lock returned null");
        }
        let dst_slice = unsafe { std::slice::from_raw_parts_mut(dst_ptr, dst_len) };

        let mut used_2d = false;
        if let Ok(buf2d) = src_buf.cast::<IMF2DBuffer>() {
            let mut src_ptr: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            if unsafe { buf2d.Lock2D(&mut src_ptr, &mut pitch) }.is_ok() {
                // Only read via Lock2D when top-down (pitch > 0) and stride covers width;
                // negative pitch points to the bottom scanline, so fall back to contiguous Lock().
                if !src_ptr.is_null() && pitch > 0 && (pitch as usize) >= src_w as usize {
                    let pitch_u = pitch as usize;
                    let src_h_u = src_h as usize;
                    let total_src = pitch_u.saturating_mul(src_h_u.saturating_add(src_h_u / 2));
                    let src_slice = unsafe { std::slice::from_raw_parts(src_ptr, total_src) };
                    copy_or_scale_nv12(
                        src_slice,
                        src_w as usize,
                        src_h_u,
                        pitch_u,
                        dst_slice,
                        dst_w,
                        dst_h,
                    );
                    used_2d = true;
                }
                unsafe {
                    let _ = buf2d.Unlock2D();
                }
            }
        }

        if !used_2d {
            let mut src_ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len: u32 = 0;
            unsafe {
                src_buf.Lock(&mut src_ptr, None, Some(&mut cur_len))?;
            }
            if !src_ptr.is_null() && cur_len > 0 {
                let src_slice = unsafe { std::slice::from_raw_parts(src_ptr, cur_len as usize) };
                let stride = default_stride.max(src_w as usize);
                copy_or_scale_nv12(
                    src_slice,
                    src_w as usize,
                    src_h as usize,
                    stride,
                    dst_slice,
                    dst_w,
                    dst_h,
                );
            }
            unsafe {
                let _ = src_buf.Unlock();
            }
        }
        Ok(())
    })();

    unsafe {
        let _ = dst_buf.Unlock();
    }
    copy_res?;

    unsafe {
        dst_buf.SetCurrentLength(dst_len as u32)?;
        let out_sample = MFCreateSample()?;
        out_sample.AddBuffer(&dst_buf)?;
        out_sample.SetSampleTime(pts_hns)?;
        out_sample.SetSampleDuration(dur_hns)?;
        Ok(out_sample)
    }
}

fn copy_or_scale_nv12(
    src: &[u8],
    sw: usize,
    sh: usize,
    src_stride: usize,
    dst: &mut [u8],
    dw: usize,
    dh: usize,
) {
    let src_y_size = src_stride * sh;
    let dst_y_size = dw * dh;
    let (dst_y, dst_uv) = dst.split_at_mut(dst_y_size);

    if sw == dw && sh == dh {
        for y in 0..dh {
            let s0 = y * src_stride;
            let d0 = y * dw;
            if s0 + dw <= src.len() {
                dst_y[d0..d0 + dw].copy_from_slice(&src[s0..s0 + dw]);
            }
        }
        let uv_h = dh / 2;
        for y in 0..uv_h {
            let s0 = src_y_size + y * src_stride;
            let d0 = y * dw;
            if s0 + dw <= src.len() {
                dst_uv[d0..d0 + dw].copy_from_slice(&src[s0..s0 + dw]);
            }
        }
    } else {
        for y in 0..dh {
            let sy = (y * sh) / dh.max(1);
            let s_row = sy * src_stride;
            let d_row = y * dw;
            for x in 0..dw {
                let sx = (x * sw) / dw.max(1);
                let idx = s_row + sx;
                dst_y[d_row + x] = src.get(idx).copied().unwrap_or(16);
            }
        }
        let src_uv_h = (sh / 2).max(1);
        let dst_uv_h = (dh / 2).max(1);
        let src_uv_pairs = (sw / 2).max(1);
        let dst_uv_pairs = (dw / 2).max(1);
        for y in 0..dst_uv_h {
            let sy = (y * src_uv_h) / dst_uv_h;
            let s_row = src_y_size + sy * src_stride;
            let d_row = y * dw;
            for px in 0..dst_uv_pairs {
                let spx = (px * src_uv_pairs) / dst_uv_pairs;
                let s_idx = s_row + spx * 2;
                let d_idx = d_row + px * 2;
                dst_uv[d_idx] = src.get(s_idx).copied().unwrap_or(128);
                dst_uv[d_idx + 1] = src.get(s_idx + 1).copied().unwrap_or(128);
            }
        }
    }
}

fn create_mp4_sink_writer(path: &Path, enable_hw_transforms: bool) -> Result<IMFSinkWriter> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs_opt, 3).context("MFCreateAttributes failed")?;
    }
    let attrs = attrs_opt.context("MFCreateAttributes returned None")?;
    unsafe {
        attrs
            .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
            .context("Failed to set MFTranscodeContainerType_MPEG4")?;
        let _ = attrs.SetUINT32(
            &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            if enable_hw_transforms { 1 } else { 0 },
        );
        let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
    }
    let url = HSTRING::from(path.as_os_str());
    unsafe {
        MFCreateSinkWriterFromURL(&url, None, &attrs)
            .with_context(|| format!("MFCreateSinkWriterFromURL failed for {}", path.display()))
    }
}

fn query_reader_duration(reader: &IMFSourceReader) -> f64 {
    let Ok(pv) = (unsafe {
        reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
    }) else {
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

fn build_nv12_media_type(w: u32, h: u32, fps_num: u32, fps_den: u32) -> Result<IMFMediaType> {
    build_nv12_media_type_with_range(w, h, fps_num, fps_den, true, true)
}

fn build_nv12_media_type_with_range(
    w: u32,
    h: u32,
    fps_num: u32,
    fps_den: u32,
    full_range: bool,
    relaxed: bool,
) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType(NV12) failed")? };
    let sample_size = (w * h * 3) / 2;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_pair(w, h))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_pair(fps_num, fps_den))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_pair(1, 1))?;
        mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, w)?;
        mt.SetUINT32(&MF_MT_SAMPLE_SIZE, sample_size)?;
        mt.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        if !relaxed {
            mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            mt.SetUINT32(
                &MF_MT_VIDEO_NOMINAL_RANGE,
                if full_range {
                    MFNominalRange_0_255.0 as u32
                } else {
                    MFNominalRange_16_235.0 as u32
                },
            )?;
        }
    }
    Ok(mt)
}

fn build_video_encoding_params(
    bitrate_bps: u32,
    gop_frames: u32,
    use_cbr: bool,
) -> Result<IMFAttributes> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs_opt, 7).context("MFCreateAttributes(enc_params) failed")?;
    }
    let attrs = attrs_opt.context("MFCreateAttributes(enc_params) returned None")?;
    let rc_mode = if use_cbr {
        eAVEncCommonRateControlMode_CBR.0 as u32
    } else {
        eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32
    };
    let max_bps = if use_cbr {
        bitrate_bps
    } else {
        (bitrate_bps as u64 * 115 / 100).min(u32::MAX as u64) as u32
    };
    let buf_bytes = ((bitrate_bps as u64) * 2 / 8).clamp(256 * 1024, 24 * 1024 * 1024) as u32;
    unsafe {
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, rc_mode);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonMaxBitRate, max_bps);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonBufferSize, buf_bytes);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncMPVGOPSize, gop_frames);
        let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 0);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonQualityVsSpeed, 55);
    }
    Ok(attrs)
}

fn build_compressed_video_type(
    subtype: GUID,
    profile: Option<u32>,
    w: u32,
    h: u32,
    fps_num: u32,
    fps_den: u32,
    bitrate_bps: u32,
) -> Result<IMFMediaType> {
    build_compressed_video_type_with_range(
        subtype,
        profile,
        w,
        h,
        fps_num,
        fps_den,
        bitrate_bps,
        true,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_compressed_video_type_with_range(
    subtype: GUID,
    profile: Option<u32>,
    w: u32,
    h: u32,
    fps_num: u32,
    fps_den: u32,
    bitrate_bps: u32,
    full_range: bool,
    relaxed: bool,
) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType(VideoOut) failed")? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_pair(w, h))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_pair(fps_num, fps_den))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_pair(1, 1))?;
        if !relaxed {
            mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            mt.SetUINT32(
                &MF_MT_VIDEO_NOMINAL_RANGE,
                if full_range {
                    MFNominalRange_0_255.0 as u32
                } else {
                    MFNominalRange_16_235.0 as u32
                },
            )?;
            if let Some(p) = profile {
                mt.SetUINT32(&MF_MT_MPEG2_PROFILE, p)?;
            }
        }
    }
    Ok(mt)
}

fn build_float32_48k_stereo_type() -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType(Float32) failed")? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, OFFLINE_AUDIO_RATE)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, OFFLINE_AUDIO_CHANNELS as u32)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
        mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, (OFFLINE_AUDIO_CHANNELS * 4) as u32)?;
        mt.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            OFFLINE_AUDIO_RATE * (OFFLINE_AUDIO_CHANNELS * 4) as u32,
        )?;
    }
    Ok(mt)
}

fn build_pcm16_48k_stereo_type() -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType(PCM) failed")? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, OFFLINE_AUDIO_RATE)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, OFFLINE_AUDIO_CHANNELS as u32)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, (OFFLINE_AUDIO_CHANNELS * 2) as u32)?;
        mt.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            OFFLINE_AUDIO_RATE * (OFFLINE_AUDIO_CHANNELS * 2) as u32,
        )?;
    }
    Ok(mt)
}

fn build_aac_output_type(kbps: u32) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType(AAC) failed")? };
    let bytes_per_sec = (kbps.clamp(96, 320) * 1000) / 8;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, OFFLINE_AUDIO_RATE)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, OFFLINE_AUDIO_CHANNELS as u32)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec)?;
        mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
    }
    Ok(mt)
}

#[inline]
fn pack_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_plan_respects_target_size_and_even_dims() {
        // 10 MB for 30s of 1440p -> smart downscale to 1080p, audio <= 128 kbps, estimated <= 10 MB!
        let plan10 = compute_compress_plan(30.0, 2560, 1440, true, CompressMode::TargetSizeMb(10));
        assert_eq!(plan10.out_width % 2, 0);
        assert_eq!(plan10.out_height % 2, 0);
        assert!(plan10.out_height <= 1080, "expected <=1080p for tight 10MB 30s, got {}p", plan10.out_height);
        assert!(plan10.audio_bitrate_kbps <= 128);
        assert!(plan10.estimated_mb <= 10.0, "estimated_mb={}", plan10.estimated_mb);

        // 25 MB for 30s of 1440p -> keeps 1440p cleanly under 25 MB!
        let plan25 = compute_compress_plan(30.0, 2560, 1440, true, CompressMode::TargetSizeMb(25));
        assert_eq!(plan25.out_height, 1440);
        assert!(plan25.estimated_mb <= 25.0, "estimated_mb={}", plan25.estimated_mb);

        // Edge cases: non-finite duration, ultra-short clip, tiny size limit, no audio
        let plan_nan = compute_compress_plan(f64::NAN, 0, 0, false, CompressMode::TargetSizeMb(2));
        assert_eq!(plan_nan.audio_bitrate_kbps, 0);
        assert!(plan_nan.video_bitrate_bps >= 350_000 && plan_nan.estimated_mb.is_finite());

        let plan_inf =
            compute_compress_plan(f64::INFINITY, 1920, 1080, true, CompressMode::TargetSizeMb(10));
        assert!(plan_inf.video_bitrate_bps >= 350_000 && plan_inf.estimated_mb.is_finite());

        let plan_short =
            compute_compress_plan(0.5, 2560, 1440, true, CompressMode::TargetSizeMb(2));
        assert_eq!(plan_short.out_width % 2, 0);
        assert_eq!(plan_short.out_height % 2, 0);
        assert!(plan_short.video_bitrate_bps <= 24_000_000);
    }

    #[test]
    fn align_audio_to_video_origin_pads_late_and_trims_early_audio() {
        // Case 1: Audio starts 40 ms AFTER video frame 0 -> must prepend 1920 stereo frames (3840 i16) of silence!
        let late_audio = MixedAudioTrack {
            start_hns: 400_000, // 40 ms
            pcm: vec![1000i16; 960 * OFFLINE_AUDIO_CHANNELS], // 20 ms
        };
        let aligned_late = align_audio_pcm_to_video_origin(late_audio, 0, None);
        assert_eq!(aligned_late.len(), (1920 + 960) * OFFLINE_AUDIO_CHANNELS);
        assert!(aligned_late[..1920 * OFFLINE_AUDIO_CHANNELS].iter().all(|&s| s == 0));
        assert_eq!(aligned_late[1920 * OFFLINE_AUDIO_CHANNELS], 1000);

        // Case 2: Audio starts 30 ms BEFORE video frame 0 (e.g. Trim In keyframe offset) -> must trim 1440 stereo frames!
        let mut early_pcm = vec![500i16; 1440 * OFFLINE_AUDIO_CHANNELS];
        early_pcm.extend(vec![2000i16; 960 * OFFLINE_AUDIO_CHANNELS]);
        let early_audio = MixedAudioTrack {
            start_hns: 1_000_000, // 100 ms
            pcm: early_pcm,
        };
        let aligned_early = align_audio_pcm_to_video_origin(early_audio, 1_300_000, None);
        assert_eq!(aligned_early.len(), 960 * OFFLINE_AUDIO_CHANNELS);
        assert_eq!(aligned_early[0], 2000);

        // Case 3: Duration cap trims excessive trailing audio cleanly.
        let long_audio = MixedAudioTrack {
            start_hns: 0,
            pcm: vec![100i16; 48_000 * OFFLINE_AUDIO_CHANNELS], // 1.0s
        };
        let capped = align_audio_pcm_to_video_origin(long_audio, 0, Some(5_000_000)); // 0.5s
        assert_eq!(capped.len(), 24_000 * OFFLINE_AUDIO_CHANNELS);
    }

    #[test]
    fn real_trim_and_compress_when_clip_provided() {
        let Ok(clip_str) = std::env::var("REPLAY_TEST_CLIP") else {
            return;
        };
        let src = PathBuf::from(clip_str);
        assert!(src.exists(), "Test clip does not exist: {}", src.display());
        let meta = crate::peek_mp4_metadata(&src).expect("peek_mp4_metadata failed");
        let dur = meta.duration_secs.max(5.0);

        let test_dir = std::env::temp_dir().join(format!(
            "rust_replay_clipops_{}_Тест Кириллица",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&test_dir);
        std::fs::create_dir_all(&test_dir).expect("create test_dir");

        // 0. Lossless Trim mid-GOP: verify audio starts immediately (~0 ms, never 4s silent!)
        if dur >= 12.0 && meta.audio_track_count > 0 {
            let trimmed_path = test_dir.join("trimmed_mid_gop.mp4");
            let trim_in = (dur * 0.35).min(dur - 4.0).max(3.5);
            let trim_out = (trim_in + 6.0).min(dur - 0.5);
            let trim_res = trim_clip_lossless(
                &TrimRequest {
                    src_path: src.clone(),
                    dst_path: trimmed_path.clone(),
                    in_secs: trim_in,
                    out_secs: trim_out,
                },
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(|| {}),
            )
            .expect("trim_clip_lossless failed");
            assert!(trim_res.size_bytes > 10_000);

            // Inspect first video & first audio timestamp directly in the trimmed MP4!
            use windows::Win32::Media::MediaFoundation::MF_SOURCE_READER_FIRST_AUDIO_STREAM;
            let _mf = OpsMfGuard::init().expect("MF init");
            let url = HSTRING::from(trimmed_path.as_os_str());
            let r: IMFSourceReader =
                unsafe { MFCreateSourceReaderFromURL(&url, None).expect("open trimmed MP4") };
            let first_vid_ts = read_next_stream_sample(&r, MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
                .expect("read trimmed video")
                .map(|(_, ts, _)| ts)
                .expect("trimmed MP4 has video");
            let first_aud_ts = read_next_stream_sample(&r, MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
                .expect("read trimmed audio")
                .map(|(_, ts, _)| ts)
                .expect("trimmed MP4 has audio");
            drop(r);
            let aud_offset_ms = (first_aud_ts - first_vid_ts) as f64 / 10_000.0;
            eprintln!(
                "Verified lossless trim ({trim_in:.2}s..{trim_out:.2}s): first_vid_ms={:.1}, first_aud_ms={:.1}, delta_ms={:+.1}",
                first_vid_ts as f64 / 10_000.0,
                first_aud_ts as f64 / 10_000.0,
                aud_offset_ms
            );
            assert!(
                aud_offset_ms.abs() < 60.0,
                "Trimmed MP4 audio started too late/early relative to video: {aud_offset_ms:+.1} ms"
            );
        }

        // 1. Compress: 10 MB target via zero-copy GPU pipeline
        let comp_10 = test_dir.join("клип под дискорд_10mb.mp4");
        let plan_10 = compute_compress_plan(
            dur,
            meta.width,
            meta.height,
            meta.audio_track_count > 0,
            CompressMode::TargetSizeMb(10),
        );
        let res_10 = compress_clip(
            &CompressRequest {
                src_path: src.clone(),
                dst_path: comp_10.clone(),
                in_secs: None,
                out_secs: None,
                plan: plan_10,
                audio_mix: AudioMixSettings::default(),
                backend: CompressBackend::HardwareGpu,
            },
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| {}),
        )
        .expect("10 MB compress_clip failed");
        let meta_10 = crate::peek_mp4_metadata(&comp_10).expect("10 MB output unreadable");
        assert!(
            res_10.size_bytes > 50_000 && res_10.size_bytes <= 10 * 1024 * 1024,
            "10 MB target exceeded: {} bytes",
            res_10.size_bytes
        );
        assert!(meta_10.width == plan_10.out_width && meta_10.height == plan_10.out_height);

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn offline_quality_vs_speed_avoids_amd_slow_preanalysis_cliff() {
        assert_eq!(select_offline_quality_vs_speed("AMDh264Encoder"), 50);
        assert_eq!(select_offline_quality_vs_speed("AMDh265Encoder"), 50);
        assert_eq!(select_offline_quality_vs_speed("Radeon H.264 MFT"), 50);
        assert_eq!(select_offline_quality_vs_speed("NVIDIA H.264 Encoder MFT"), 60);
        assert_eq!(select_offline_quality_vs_speed("Intel(R) Quick Sync H.264"), 60);
    }

    #[test]
    fn aac_passthrough_eligibility_respects_preset_bitrate_and_mix() {
        let default_mix = AudioMixSettings::default();
        assert!(should_try_aac_passthrough(128, default_mix));
        assert!(should_try_aac_passthrough(192, default_mix));
        // Tight Discord preset (96 kbps) must re-encode audio to save bits.
        assert!(!should_try_aac_passthrough(96, default_mix));
        assert!(!should_try_aac_passthrough(0, default_mix));
        // Custom game volume requires PCM decode + gain scaling.
        assert!(!should_try_aac_passthrough(
            192,
            AudioMixSettings {
                game_volume: 0.7,
                ..default_mix
            }
        ));
    }
}
