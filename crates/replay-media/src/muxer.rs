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
    MF_TRANSCODE_CONTAINERTYPE, MFCreateAttributes, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFSampleExtension_CleanPoint, MFTranscodeContainerType_MPEG4,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::HSTRING;

use replay_core::{AudioTrack, EncodedAudioPacket, EncodedPacket, ReplaySnapshot};

use crate::encoder::SendMediaType;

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
        *self.sender.lock().unwrap() = Some(tx);
        self.active.store(true, Ordering::Release);
    }

    pub fn detach(&self) -> Option<mpsc::Sender<LiveMuxPacket>> {
        self.active.store(false, Ordering::Release);
        self.sender.lock().unwrap().take()
    }

    #[inline]
    pub fn send_video(&self, pkt: &Arc<EncodedPacket>) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(guard) = self.sender.lock() {
            if let Some(ref tx) = *guard {
                let _ = tx.send(LiveMuxPacket::Video(Arc::clone(pkt)));
            }
        }
    }

    #[inline]
    pub fn send_audio(&self, track: AudioTrack, pkt: &Arc<EncodedAudioPacket>) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(guard) = self.sender.lock() {
            if let Some(ref tx) = *guard {
                let msg = match track {
                    AudioTrack::GameSystem => LiveMuxPacket::Track1Audio(Arc::clone(pkt)),
                    AudioTrack::Microphone => LiveMuxPacket::Track2Mic(Arc::clone(pkt)),
                };
                let _ = tx.send(msg);
            }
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

struct ThreadComGuard;

impl ThreadComGuard {
    fn init() -> Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() {
                return Err(windows::core::Error::from(hr))
                    .context("Muxer thread CoInitializeEx(COINIT_MULTITHREADED) failed");
            }
        }
        Ok(Self)
    }
}

impl Drop for ThreadComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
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
    let _com_guard = ThreadComGuard::init()?;

    let (sys_written, mic_written) =
        write_passthrough_mp4(&output_path, video, snapshot, media_types)?;

    let file_size = std::fs::metadata(&output_path)
        .map(|m| m.len())
        .unwrap_or(0);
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
        "Replay saved via passthrough MP4 muxer (zero re-encoding)"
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
            .context("MFCreateSinkWriterFromURL (live recording) failed")?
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
            .context("IMFSinkWriter::BeginWriting (live recording) failed")?;
    }

    info!(
        path = %output_path.display(),
        game = %options.game_name,
        "Direct streaming MP4 recording started (passthrough)"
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

    unsafe {
        sink_writer
            .Finalize()
            .context("IMFSinkWriter::Finalize (live recording) failed")?;
    }

    if v_count == 0 {
        let _ = std::fs::remove_file(&output_path);
        bail!("Direct recording stopped before receiving any video keyframe");
    }

    let size_mb = std::fs::metadata(&output_path)
        .map(|m| m.len() as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);
    let duration_secs = last_video_end_pts as f64 / 10_000_000.0;

    info!(
        path = %output_path.display(),
        video_packets = v_count,
        audio1_packets = a1_count,
        audio2_packets = a2_count,
        duration_secs = format_args!("{:.2}", duration_secs),
        size_mb = format_args!("{:.2}", size_mb),
        "Direct streaming MP4 recording finalized cleanly"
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
            .context("MFCreateSinkWriterFromURL (passthrough) failed")?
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
            .context("IMFSinkWriter::BeginWriting (passthrough) failed")?;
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
        if let Some(pts) = next_s {
            if pick.is_none() || pts < pick.unwrap().1 {
                pick = Some((1, pts));
            }
        }
        if let Some(pts) = next_m {
            if pick.is_none() || pts < pick.unwrap().1 {
                pick = Some((2, pts));
            }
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
                let stream_id = sys_audio.unwrap().0;
                write_sample(
                    &sink_writer,
                    stream_id,
                    &pkt.data,
                    pts,
                    pkt.duration_100ns,
                    true,
                )?;
            }
            Some((2, _)) => {
                let pkt = &m_slice[m_idx];
                m_idx += 1;
                let pts = shift_monotonic(pkt.pts_100ns, start_pts, &mut prev_m_pts);
                let stream_id = mic_audio.unwrap().0;
                write_sample(
                    &sink_writer,
                    stream_id,
                    &pkt.data,
                    pts,
                    pkt.duration_100ns,
                    true,
                )?;
            }
            _ => unreachable!(),
        }
    }

    unsafe {
        sink_writer
            .Finalize()
            .context("IMFSinkWriter::Finalize (passthrough) failed")?;
    }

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
    (((frame_idx as u128) * 10_000_000u128 + (fps_u128 - 1)) / fps_u128) as i64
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
    unsafe {
        let len = data.len() as u32;
        let buffer = MFCreateMemoryBuffer(len).context("MFCreateMemoryBuffer failed")?;
        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        buffer
            .Lock(&mut dst_ptr, None, None)
            .context("IMFMediaBuffer::Lock failed")?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), dst_ptr, data.len());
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
            .context("IMFSinkWriter::WriteSample (passthrough) failed")?;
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
