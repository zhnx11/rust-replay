use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result, bail};
use chrono::Local;
use tracing::{error, info, warn};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFSinkWriter, MF_MT_FRAME_RATE, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_TRANSCODE_CONTAINERTYPE, MF_VERSION, MFCreateAttributes, MFCreateMemoryBuffer,
    MFCreateSample, MFCreateSinkWriterFromURL, MFSampleExtension_CleanPoint, MFSTARTUP_FULL,
    MFShutdown, MFStartup, MFTranscodeContainerType_MPEG4,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::HSTRING;

use replay_core::{AudioTrack, EncodedAudioPacket, EncodedPacket, ReplaySnapshot};

use crate::encoder::SendMediaType;

/// Minimum valid MP4 file size in bytes (64 KB) required before renaming `.mp4.tmp` -> `.mp4`.
const MIN_VALID_MP4_BYTES: u64 = 64 * 1024;

#[inline]
fn mf_err(op: &str, err: windows::core::Error) -> anyhow::Error {
    anyhow::anyhow!("{op} failed (HRESULT=0x{:08x}): {err}", err.code().0 as u32)
}

fn build_tmp_mp4_path(final_path: &Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

/// Media types passed to the passthrough MP4 muxer (one per active compressed track).
pub struct MuxMediaTypes {
    pub video: SendMediaType,
    pub system_audio: Option<SendMediaType>,
    pub mic_audio: Option<SendMediaType>,
}

/// Output naming, folder sorting, and auto-cleanup options for saved MP4 clips.
#[derive(Debug, Clone)]
pub struct SaveOptions {
    pub root_output_dir: PathBuf,
    pub game_name: String,
    pub sort_by_game_folder: bool,
    pub max_folder_gb: u32,
}

impl SaveOptions {
    pub fn target_dir(&self) -> PathBuf {
        if self.sort_by_game_folder {
            self.root_output_dir.join(&self.game_name)
        } else {
            self.root_output_dir.clone()
        }
    }
}

/// Packet forwarded to a live direct-recording MP4 writer thread (zero-copy `Arc` handles).
pub enum LiveMuxPacket {
    Video(Arc<EncodedPacket>),
    Track1Audio(Arc<EncodedAudioPacket>),
    Track2Mic(Arc<EncodedAudioPacket>),
    Finish,
}

/// Zero-overhead broadcast hub that forwards compressed packets to an active `LiveMp4Recorder`
/// when direct recording (`Alt+F9`) is running, and costs only a single `Relaxed` atomic load when idle.
#[derive(Clone, Default)]
pub struct LivePacketHub {
    active: Arc<AtomicBool>,
    sender: Arc<Mutex<Option<mpsc::Sender<LiveMuxPacket>>>>,
}

impl LivePacketHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach(&self, tx: mpsc::Sender<LiveMuxPacket>) {
        *self.sender.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        self.active.store(true, Ordering::Release);
    }

    pub fn detach(&self) -> Option<mpsc::Sender<LiveMuxPacket>> {
        self.active.store(false, Ordering::Release);
        self.sender.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    #[inline]
    pub fn send_video(&self, pkt: &Arc<EncodedPacket>) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let guard = self.sender.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref tx) = *guard {
            let _ = tx.send(LiveMuxPacket::Video(Arc::clone(pkt)));
        }
    }

    #[inline]
    pub fn send_audio(&self, track: AudioTrack, pkt: &Arc<EncodedAudioPacket>) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let guard = self.sender.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref tx) = *guard {
            let msg = match track {
                AudioTrack::GameSystem => LiveMuxPacket::Track1Audio(Arc::clone(pkt)),
                AudioTrack::Microphone => LiveMuxPacket::Track2Mic(Arc::clone(pkt)),
            };
            let _ = tx.send(msg);
        }
    }
}

/// Active background streaming passthrough MP4 recorder (Start / Stop via `Alt+F9`).
/// Reuses the exact same hardware-encoded AV1/HEVC/H.264 + AAC packets with zero re-encoding.
pub struct LiveMp4Recorder {
    started_at: Instant,
    join_handle: Option<JoinHandle<Result<(PathBuf, f64, f64)>>>,
}

