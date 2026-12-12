pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_BITS_PER_SAMPLE: u32 = 16;
pub const AUDIO_BYTES_PER_FRAME: u32 = AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8); // 4 bytes
pub const DEFAULT_AAC_BITRATE_KBPS: u32 = 192;
/// One AAC-LC frame represents 1024 PCM stereo frames (~21.333 ms at 48 kHz).
pub const AAC_FRAME_SAMPLES: usize = 1024;
pub const AAC_FRAME_DURATION_HNS: i64 =
    (AAC_FRAME_SAMPLES as i64 * 10_000_000) / AUDIO_SAMPLE_RATE as i64; // 213_333 HNS

/// A single compressed video packet emitted by the hardware MFT (AV1 / HEVC / H.264).
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub data: Vec<u8>,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
}

/// A single compressed AAC audio packet produced by the Windows Media Foundation AAC Encoder MFT.
#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub data: Vec<u8>,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTrack {
    GameSystem,
    Microphone,
}
