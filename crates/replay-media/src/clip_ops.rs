use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVGOPSize,
    IMF2DBuffer, IMFAttributes, IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_ALL_SAMPLES_INDEPENDENT,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SAMPLE_SIZE,
    MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
    MF_MT_YUV_MATRIX, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SINK_WRITER_DISABLE_THROTTLING, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ANY_STREAM,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_TRANSCODE_CONTAINERTYPE, MF_VERSION, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video,
    MFNominalRange_0_255, MFSampleExtension_CleanPoint, MFSTARTUP_FULL, MFShutdown, MFStartup,
    MFTranscodeContainerType_MPEG4, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncH264VProfile_High,
    eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::{GUID, HSTRING, Interface};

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
    /// Target file size in megabytes (e.g. `9.5` for Discord, `25.0`, `50.0`).
    TargetSizeMb(u32),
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
}

/// Computes target resolution, video/audio bitrate, and estimated output file size (MB)
/// for either quality-loss slider mode or target-MB mode (e.g. Discord <= 10 MB).
pub fn compute_compress_plan(
    duration_secs: f64,
    src_width: u32,
    src_height: u32,
    has_audio: bool,
    mode: CompressMode,
) -> CompressPlan {
    let dur = duration_secs.max(1.0);
    let sw = if src_width >= 320 { src_width & !1 } else { 1920 };
    let sh = if src_height >= 240 { src_height & !1 } else { 1080 };

    let (video_bps, audio_kbps) = match mode {
        CompressMode::Quality(q_raw) => {
            let q = q_raw.clamp(10, 95) as f64;
            let pixels_ratio = ((sw as f64 * sh as f64) / (1920.0 * 1080.0)).clamp(0.45, 2.2);
            // Exponential curve: 90% -> ~15 Mbps (1080p), 65% -> ~6.5 Mbps, 35% -> ~2.4 Mbps, 15% -> ~1.1 Mbps.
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
            // Leave ~12% headroom for MP4 mux overhead & encoder peaks so e.g. 10 MB fits Discord reliably.
            let target_mb = (mb_raw.clamp(2, 2000) as f64) * 0.88;
            let total_bps = (target_mb * 8.0 * 1_048_576.0) / dur;
            let a_kbps = if !has_audio {
                0
            } else if target_mb <= 10.5 && dur >= 25.0 {
                96
            } else if target_mb <= 26.0 {
                128
            } else {
                192
            };
            let a_bps = a_kbps as f64 * 1000.0;
            let v_bps = (total_bps - a_bps).clamp(350_000.0, 16_000_000.0) as u32;
            (v_bps, a_kbps)
        }
    };

    // Smart resolution scaling when bitrate is tight so text & motion stay clean instead of blocky.
    let max_h = if video_bps < 2_200_000 {
        720
    } else if video_bps < 5_000_000 {
        1080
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
    // Account for ~4% MP4 container overhead.
    let estimated_mb = (total_bps * dur * 1.04) / (8.0 * 1_048_576.0);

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

/// Performs a **100% lossless MP4 remux trim** via `IMFSourceReader` + `IMFSinkWriter`
/// (zero video/audio re-encoding), aligning the start cleanly to the nearest IDR keyframe
/// (`MFSampleExtension_CleanPoint`) and rebasing all timestamps from `0`.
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

    let run_res = (|| -> Result<f64> {
        let src_url = HSTRING::from(req.src_path.as_os_str());
        let reader: IMFSourceReader = unsafe {
            MFCreateSourceReaderFromURL(&src_url, None)
                .with_context(|| format!("Не удалось открыть клип {}", req.src_path.display()))?
        };

        // Enumerate native compressed video + audio streams (passthrough without decoding).
        let mut video_in_idx: Option<(u32, IMFMediaType)> = None;
        let mut audio_in_streams: Vec<(u32, IMFMediaType)> = Vec::new();
        unsafe {
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        }
        for idx in 0..16u32 {
            let mt = match unsafe { reader.GetNativeMediaType(idx, 0) } {
                Ok(t) => t,
                Err(_) => break,
            };
            let major = match unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) } {
                Ok(g) => g,
                Err(_) => continue,
            };
            if major == MFMediaType_Video && video_in_idx.is_none() {
                unsafe {
                    let _ = reader.SetStreamSelection(idx, true);
                }
                video_in_idx = Some((idx, mt));
            } else if major == MFMediaType_Audio && audio_in_streams.len() < 2 {
                unsafe {
                    let _ = reader.SetStreamSelection(idx, true);
                }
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

        let mut audio_map: Vec<(u32, u32)> = Vec::new();
        for (src_idx, aud_mt) in audio_in_streams {
            let added = unsafe {
                writer.AddStream(&aud_mt).and_then(|out_idx| {
                    writer.SetInputMediaType(out_idx, &aud_mt, None)?;
                    Ok(out_idx)
                })
            };
            match added {
                Ok(out_idx) => audio_map.push((src_idx, out_idx)),
                Err(err) => {
                    warn!(src_idx, error = %err, "Skipping incompatible audio stream during lossless trim");
                    unsafe {
                        let _ = reader.SetStreamSelection(src_idx, false);
                    }
                }
            }
        }

        unsafe {
            writer
                .BeginWriting()
                .context("IMFSinkWriter::BeginWriting failed")?;
        }

        if in_hns > 500_000 {
            let pv = PROPVARIANT::from(in_hns);
            if let Err(err) = unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pv) } {
                warn!(error = %err, "Seek before trim failed; scanning from start");
            }
        }

        let mut base_pts_hns: Option<i64> = None;
        let mut last_video_rel_hns: i64 = 0;
        let mut video_packets_written: u64 = 0;
        let mut last_notify = Instant::now();

        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("Обрезка отменена");
            }

            let mut stream_idx = 0u32;
            let mut flags = 0u32;
            let mut ts_hns = 0i64;
            let mut sample_opt = None;

            unsafe {
                reader
                    .ReadSample(
                        MF_SOURCE_READER_ANY_STREAM.0 as u32,
                        0,
                        Some(&mut stream_idx),
                        Some(&mut flags),
                        Some(&mut ts_hns),
                        Some(&mut sample_opt),
                    )
                    .context("IMFSourceReader::ReadSample failed during trim")?;
            }

            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                if stream_idx == vid_src_idx {
                    break;
                }
                continue;
            }
            let Some(sample) = sample_opt else {
                continue;
            };

            if stream_idx == vid_src_idx {
                if base_pts_hns.is_none() {
                    let is_key = unsafe {
                        sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0)
                    } != 0;
                    // Align trim start cleanly on a keyframe (or accept if past in_hns + 2.5s).
                    if !is_key && ts_hns < in_hns + 25_000_000 {
                        continue;
                    }
                    base_pts_hns = Some(ts_hns);
                }

                if ts_hns > out_hns && video_packets_written > 0 {
                    break;
                }

                let base = base_pts_hns.unwrap_or(ts_hns);
                let rel_pts = (ts_hns - base).max(0);
                last_video_rel_hns = rel_pts;
                unsafe {
                    let _ = sample.SetSampleTime(rel_pts);
                    writer
                        .WriteSample(vid_dst_idx, &sample)
                        .context("IMFSinkWriter::WriteSample(Video) failed")?;
                }
                video_packets_written += 1;

                let frac = ((ts_hns - in_hns).max(0) as f64 / span_hns as f64).clamp(0.0, 0.99);
                progress_permille.store((frac * 1000.0) as u32, Ordering::Relaxed);
                if last_notify.elapsed() >= Duration::from_millis(60) {
                    last_notify = Instant::now();
                    on_progress();
                }
            } else if let Some(&(_, aud_dst_idx)) =
                audio_map.iter().find(|&&(s, _)| s == stream_idx)
            {
                let Some(base) = base_pts_hns else {
                    continue;
                };
                if ts_hns < base {
                    continue;
                }
                if ts_hns > out_hns + 500_000 {
                    continue;
                }
                let rel_pts = (ts_hns - base).max(0);
                unsafe {
                    let _ = sample.SetSampleTime(rel_pts);
                    let _ = writer.WriteSample(aud_dst_idx, &sample);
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
        drop(reader);

        let actual_dur = (last_video_rel_hns as f64 / 10_000_000.0).max(0.1);
        Ok(actual_dur)
    })();

    let duration_secs = match run_res {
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
    std::fs::rename(&tmp_path, &req.dst_path).with_context(|| {
        format!(
            "Не удалось сохранить обрезанный клип в {}",
            req.dst_path.display()
        )
    })?;

    let size_bytes = std::fs::metadata(&req.dst_path).map(|m| m.len()).unwrap_or(0);
    progress_permille.store(1000, Ordering::Relaxed);
    on_progress();

    info!(
        src = %req.src_path.display(),
        dst = %req.dst_path.display(),
        in_secs = format_args!("{:.2}", in_secs),
        out_secs = format_args!("{:.2}", out_secs),
        duration_secs = format_args!("{:.2}", duration_secs),
        size_mb = format_args!("{:.2}", size_bytes as f64 / (1024.0 * 1024.0)),
        "Lossless clip trim completed cleanly"
    );

    Ok(ClipOpResult {
        output_path: req.dst_path.clone(),
        size_bytes,
        duration_secs,
    })
}