impl LiveMp4Recorder {
    pub fn start(
        media_types: MuxMediaTypes,
        options: SaveOptions,
        hub: &LivePacketHub,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<LiveMuxPacket>();
        hub.attach(tx);

        let handle = thread::Builder::new()
            .name("live-mp4-writer".to_string())
            .spawn(move || run_live_writer_thread(rx, media_types, options))
            .context("Failed to spawn live-mp4-writer thread")?;

        Ok(Self {
            started_at: Instant::now(),
            join_handle: Some(handle),
        })
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    pub fn finish(mut self, hub: &LivePacketHub) -> Result<(PathBuf, f64, f64)> {
        if let Some(tx) = hub.detach() {
            let _ = tx.send(LiveMuxPacket::Finish);
        }
        let handle = self
            .join_handle
            .take()
            .context("LiveMp4Recorder already finished")?;
        handle
            .join()
            .map_err(|_| anyhow::anyhow!("live-mp4-writer thread panicked"))?
    }
}

/// RAII guard for COM MTA + Media Foundation on background muxer threads.
/// Holds an independent `MFStartup` reference count so concurrent `ReplayEngine::stop()`
/// (`MFShutdown`) can never tear down Media Foundation while `IMFSinkWriter::Finalize` is running.
struct ThreadComGuard {
    com_ok: bool,
    mf_ok: bool,
}

impl ThreadComGuard {
    fn init() -> Result<Self> {
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK and S_FALSE require a matching CoUninitialize; RPC_E_CHANGED_MODE does not.
        let com_ok = com_hr.is_ok();
        if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            if com_ok {
                unsafe {
                    CoUninitialize();
                }
            }
            return Err(err).context("MFStartup failed in MP4 muxer thread");
        }
        Ok(Self {
            com_ok,
            mf_ok: true,
        })
    }
}

impl Drop for ThreadComGuard {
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

/// Spawns a background thread to mux a synchronized A/V snapshot into an MP4 file using
/// `IMFSinkWriter` in pure stream-copy / passthrough mode (zero re-encoding), followed by
/// optional folder quota auto-cleanup.
pub fn spawn_save_replay<F>(
    snapshot: ReplaySnapshot,
    media_types: MuxMediaTypes,
    options: SaveOptions,
    on_complete: F,
) -> Result<JoinHandle<Result<PathBuf>>>
where
    F: FnOnce(&Result<PathBuf>) + Send + 'static,
{
    let handle = thread::Builder::new()
        .name("replay-muxer".to_string())
        .spawn(move || {
            let res = save_replay_sync(&snapshot, &media_types, &options);
            if let Err(ref err) = res {
                error!(error = %err, "Failed to save replay MP4");
            }
            on_complete(&res);
            res
        })
        .context("Failed to spawn replay muxer background thread")?;

    Ok(handle)
}

fn save_replay_sync(
    snapshot: &ReplaySnapshot,
    media_types: &MuxMediaTypes,
    options: &SaveOptions,
) -> Result<PathBuf> {
    let start = Instant::now();

    if snapshot.video.is_empty() {
        bail!("Cannot save replay: video snapshot contains 0 packets");
    }

    let first_kf_idx = snapshot
        .video
        .iter()
        .position(|p| p.is_keyframe)
        .context("Cannot save replay: no keyframe found in video snapshot")?;
    let video = &snapshot.video[first_kf_idx..];

    let target_dir = options.target_dir();
    std::fs::create_dir_all(&target_dir)
        .with_context(|| format!("Failed to create output directory {}", target_dir.display()))?;

    let output_path = build_unique_clip_path(&target_dir, &options.game_name);
    let tmp_path = build_tmp_mp4_path(&output_path);
    let _com_guard = ThreadComGuard::init()?;

    // Write atomically to `*.mp4.tmp` first, finalize & close IMFSinkWriter completely, verify
    // size > 64 KB and >= 1 video packet, and only then rename to the final `.mp4`.
    let write_res = write_passthrough_mp4(&tmp_path, video, snapshot, media_types);
    let (sys_written, mic_written) = match write_res {
        Ok(counts) => counts,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    let file_size = std::fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
    if file_size <= MIN_VALID_MP4_BYTES {
        let _ = std::fs::remove_file(&tmp_path);
        bail!(
            "Итоговый файл повреждён или пуст ({:.1} КБ <= 64 КБ, видеопакетов: {})",
            file_size as f64 / 1024.0,
            video.len()
        );
    }

    if let Err(err) = std::fs::rename(&tmp_path, &output_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "Failed to atomically rename {} -> {}",
                tmp_path.display(),
                output_path.display()
            )
        });
    }

    let duration_secs =
        snapshot.end_pts_100ns.saturating_sub(snapshot.start_pts_100ns) as f64 / 10_000_000.0;

    info!(
        path = %output_path.display(),
        game = %options.game_name,
        video_packets = video.len(),
        system_audio_packets = sys_written,
        mic_audio_packets = mic_written,
        duration_secs = format_args!("{:.3}", duration_secs),
        size_mb = format_args!("{:.2}", file_size as f64 / (1024.0 * 1024.0)),
        mux_ms = start.elapsed().as_millis(),
        "Replay saved atomically via passthrough MP4 muxer (zero re-encoding)"
    );

    enforce_folder_quota(&options.root_output_dir, options.max_folder_gb, &output_path);

    Ok(output_path)
}

