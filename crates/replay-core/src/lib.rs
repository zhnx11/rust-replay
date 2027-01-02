#![forbid(unsafe_code)]

pub mod clip_notes;
pub mod config;
pub mod packet;
pub mod ring_buffer;
pub mod telemetry;

pub use clip_notes::{ClipNotesStore, validate_clip_rename};
pub use config::{
    AppConfig, AppLanguage, AudioModeConfig, CaptureBackendChoice, CaptureSource, CodecChoice,
    ColorRangeMode, EncoderLatencyMode, OutputResolution, OverlayCorner, PreviewZeroCopyMode,
    RateControlMode, ReplayProfile, ResolutionPreset, SaveSoundPreset, ScaleMode, profile_names_eq,
};
pub use packet::{
    AAC_FRAME_DURATION_HNS, AAC_FRAME_SAMPLES, AUDIO_BITS_PER_SAMPLE, AUDIO_BYTES_PER_FRAME,
    AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioTrack, DEFAULT_AAC_BITRATE_KBPS, EncodedAudioPacket,
    EncodedPacket,
};
pub use ring_buffer::{ReplaySnapshot, RingBuffer, RingBufferStats};
pub use telemetry::{EngineStatus, PipelineTelemetrySnapshot, RnnoiseMode, SavedReplayInfo};