/// Transcodes and compresses an MP4 clip via Media Foundation (`IMFSourceReader` -> `IMFSinkWriter`
/// with hardware H.264 / HEVC + AAC and automatic software H.264 fallback), optionally applying an
/// `[in_secs, out_secs]` trim range.
pub fn compress_clip(
    req: &CompressRequest,
    progress_permille: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    on_progress: Arc<dyn Fn() + Send + Sync>,
) -> Result<ClipOpResult> {
    if !req.src_path.exists() {
        bail!("Исходный файл не найден: {}", req.src_path.display());
    }

    let _mf = OpsMfGuard::init()?;

    let tmp_path = req.dst_path.with_extension("compress.tmp.mp4");
    let _ = std::fs::remove_file(&tmp_path);

    let run_res = match compress_clip_pass(
        req,
        &tmp_path,
        true,
        &progress_permille,
        &cancel,
        &on_progress,
    ) {
        Ok(dur) => Ok(dur),
        Err(hw_err) if !cancel.load(Ordering::Relaxed) => {
            warn!(
                error = %hw_err,
                "Hardware IMFSinkWriter pass failed; retrying with Windows software H.264 encoder"
            );
            let _ = std::fs::remove_file(&tmp_path);
            progress_permille.store(0, Ordering::Relaxed);
            compress_clip_pass(
                req,
                &tmp_path,
                false,
                &progress_permille,
                &cancel,
                &on_progress,
            )
        }
        Err(err) => Err(err),
    };

    let duration_secs = match run_res {
        Ok(d) => d,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if req.dst_path.exists() {
        let _ = std::fs::remove_file(&req.dst_path);
    }
    std::fs::rename(&tmp_path, &req.dst_path).with_context(|| {
        format!(
            "Не удалось сохранить сжатый клип в {}",
            req.dst_path.display()
        )
    })?;

    let size_bytes = std::fs::metadata(&req.dst_path).map(|m| m.len()).unwrap_or(0);
    progress_permille.store(1000, Ordering::Relaxed);
    on_progress();

    info!(
        src = %req.src_path.display(),
        dst = %req.dst_path.display(),
        out_res = format_args!("{}x{}", req.plan.out_width, req.plan.out_height),
        video_kbps = req.plan.video_bitrate_bps / 1000,
        audio_kbps = req.plan.audio_bitrate_kbps,
        duration_secs = format_args!("{:.2}", duration_secs),
        size_mb = format_args!("{:.2}", size_bytes as f64 / (1024.0 * 1024.0)),
        "Clip compression completed cleanly"
    );

    Ok(ClipOpResult {
        output_path: req.dst_path.clone(),
        size_bytes,
        duration_secs,
    })
}

fn compress_clip_pass(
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

    // Read source FPS from native video media type (default 60/1).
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

    // Request NV12 output from IMFSourceReader (at native or target dimensions; we normalize and
    // scale tightly into `out_w x out_h` contiguous NV12 before feeding IMFSinkWriter).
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

    // Enable & configure audio decoding to 48 kHz stereo 16-bit PCM if the clip has audio.
    let has_audio = req.plan.audio_bitrate_kbps > 0
        && unsafe {
            if reader
                .SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true)
                .is_ok()
            {
                if let Ok(pcm_mt) = build_pcm16_48k_stereo_type() {
                    reader
                        .SetCurrentMediaType(
                            MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                            None,
                            &pcm_mt,
                        )
                        .is_ok()
                } else {
                    false
                }
            } else {
                false
            }
        };

    let writer = create_mp4_sink_writer(tmp_path, use_hw_writer)?;
    let writer_in_nv12 = build_nv12_media_type(out_w, out_h, fps_num, fps_den)?;
    let gop_frames = ((fps_num / fps_den.max(1)).clamp(24, 120)) * 2;
    let enc_params_vbr =
        build_video_encoding_params(req.plan.video_bitrate_bps, gop_frames, false).ok();
    let enc_params_cbr =
        build_video_encoding_params(req.plan.video_bitrate_bps, gop_frames, true).ok();

    // Configure H.264 output (universal compatibility for Discord/browsers), fallback to HEVC.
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
                    .SetInputMediaType(idx, &writer_in_nv12, enc_params_cbr.as_ref())
                    .or_else(|_| {
                        writer.SetInputMediaType(idx, &writer_in_nv12, enc_params_vbr.as_ref())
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
                        .SetInputMediaType(idx, &writer_in_nv12, enc_params_cbr.as_ref())
                        .or_else(|_| {
                            writer.SetInputMediaType(idx, &writer_in_nv12, enc_params_vbr.as_ref())
                        })
                        .or_else(|_| writer.SetInputMediaType(idx, &writer_in_nv12, None))
                        .context("IMFSinkWriter::SetInputMediaType(NV12) failed")?;
                    idx
                }
            }
        }
    };

    let aud_dst_idx: Option<u32> = if has_audio {
        let dec_aud_mt = unsafe {
            reader
                .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
                .ok()
        };
        if let Some(in_aud_mt) = dec_aud_mt {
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
            if added_idx.is_none() {
                unsafe {
                    let _ = reader
                        .SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, false);
                }
            }
            added_idx
        } else {
            None
        }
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

    // Resolve exact numeric stream indices for `MF_SOURCE_READER_ANY_STREAM` dispatch.
    let mut vid_stream_id: Option<u32> = None;
    let mut aud_stream_id: Option<u32> = None;
    for idx in 0..16u32 {
        let Ok(mt) = (unsafe { reader.GetNativeMediaType(idx, 0) }) else {
            break;
        };
        let Ok(major) = (unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) }) else {
            continue;
        };
        if major == MFMediaType_Video && vid_stream_id.is_none() {
            vid_stream_id = Some(idx);
        } else if major == MFMediaType_Audio && aud_stream_id.is_none() {
            aud_stream_id = Some(idx);
        }
    }
    let vid_id = vid_stream_id.unwrap_or(0);

    let mut base_pts_hns: Option<i64> = None;
    let mut last_vid_rel_hns: i64 = -1;
    let mut vid_frames_written: u64 = 0;
    let mut last_notify = Instant::now();

    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("Сжатие отменено");
        }

        let mut stream_idx = 0u32;
        let mut flags = 0u32;
        let mut ts_hns = 0i64;
        let mut sample_opt = None;

        unsafe {
            reader
                .ReadSample(
                    MF_SOURCE_READER_ANY_STREAM.0 as u32,
                    0,
                    Some(&mut stream_idx),
                    Some(&mut flags),
                    Some(&mut ts_hns),
                    Some(&mut sample_opt),
                )
                .context("IMFSourceReader::ReadSample failed during compression")?;
        }

        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 && stream_idx == vid_id
        {
            let (nw, nh, ns) = read_video_nv12_layout(&reader, dec_w, dec_h);
            dec_w = nw;
            dec_h = nh;
            dec_stride = ns;
        }

        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            if stream_idx == vid_id {
                break;
            }
            continue;
        }
        let Some(sample) = sample_opt else {
            continue;
        };

        if stream_idx == vid_id {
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
        } else if Some(stream_idx) == aud_stream_id {
            let Some(a_dst) = aud_dst_idx else {
                continue;
            };
            if ts_hns < in_hns {
                continue;
            }
            if req.out_secs.is_some() && ts_hns > out_hns + 500_000 {
                continue;
            }
            let Some(base) = base_pts_hns else {
                continue;
            };
            if ts_hns < base {
                continue;
            }
            let rel_pts = (ts_hns - base).max(0);
            unsafe {
                let _ = sample.SetSampleTime(rel_pts);
                let _ = writer.WriteSample(a_dst, &sample);
            }
        }
    }

    if vid_frames_written == 0 {
        bail!("Не удалось перекодировать ни одного видеокадра");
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

/// Extracts a decoded NV12 `IMFSample` (which may carry a padded 2D pitch or different dimensions)
/// into a tightly packed, contiguous `out_w × out_h` NV12 `IMFSample` with exact PTS & duration.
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
        let dst_slice = unsafe { std::slice::from_raw_parts_mut(dst_ptr, dst_len) };

        if let Ok(buf2d) = src_buf.cast::<IMF2DBuffer>() {
            let mut src_ptr: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            unsafe {
                buf2d.Lock2D(&mut src_ptr, &mut pitch)?;
            }
            let pitch_u = (pitch.unsigned_abs() as usize).max(src_w as usize);
            let src_h_u = src_h as usize;
            let total_src = pitch_u * (src_h_u + src_h_u / 2);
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
            unsafe {
                let _ = buf2d.Unlock2D();
            }
        } else {
            let mut src_ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len: u32 = 0;
            unsafe {
                src_buf.Lock(&mut src_ptr, None, Some(&mut cur_len))?;
            }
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
        MFCreateAttributes(&mut attrs_opt, 5).context("MFCreateAttributes(enc_params) failed")?;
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
    let buf_bytes = ((bitrate_bps as u64) / 8).clamp(128 * 1024, 16 * 1024 * 1024) as u32;
    unsafe {
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, rc_mode);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonMaxBitRate, max_bps);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonBufferSize, buf_bytes);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncMPVGOPSize, gop_frames);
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
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType(VideoOut) failed")? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_pair(w, h))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_pair(fps_num, fps_den))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_pair(1, 1))?;
        mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32)?;
        if let Some(p) = profile {
            mt.SetUINT32(&MF_MT_MPEG2_PROFILE, p)?;
        }
    }
    Ok(mt)
}