fn run_live_writer_thread(
    rx: mpsc::Receiver<LiveMuxPacket>,
    media_types: MuxMediaTypes,
    options: SaveOptions,
) -> Result<(PathBuf, f64, f64)> {
    let _com_guard = ThreadComGuard::init()?;

    let target_dir = options.target_dir();
    std::fs::create_dir_all(&target_dir)
        .with_context(|| format!("Failed to create output directory {}", target_dir.display()))?;
    let output_path = build_unique_clip_path(&target_dir, &options.game_name);
    let tmp_path = build_tmp_mp4_path(&output_path);

    let write_res = (|| -> Result<(u64, u64, u64, i64)> {
        let mut attrs: Option<IMFAttributes> = None;
        unsafe {
            MFCreateAttributes(&mut attrs, 2).map_err(|e| mf_err("MFCreateAttributes", e))?;
        }
        let attrs = attrs.context("MFCreateAttributes returned null")?;
        unsafe {
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        }

        let url = HSTRING::from(tmp_path.as_os_str());
        let sink_writer = unsafe {
            MFCreateSinkWriterFromURL(&url, None, &attrs)
                .map_err(|e| mf_err("MFCreateSinkWriterFromURL (live recording)", e))?
        };

        let video_stream = add_passthrough_stream(&sink_writer, &media_types.video, "live-video")?;
        let track1_stream = match media_types.system_audio {
            Some(ref mt) => Some(add_passthrough_stream(&sink_writer, mt, "live-audio-1")?),
            None => None,
        };
        let track2_stream = match media_types.mic_audio {
            Some(ref mt) => Some(add_passthrough_stream(&sink_writer, mt, "live-audio-2")?),
            None => None,
        };

        unsafe {
            sink_writer
                .BeginWriting()
                .map_err(|e| mf_err("IMFSinkWriter::BeginWriting (live recording)", e))?;
        }

        info!(
            path = %output_path.display(),
            game = %options.game_name,
            "Direct streaming MP4 recording started (atomic passthrough)"
        );

        let video_fps = extract_video_fps(&media_types.video);
        let cfr_dur_hns = cfr_video_duration_100ns(video_fps);

        // Wait for the first video keyframe so frame 0 is guaranteed to be a clean IDR at PTS = 0.
        let mut start_pts: Option<i64> = None;
        let mut next_min_v_slot: u64 = 0;
        let mut last_video_end_pts: i64 = 0;
        let mut prev_a1_pts: i64 = -1;
        let mut prev_a2_pts: i64 = -1;
        let mut v_count: u64 = 0;
        let mut a1_count: u64 = 0;
        let mut a2_count: u64 = 0;

        while let Ok(pkt) = rx.recv() {
            match pkt {
                LiveMuxPacket::Finish => break,
                LiveMuxPacket::Video(v) => {
                    let base = match start_pts {
                        Some(b) => b,
                        None => {
                            if !v.is_keyframe {
                                continue;
                            }
                            start_pts = Some(v.pts_100ns);
                            v.pts_100ns
                        }
                    };
                    let slot = cfr_slot_index(v.pts_100ns, base, video_fps).max(next_min_v_slot);
                    next_min_v_slot = slot + 1;
                    let pts = cfr_video_pts_100ns(slot, video_fps);
                    last_video_end_pts = cfr_video_pts_100ns(slot + 1, video_fps);
                    write_sample(
                        &sink_writer,
                        video_stream,
                        &v.data,
                        pts,
                        cfr_dur_hns,
                        v.is_keyframe,
                    )?;
                    v_count += 1;
                }
                LiveMuxPacket::Track1Audio(a) => {
                    let (Some(base), Some(stream_id)) = (start_pts, track1_stream) else {
                        continue;
                    };
                    if a.pts_100ns.saturating_add(a.duration_100ns) <= base {
                        continue;
                    }
                    let pts = shift_monotonic(a.pts_100ns, base, &mut prev_a1_pts);
                    write_sample(&sink_writer, stream_id, &a.data, pts, a.duration_100ns, true)?;
                    a1_count += 1;
                }
                LiveMuxPacket::Track2Mic(a) => {
                    let (Some(base), Some(stream_id)) = (start_pts, track2_stream) else {
                        continue;
                    };
                    if a.pts_100ns.saturating_add(a.duration_100ns) <= base {
                        continue;
                    }
                    let pts = shift_monotonic(a.pts_100ns, base, &mut prev_a2_pts);
                    write_sample(&sink_writer, stream_id, &a.data, pts, a.duration_100ns, true)?;
                    a2_count += 1;
                }
            }
        }

        if v_count > 0 {
            unsafe {
                sink_writer
                    .Finalize()
                    .map_err(|e| mf_err("IMFSinkWriter::Finalize (live recording)", e))?;
            }
        }
        drop(sink_writer);
        Ok((v_count, a1_count, a2_count, last_video_end_pts))
    })();

    let (v_count, a1_count, a2_count, last_video_end_pts) = match write_res {
        Ok(v) => v,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if v_count == 0 {
        let _ = std::fs::remove_file(&tmp_path);
        bail!("Прямая запись остановлена до получения первого ключевого кадра (IDR)");
    }

    let file_size = std::fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
    if file_size <= MIN_VALID_MP4_BYTES {
        let _ = std::fs::remove_file(&tmp_path);
        bail!(
            "Файл прямой записи повреждён или пуст ({:.1} КБ <= 64 КБ)",
            file_size as f64 / 1024.0
        );
    }

    if let Err(err) = std::fs::rename(&tmp_path, &output_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "Failed to atomically rename live recording {} -> {}",
                tmp_path.display(),
                output_path.display()
            )
        });
    }

    let size_mb = file_size as f64 / (1024.0 * 1024.0);
    let duration_secs = last_video_end_pts as f64 / 10_000_000.0;

    info!(
        path = %output_path.display(),
        video_packets = v_count,
        audio1_packets = a1_count,
        audio2_packets = a2_count,
        duration_secs = format_args!("{:.2}", duration_secs),
        size_mb = format_args!("{:.2}", size_mb),
        "Direct streaming MP4 recording finalized atomically"
    );

    enforce_folder_quota(&options.root_output_dir, options.max_folder_gb, &output_path);

    Ok((output_path, duration_secs, size_mb))
}

