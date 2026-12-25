#[cfg(target_os = "windows")]
pub mod audio_encoder;
#[cfg(target_os = "windows")]
pub mod clip_ops;
#[cfg(target_os = "windows")]
pub mod encoder;
#[cfg(target_os = "windows")]
pub mod muxer;
#[cfg(target_os = "windows")]
pub mod preview;

#[cfg(target_os = "windows")]
pub use audio_encoder::AacEncoder;
#[cfg(target_os = "windows")]
pub use clip_ops::{
    ClipOpResult, CompressMode, CompressPlan, CompressRequest, TrimRequest, compress_clip,
    compute_compress_plan, trim_clip_lossless, unique_sibling_path,
};
#[cfg(target_os = "windows")]
pub use encoder::{
    EncodeFrameTimings, EncoderConfig, GpuVendor, HardwareEncoder, QUALITY_VS_SPEED_FLOOR,
    SendMediaType, VideoCodec, select_initial_quality_vs_speed,
};
#[cfg(target_os = "windows")]
pub use muxer::{
    LiveMp4Recorder, LiveMuxPacket, LivePacketHub, Mp4ClipMeta, MuxMediaTypes, SaveOptions,
    collect_mp4_files, peek_mp4_metadata, spawn_save_replay,
};
#[cfg(target_os = "windows")]
pub use preview::{
    MetricSummary, PreviewFrame, PreviewFramePayload, PreviewPerfReport, PreviewStateSnapshot,
    ReadyThumbnail, SHARED_VRAM_SLOTS, SharedAdapterLuid, SharedSlotLease, ThumbnailService,
    VideoPreviewPlayer,
};
