#[cfg(target_os = "windows")]
pub mod audio_encoder;
#[cfg(target_os = "windows")]
pub mod encoder;
#[cfg(target_os = "windows")]
pub mod muxer;
#[cfg(target_os = "windows")]
pub mod preview;

#[cfg(target_os = "windows")]
pub use audio_encoder::AacEncoder;
#[cfg(target_os = "windows")]
pub use encoder::{EncoderConfig, HardwareEncoder, SendMediaType, VideoCodec};
#[cfg(target_os = "windows")]
pub use muxer::{
    LiveMp4Recorder, LiveMuxPacket, LivePacketHub, Mp4ClipMeta, MuxMediaTypes, SaveOptions,
    collect_mp4_files, peek_mp4_metadata, spawn_save_replay,
};
#[cfg(target_os = "windows")]
pub use preview::{PreviewFrame, PreviewStateSnapshot, ReadyThumbnail, ThumbnailService, VideoPreviewPlayer};