fn write_passthrough_mp4(
    output_path: &Path,
    video: &[Arc<EncodedPacket>],
    snapshot: &ReplaySnapshot,
    media_types: &MuxMediaTypes,
) -> Result<(usize, usize)> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs, 2).context("MFCreateAttributes failed")?;
    }
    let attrs = attrs.context("MFCreateAttributes returned null")?;
    unsafe {
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
    }

    let url = HSTRING::from(output_path.as_os_str());
    let sink_writer = unsafe {
        MFCreateSinkWriterFromURL(&url, None, &attrs)
            .map_err(|e| mf_err("MFCreateSinkWriterFromURL (passthrough)", e))?
    };

    let video_stream_idx = add_passthrough_stream(&sink_writer, &media_types.video, "video")?;

    let sys_has_valid = snapshot.system_audio.iter().any(|p| !p.data.is_empty());
    let sys_audio = if sys_has_valid {
        if let Some(ref mt) = media_types.system_audio {
            let idx = add_passthrough_stream(&sink_writer, mt, "system_audio")?;
            Some((idx, snapshot.system_audio.as_slice()))
        } else {
            None
        }
    } else {
        None
    };

    let mic_has_valid = snapshot.mic_audio.iter().any(|p| !p.data.is_empty());
    let mic_audio = if mic_has_valid {
        if let Some(ref mt) = media_types.mic_audio {
            let idx = add_passthrough_stream(&sink_writer, mt, "mic_audio")?;
            Some((idx, snapshot.mic_audio.as_slice()))
        } else {
            None
        }
    } else {
        None
    };

    unsafe {
        sink_writer
            .BeginWriting()
            .map_err(|e| mf_err("IMFSinkWriter::BeginWriting (passthrough)", e))?;
    }

    let video_fps = extract_video_fps(&media_types.video);
    let cfr_dur_hns = cfr_video_duration_100ns(video_fps);

    let start_pts = video[0].pts_100ns;
    let mut v_idx = 0usize;
    let mut s_idx = 0usize;
    let mut m_idx = 0usize;
    let mut next_min_v_slot: u64 = 0;

    let mut prev_s_pts: i64 = -1;
    let mut prev_m_pts: i64 = -1;

    let s_slice = sys_audio.map(|(_, s)| s).unwrap_or(&[]);
    let m_slice = mic_audio.map(|(_, s)| s).unwrap_or(&[]);

    loop {
        let next_v = video.get(v_idx).map(|p| p.pts_100ns);
        let next_s = s_slice.get(s_idx).map(|p| p.pts_100ns);
        let next_m = m_slice.get(m_idx).map(|p| p.pts_100ns);

        let mut pick: Option<(u8, i64)> = None;
        if let Some(pts) = next_v {
            pick = Some((0, pts));
        }
        if let Some(pts) = next_s
            && pick.is_none_or(|(_, best)| pts < best)
        {
            pick = Some((1, pts));
        }
        if let Some(pts) = next_m
            && pick.is_none_or(|(_, best)| pts < best)
        {
            pick = Some((2, pts));
        }

        match pick {
            None => break,
            Some((0, _)) => {
                let pkt = &video[v_idx];
                v_idx += 1;
                let slot = cfr_slot_index(pkt.pts_100ns, start_pts, video_fps).max(next_min_v_slot);
                next_min_v_slot = slot + 1;
                let pts = cfr_video_pts_100ns(slot, video_fps);
                write_sample(
                    &sink_writer,
                    video_stream_idx,
                    &pkt.data,
                    pts,
                    cfr_dur_hns,
                    pkt.is_keyframe,
                )?;
            }
            Some((1, _)) => {
                let pkt = &s_slice[s_idx];
                s_idx += 1;
                let pts = shift_monotonic(pkt.pts_100ns, start_pts, &mut prev_s_pts);
                if let Some((stream_id, _)) = sys_audio {
                    write_sample(
                        &sink_writer,
                        stream_id,
                        &pkt.data,
                        pts,
                        pkt.duration_100ns,
                        true,
                    )?;
                }
            }
            Some((2, _)) => {
                let pkt = &m_slice[m_idx];
                m_idx += 1;
                let pts = shift_monotonic(pkt.pts_100ns, start_pts, &mut prev_m_pts);
                if let Some((stream_id, _)) = mic_audio {
                    write_sample(
                        &sink_writer,
                        stream_id,
                        &pkt.data,
                        pts,
                        pkt.duration_100ns,
                        true,
                    )?;
                }
            }
            Some(_) => break,
        }
    }

    unsafe {
        sink_writer
            .Finalize()
            .map_err(|e| mf_err("IMFSinkWriter::Finalize (passthrough)", e))?;
    }
    drop(sink_writer);

    Ok((s_idx, m_idx))
}