fn build_pcm16_48k_stereo_type() -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType(PCM) failed")? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48_000 * 4)?;
    }
    Ok(mt)
}

fn build_aac_output_type(kbps: u32) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType(AAC) failed")? };
    let bytes_per_sec = (kbps.clamp(96, 320) * 1000) / 8;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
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
        let plan = compute_compress_plan(30.0, 2560, 1440, true, CompressMode::TargetSizeMb(10));
        assert_eq!(plan.out_width % 2, 0);
        assert_eq!(plan.out_height % 2, 0);
        assert!(plan.estimated_mb <= 10.5, "estimated_mb={}", plan.estimated_mb);
        assert!(plan.video_bitrate_bps >= 400_000);
    }

    #[test]
    fn real_trim_and_compress_when_clip_provided() {
        let Ok(clip_str) = std::env::var("REPLAY_TEST_CLIP") else {
            return;
        };
        let src = PathBuf::from(clip_str);
        assert!(src.exists(), "Test clip does not exist: {}", src.display());
        let src_size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);

        // Use a temporary directory with Cyrillic + spaces to verify full Unicode path safety!
        let test_dir = std::env::temp_dir().join(format!(
            "rust_replay_clipops_{}_Тест Кириллица",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&test_dir);
        std::fs::create_dir_all(&test_dir).expect("create test_dir");

        // 1a. Lossless Trim: short segment (0.0s .. 1.8s)
        let trim_short = test_dir.join("короткий откат_trim.mp4");
        let res_short = trim_clip_lossless(
            &TrimRequest {
                src_path: src.clone(),
                dst_path: trim_short.clone(),
                in_secs: 0.0,
                out_secs: 1.8,
            },
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| {}),
        )
        .expect("short trim_clip_lossless failed");
        let meta_short = crate::peek_mp4_metadata(&trim_short).expect("short trim mp4 unreadable");
        assert!(
            res_short.size_bytes > 5_000 && meta_short.duration_secs >= 1.2 && meta_short.duration_secs <= 2.5,
            "short trim unexpected: bytes={} dur={:.2}",
            res_short.size_bytes,
            meta_short.duration_secs
        );
        println!(
            "TRIM SHORT OK: {} bytes, dur={:.2}s ({}x{})",
            res_short.size_bytes, meta_short.duration_secs, meta_short.width, meta_short.height
        );

        // 1b. Lossless Trim: non-zero start (2.0s .. 4.2s)
        let trim_mid = test_dir.join("середина клипа_trim.mp4");
        let res_mid = trim_clip_lossless(
            &TrimRequest {
                src_path: src.clone(),
                dst_path: trim_mid.clone(),
                in_secs: 2.0,
                out_secs: 4.2,
            },
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| {}),
        )
        .expect("mid trim_clip_lossless failed");
        let meta_mid = crate::peek_mp4_metadata(&trim_mid).expect("mid trim mp4 unreadable");
        assert!(
            res_mid.size_bytes > 5_000 && meta_mid.duration_secs >= 1.5 && meta_mid.duration_secs <= 3.0,
            "mid trim unexpected: bytes={} dur={:.2}",
            res_mid.size_bytes,
            meta_mid.duration_secs
        );
        println!(
            "TRIM MID OK: {} bytes, dur={:.2}s ({}x{})",
            res_mid.size_bytes, meta_mid.duration_secs, meta_mid.width, meta_mid.height
        );

        // 2a. Compress: Discord preset (~10 MB target)
        let comp_discord = test_dir.join("клип под дискорд_discord.mp4");
        let discord_plan = compute_compress_plan(6.0, 1920, 1080, true, CompressMode::TargetSizeMb(10));
        let res_discord = compress_clip(
            &CompressRequest {
                src_path: src.clone(),
                dst_path: comp_discord.clone(),
                in_secs: None,
                out_secs: None,
                plan: discord_plan,
            },
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| {}),
        )
        .expect("discord compress_clip failed");
        let meta_disc = crate::peek_mp4_metadata(&comp_discord).expect("discord mp4 unreadable");
        assert!(
            res_discord.size_bytes > 5_000 && res_discord.size_bytes <= 10 * 1024 * 1024,
            "discord compress exceeded 10 MB or empty: {}",
            res_discord.size_bytes
        );
        println!(
            "COMPRESS DISCORD OK: {:.2} MB (orig {:.2} MB), dur={:.2}s ({}x{})",
            res_discord.size_bytes as f64 / (1024.0 * 1024.0),
            src_size as f64 / (1024.0 * 1024.0),
            meta_disc.duration_secs,
            meta_disc.width,
            meta_disc.height
        );

        // 2b. Compress: Quality 30% + Trim In/Out (1.5s .. 4.0s)
        let comp_trim = test_dir.join("сжатие с обрезкой_compressed.mp4");
        let trim_plan = compute_compress_plan(2.5, 1920, 1080, true, CompressMode::Quality(30));
        let res_trim_comp = compress_clip(
            &CompressRequest {
                src_path: src.clone(),
                dst_path: comp_trim.clone(),
                in_secs: Some(1.5),
                out_secs: Some(4.0),
                plan: trim_plan,
            },
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| {}),
        )
        .expect("trimmed compress_clip failed");
        let meta_tc = crate::peek_mp4_metadata(&comp_trim).expect("trimmed compress mp4 unreadable");
        assert!(
            res_trim_comp.size_bytes > 5_000 && meta_tc.duration_secs >= 2.0 && meta_tc.duration_secs <= 3.0,
            "trimmed compress unexpected: bytes={} dur={:.2}",
            res_trim_comp.size_bytes,
            meta_tc.duration_secs
        );
        println!(
            "COMPRESS+TRIM OK: {:.2} MB, dur={:.2}s ({}x{})",
            res_trim_comp.size_bytes as f64 / (1024.0 * 1024.0),
            meta_tc.duration_secs,
            meta_tc.width,
            meta_tc.height
        );

        // 2c. Verify software H.264 fallback path directly (no-AV1 / no-HW-MFT GPU scenario)
        let comp_sw = test_dir.join("software_h264_fallback.mp4");
        let _mf = OpsMfGuard::init().expect("MF init");
        let sw_dur = compress_clip_pass(
            &CompressRequest {
                src_path: src.clone(),
                dst_path: comp_sw.clone(),
                in_secs: Some(0.0),
                out_secs: Some(2.0),
                plan: compute_compress_plan(2.0, 1920, 1080, true, CompressMode::Quality(50)),
            },
            &comp_sw,
            false,
            &Arc::new(AtomicU32::new(0)),
            &Arc::new(AtomicBool::new(false)),
            &(Arc::new(|| {}) as Arc<dyn Fn() + Send + Sync>),
        )
        .expect("software H.264 fallback compress_clip_pass failed");
        let meta_sw = crate::peek_mp4_metadata(&comp_sw).expect("sw h264 mp4 unreadable");
        assert!(sw_dur >= 1.5 && meta_sw.duration_secs >= 1.5);
        println!(
            "COMPRESS SW H264 FALLBACK OK: {:.2} MB, dur={:.2}s ({}x{})",
            std::fs::metadata(&comp_sw).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0),
            meta_sw.duration_secs,
            meta_sw.width,
            meta_sw.height
        );

        let _ = std::fs::remove_dir_all(&test_dir);
    }
}