fn add_passthrough_stream(
    sink_writer: &IMFSinkWriter,
    media_type: &SendMediaType,
    label: &str,
) -> Result<u32> {
    let mt = media_type.as_inner();
    let stream_idx = unsafe {
        sink_writer
            .AddStream(mt)
            .with_context(|| format!("IMFSinkWriter::AddStream ({label} passthrough) failed"))?
    };
    unsafe {
        sink_writer
            .SetInputMediaType(stream_idx, mt, None)
            .with_context(|| {
                format!("IMFSinkWriter::SetInputMediaType ({label} passthrough) failed")
            })?;
    }
    Ok(stream_idx)
}

fn extract_video_fps(media_type: &SendMediaType) -> u32 {
    let packed = unsafe { media_type.as_inner().GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0) };
    let num = (packed >> 32) as u32;
    let den = (packed & 0xFFFF_FFFF) as u32;
    if num > 0 && den > 0 {
        ((num as f64 / den as f64).round() as u32).max(1)
    } else {
        60
    }
}

/// Maps a video packet's 100ns timestamp (relative to `start_pts`) onto its exact integer CFR
/// frame slot. With 0 dropped frames this yields `0, 1, 2, ...` identically (producing a single
/// constant `stts` delta such as `1500` @ 60 FPS / 90 kHz); if an encoder drop ever occurs, the
/// slot advances cleanly by an exact integer frame multiple so audio stays in lockstep sync.
#[inline]
fn cfr_slot_index(raw_pts: i64, start_pts: i64, fps: u32) -> u64 {
    let delta_hns = raw_pts.saturating_sub(start_pts).max(0) as u128;
    ((delta_hns * fps.max(1) as u128 + 5_000_000u128) / 10_000_000u128) as u64
}

/// Strictly uniform CFR video PTS in 100ns ticks for frame `frame_idx`.
/// Using ceiling division ensures that converting 100ns ticks to a standard 90 kHz MP4 timescale
/// yields an exact constant delta (e.g. `1500` for 60 FPS, `3000` for 30 FPS, `1000` for 90 FPS,
/// `750` for 120 FPS) under both rounding and truncation.
#[inline]
fn cfr_video_pts_100ns(frame_idx: u64, fps: u32) -> i64 {
    let fps_u128 = fps.max(1) as u128;
    ((frame_idx as u128) * 10_000_000u128).div_ceil(fps_u128) as i64
}

/// Constant CFR video sample duration in 100ns ticks.
#[inline]
fn cfr_video_duration_100ns(fps: u32) -> i64 {
    let fps_i64 = fps.max(1) as i64;
    (10_000_000i64 + fps_i64 - 1) / fps_i64
}

#[inline]
fn shift_monotonic(raw_pts: i64, start_pts: i64, prev_pts: &mut i64) -> i64 {
    let mut shifted = raw_pts.saturating_sub(start_pts).max(0);
    if shifted <= *prev_pts {
        shifted = *prev_pts + 1;
    }
    *prev_pts = shifted;
    shifted
}

fn write_sample(
    sink_writer: &IMFSinkWriter,
    stream_index: u32,
    data: &[u8],
    pts_hns: i64,
    duration_hns: i64,
    is_clean_point: bool,
) -> Result<()> {
    let len = u32::try_from(data.len()).context("Encoded media packet exceeds u32::MAX bytes")?;
    unsafe {
        let buffer = MFCreateMemoryBuffer(len).context("MFCreateMemoryBuffer failed")?;
        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        buffer
            .Lock(&mut dst_ptr, None, None)
            .context("IMFMediaBuffer::Lock failed")?;
        if dst_ptr.is_null() {
            let _ = buffer.Unlock();
            bail!("IMFMediaBuffer::Lock returned null pointer");
        }
        if !data.is_empty() {
            std::ptr::copy_nonoverlapping(data.as_ptr(), dst_ptr, data.len());
        }
        buffer
            .Unlock()
            .context("IMFMediaBuffer::Unlock failed")?;
        buffer
            .SetCurrentLength(len)
            .context("IMFMediaBuffer::SetCurrentLength failed")?;

        let sample = MFCreateSample().context("MFCreateSample failed")?;
        sample
            .AddBuffer(&buffer)
            .context("IMFSample::AddBuffer failed")?;
        sample
            .SetSampleTime(pts_hns)
            .context("IMFSample::SetSampleTime failed")?;
        sample
            .SetSampleDuration(duration_hns)
            .context("IMFSample::SetSampleDuration failed")?;

        if is_clean_point {
            sample
                .SetUINT32(&MFSampleExtension_CleanPoint, 1)
                .context("Failed to set MFSampleExtension_CleanPoint")?;
        }

        sink_writer
            .WriteSample(stream_index, &sample)
            .map_err(|e| mf_err("IMFSinkWriter::WriteSample (passthrough)", e))?;
    }
    Ok(())
}

fn build_unique_clip_path(output_dir: &Path, game_prefix: &str) -> PathBuf {
    let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
    let prefix = if game_prefix.is_empty() {
        "Desktop"
    } else {
        game_prefix
    };
    let base = output_dir.join(format!("{prefix}_{stamp}.mp4"));
    if !base.exists() {
        return base;
    }
    for suffix in 2..=999 {
        let candidate = output_dir.join(format!("{prefix}_{stamp}_{suffix}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

/// Checks total `.mp4` size in `root_dir` (including 1-level game subfolders) and deletes the
/// oldest clips when exceeding `max_folder_gb` GB. Never deletes `keep_newest`.
fn enforce_folder_quota(root_dir: &Path, max_folder_gb: u32, keep_newest: &Path) {
    if max_folder_gb == 0 {
        return;
    }
    let limit_bytes = (max_folder_gb as u64).saturating_mul(1024 * 1024 * 1024);
    let mut mp4s = collect_mp4_files(root_dir);
    let mut total_bytes: u64 = mp4s.iter().map(|(_, sz, _)| *sz).sum();

    if total_bytes <= limit_bytes {
        return;
    }

    // Sort oldest first.
    mp4s.sort_by_key(|(mtime, _, _)| *mtime);

    let keep_canon = std::fs::canonicalize(keep_newest).ok();
    let mut removed_count = 0usize;
    let mut freed_bytes = 0u64;

    for (_, size, path) in mp4s {
        if total_bytes <= limit_bytes {
            break;
        }
        let is_newest = path == keep_newest
            || keep_canon
                .as_ref()
                .zip(std::fs::canonicalize(&path).ok())
                .is_some_and(|(a, b)| *a == b);
        if is_newest {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                total_bytes = total_bytes.saturating_sub(size);
                freed_bytes += size;
                removed_count += 1;
            }
            Err(err) => {
                warn!(path = %path.display(), error = %err, "Failed to auto-delete old replay");
            }
        }
    }

    if removed_count > 0 {
        info!(
            removed_count,
            freed_mb = format_args!("{:.1}", freed_bytes as f64 / (1024.0 * 1024.0)),
            limit_gb = max_folder_gb,
            "Auto-cleaned oldest replays to respect folder quota"
        );
    }
}

/// Collects `.mp4` files from `root_dir` and 1-level-deep game subfolders.
pub fn collect_mp4_files(root_dir: &Path) -> Vec<(SystemTime, u64, PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root_dir) else {
        return out;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            if is_mp4(&path) {
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                out.push((mtime, meta.len(), path));
            }
        } else if meta.is_dir() {
            if let Ok(sub_entries) = std::fs::read_dir(&path) {
                for sub in sub_entries.flatten() {
                    let sub_path = sub.path();
                    if let Ok(sub_meta) = sub.metadata() {
                        if sub_meta.is_file() && is_mp4(&sub_path) {
                            let mtime = sub_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                            out.push((mtime, sub_meta.len(), sub_path));
                        }
                    }
                }
            }
        }
    }

    out
}

fn is_mp4(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false)
}

/// Lightweight metadata extracted directly from an MP4 file's `moov` atom (pure Rust, < 0.2 ms,
/// zero external processes) for UI hover tooltips (`2560x1440 • 60 FPS • AV1`).
#[derive(Debug, Clone)]
pub struct Mp4ClipMeta {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: String,
    pub duration_secs: f64,
    pub audio_track_count: u8,
}

impl Mp4ClipMeta {
    pub fn summary_label(&self) -> String {
        let mut parts = Vec::new();
        if self.width > 0 && self.height > 0 {
            parts.push(format!("{}x{}", self.width, self.height));
        }
        if self.fps > 0 {
            parts.push(format!("{} FPS", self.fps));
        }
        if !self.codec.is_empty() {
            parts.push(self.codec.clone());
        }
        parts.join(" • ")
    }
}

pub fn peek_mp4_metadata(path: &Path) -> Option<Mp4ClipMeta> {
    let mut f = File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    let mut pos = 0u64;
    let mut hdr = [0u8; 8];

    // Walk top-level MP4 boxes until we find `moov` (skipping `mdat` without reading payload!).
    while pos + 8 <= file_len {
        f.seek(SeekFrom::Start(pos)).ok()?;
        if f.read_exact(&mut hdr).is_err() {
            break;
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = &hdr[4..8];
        let (box_size, header_len) = if size32 == 1 {
            let mut ext = [0u8; 8];
            f.read_exact(&mut ext).ok()?;
            (u64::from_be_bytes(ext), 16u64)
        } else if size32 == 0 {
            (file_len.saturating_sub(pos), 8u64)
        } else {
            (size32, 8u64)
        };
        if box_size < header_len || pos.saturating_add(box_size) > file_len {
            break;
        }
        if box_type == b"moov" {
            let payload_len = (box_size - header_len).min(2 * 1024 * 1024) as usize;
            let mut moov = vec![0u8; payload_len];
            f.read_exact(&mut moov).ok()?;
            return parse_moov_video_meta(&moov);
        }
        pos = pos.saturating_add(box_size);
    }
    None
}

fn parse_moov_video_meta(moov: &[u8]) -> Option<Mp4ClipMeta> {
    let mut offset = 0usize;
    let mut video_meta: Option<Mp4ClipMeta> = None;
    let mut audio_tracks: u8 = 0;
    while let Some((btype, body, next)) = next_box(moov, offset) {
        offset = next;
        if btype == b"trak" {
            if is_audio_trak(body) {
                audio_tracks = audio_tracks.saturating_add(1);
            } else if video_meta.is_none() {
                video_meta = parse_trak_if_video(body);
            }
        }
    }
    if let Some(ref mut meta) = video_meta {
        meta.audio_track_count = audio_tracks;
    }
    video_meta
}

fn is_audio_trak(trak: &[u8]) -> bool {
    let Some(mdia) = find_child_box(trak, b"mdia") else {
        return false;
    };
    let Some(hdlr) = find_child_box(mdia, b"hdlr") else {
        return false;
    };
    hdlr.len() >= 12 && &hdlr[8..12] == b"soun"
}

fn parse_trak_if_video(trak: &[u8]) -> Option<Mp4ClipMeta> {
    let mdia = find_child_box(trak, b"mdia")?;
    let hdlr = find_child_box(mdia, b"hdlr")?;
    if hdlr.len() < 12 || &hdlr[8..12] != b"vide" {
        return None;
    }

    // mdhd: timescale & duration (version 0: bytes 12..20; version 1: bytes 20..32)
    let mut timescale = 0u32;
    let mut duration_units = 0u64;
    if let Some(mdhd) = find_child_box(mdia, b"mdhd") {
        if !mdhd.is_empty() {
            let ver = mdhd[0];
            if ver == 0 && mdhd.len() >= 20 {
                timescale = u32::from_be_bytes([mdhd[12], mdhd[13], mdhd[14], mdhd[15]]);
                duration_units = u32::from_be_bytes([mdhd[16], mdhd[17], mdhd[18], mdhd[19]]) as u64;
            } else if ver == 1 && mdhd.len() >= 32 {
                timescale = u32::from_be_bytes([mdhd[20], mdhd[21], mdhd[22], mdhd[23]]);
                duration_units = u64::from_be_bytes([
                    mdhd[24], mdhd[25], mdhd[26], mdhd[27], mdhd[28], mdhd[29], mdhd[30], mdhd[31],
                ]);
            }
        }
    }
    let duration_secs = if timescale > 0 && duration_units > 0 {
        duration_units as f64 / timescale as f64
    } else {
        0.0
    };

    let minf = find_child_box(mdia, b"minf")?;
    let stbl = find_child_box(minf, b"stbl")?;

    let mut width = 0u32;
    let mut height = 0u32;
    let mut codec = String::new();
    if let Some(stsd) = find_child_box(stbl, b"stsd") {
        // FullBox: 4 bytes version/flags + 4 bytes entry_count, then sample entry box
        if stsd.len() > 8 {
            if let Some((fourcc, entry_body, _)) = next_box(stsd, 8) {
                codec = match fourcc {
                    b"av01" => "AV1".to_string(),
                    b"hvc1" | b"hev1" => "HEVC".to_string(),
                    b"avc1" | b"avc3" => "H.264".to_string(),
                    other => String::from_utf8_lossy(other).trim().to_string(),
                };
                // VisualSampleEntry: 6 reserved + 2 data_ref_idx + 16 pre_defined/reserved = 24 bytes before width(u16)/height(u16)
                if entry_body.len() >= 28 {
                    width = u16::from_be_bytes([entry_body[24], entry_body[25]]) as u32;
                    height = u16::from_be_bytes([entry_body[26], entry_body[27]]) as u32;
                }
            }
        }
    }

    let mut fps = 0u32;
    if timescale > 0 {
        if let Some(stts) = find_child_box(stbl, b"stts") {
            // FullBox(4) + entry_count(4) + first entry: sample_count(4) + sample_delta(4)
            if stts.len() >= 16 {
                let count = u32::from_be_bytes([stts[4], stts[5], stts[6], stts[7]]);
                let delta = u32::from_be_bytes([stts[12], stts[13], stts[14], stts[15]]);
                if count > 0 && delta > 0 {
                    fps = ((timescale as f64 / delta as f64).round() as u32).clamp(1, 240);
                }
            }
        }
    }

    Some(Mp4ClipMeta {
        width,
        height,
        fps,
        codec,
        duration_secs,
        audio_track_count: 0,
    })
}

fn find_child_box<'a>(data: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    let mut off = 0usize;
    while let Some((btype, body, next)) = next_box(data, off) {
        off = next;
        if btype == target {
            return Some(body);
        }
    }
    None
}

fn next_box(data: &[u8], offset: usize) -> Option<(&[u8; 4], &[u8], usize)> {
    if offset + 8 > data.len() {
        return None;
    }
    let size32 = u32::from_be_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ]) as usize;
    let btype: &[u8; 4] = data[offset + 4..offset + 8].try_into().ok()?;
    let (size, hdr) = if size32 == 1 {
        if offset + 16 > data.len() {
            return None;
        }
        let s64 = u64::from_be_bytes(data[offset + 8..offset + 16].try_into().ok()?) as usize;
        (s64, 16)
    } else if size32 == 0 {
        (data.len() - offset, 8)
    } else {
        (size32, 8)
    };
    if size < hdr || offset.saturating_add(size) > data.len() {
        return None;
    }
    Some((btype, &data[offset + hdr..offset + size], offset + size))
}
