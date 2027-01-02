use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoEncodeQP,
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate, IMFAttributes,
    IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformDrainComplete, METransformHaveOutput,
    METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFNominalRange_0_255, MFNominalRange_16_235,
    MFSampleExtension_CleanPoint, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_VERSION, MFShutdown, MFStartup,
    MFSTARTUP_FULL, MFTEnumEx, MFVideoFormat_AV1,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFVideoPrimaries_BT709, MFVideoTransFunc_709, MFVideoTransferMatrix_BT709,
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR,
    eAVEncCommonRateControlMode_Quality, eAVEncCommonRateControlMode_UnconstrainedVBR,
    eAVEncH264VProfile_High, eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};

use replay_core::{
    CodecChoice, ColorRangeMode, EncodedPacket, EncoderLatencyMode, OutputResolution,
    RateControlMode,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    Av1,
    Hevc,
    H264,
}

impl VideoCodec {
    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::Av1 => "AV1",
            VideoCodec::Hevc => "HEVC (H.265)",
            VideoCodec::H264 => "H.264 (AVC)",
        }
    }

    pub fn short_name(self) -> &'static str {
        match self {
            VideoCodec::Av1 => "AV1",
            VideoCodec::Hevc => "HEVC",
            VideoCodec::H264 => "H.264",
        }
    }

    pub fn mf_subtype(self) -> GUID {
        match self {
            VideoCodec::Av1 => MFVideoFormat_AV1,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::H264 => MFVideoFormat_H264,
        }
    }
}

pub const QUALITY_VS_SPEED_FLOOR: u32 = 35;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Amd,
    Nvidia,
    Intel,
    Other,
}

impl GpuVendor {
    pub fn name(self) -> &'static str {
        match self {
            GpuVendor::Amd => "AMD",
            GpuVendor::Nvidia => "NVIDIA",
            GpuVendor::Intel => "Intel",
            GpuVendor::Other => "Other",
        }
    }

    pub fn detect(vendor_id: u32, adapter_name: &str, mft_name: &str) -> Self {
        match vendor_id {
            0x1002 | 0x1022 => return GpuVendor::Amd,
            0x10DE => return GpuVendor::Nvidia,
            0x8086 => return GpuVendor::Intel,
            _ => {}
        }
        let hay = format!("{} {}", adapter_name, mft_name).to_ascii_lowercase();
        if hay.contains("amd") || hay.contains("radeon") {
            GpuVendor::Amd
        } else if hay.contains("nvidia")
            || hay.contains("geforce")
            || hay.contains("nvenc")
            || hay.contains("rtx")
            || hay.contains("gtx")
        {
            GpuVendor::Nvidia
        } else if hay.contains("intel")
            || hay.contains("qsv")
            || hay.contains("quicksync")
            || hay.contains("arc")
            || hay.contains("iris")
            || hay.contains("uhd")
        {
            GpuVendor::Intel
        } else {
            GpuVendor::Other
        }
    }
}

/// Selects the initial `CODECAPI_AVEncCommonQualityVsSpeed` (`0..=100`) ceiling per GPU vendor:
/// - `LowLatency` mode:
///   - **NVIDIA (`0x10DE`):** **`25`** (NVENC fast gaming preset with minimal silicon/GPU overhead
///     and low contention with high-FPS games like CS2).
///   - **AMD / Intel / Other:** **`50`** for minimum latency.
/// - `Quality` mode:
///   - **AMD (`0x1002`):** strictly **`70`** (never > 70 — `>= 74` enables 16-frame offline
///     Pre-Analysis on `AMDav1Encoder` that stalls 1440p60 real-time capture).
///   - **NVIDIA (`0x10DE`):** **`75`** (NVENC P4/P5 high-efficiency real-time tier without deep
///     32-frame lookahead; auto-stepped down by runtime watchdog if an older laptop GPU drops frames).
///   - **Intel (`0x8086`):** **`70`** (QuickSync TU4 real-time quality tier).
///   - **Other / unknown:** **`65`** (conservative real-time ceiling).
pub fn select_initial_quality_vs_speed(
    vendor_id: u32,
    adapter_name: &str,
    mft_name: &str,
    latency_mode: EncoderLatencyMode,
) -> u32 {
    let vendor = GpuVendor::detect(vendor_id, adapter_name, mft_name);
    if latency_mode == EncoderLatencyMode::LowLatency {
        // 50 keeps crisp text and motion detail in 1080p/1440p on NVENC (P3/P4) as well as AMD/Intel
        // while still running on the dedicated hardware encoder block with minimal game FPS impact.
        return 50;
    }
    match vendor {
        GpuVendor::Amd => 70,
        GpuVendor::Nvidia => 75,
        GpuVendor::Intel => 70,
        GpuVendor::Other => 65,
    }
}

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub gop_size: u32,
    pub rate_control: RateControlMode,
    pub quality_qp: u32,
    pub color_range: ColorRangeMode,
    pub latency_mode: EncoderLatencyMode,
    pub codec_choice: CodecChoice,
    pub gpu_vendor_id: u32,
    pub gpu_adapter_name: String,
    pub quality_vs_speed_override: Option<u32>,
}

/// Resolved Media Foundation rate-control parameters computed from [`EncoderConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedRateControl {
    /// Peak-constrained VBR (`eAVEncCommonRateControlMode_PeakConstrainedVBR`) with hard
    /// `MeanBitRate`, `MaxBitRate`, and 2-second VBV `BufferSize` enforced across AMD, NVIDIA,
    /// and Intel hardware MFTs. Used for `Vbr` and for `Quality` whenever a `bitrate_mbps` cap
    /// is configured so high-motion scenes (e.g. 1440p60 racing) can never explode to 500+ Mbps.
    PeakConstrainedVbr {
        mean_bps: u32,
        peak_bps: u32,
        vbv_bytes: u32,
    },
    /// Constant bitrate (`eAVEncCommonRateControlMode_CBR`) with tight peak ceiling.
    Cbr {
        mean_bps: u32,
        peak_bps: u32,
        vbv_bytes: u32,
    },
    /// Uncapped constant-QP mode (`eAVEncCommonRateControlMode_Quality`), used ONLY when
    /// `bitrate == 0` (no bitrate ceiling requested). Uses `CODECAPI_AVEncVideoEncodeQP` (`u64`)
    /// without an overriding high `CODECAPI_AVEncCommonQuality`.
    PureCqp {
        qp_u64: u64,
        fallback_mf_quality: u32,
        safety_peak_bps: u32,
        hint_avg_bps: u32,
    },
}

impl ResolvedRateControl {
    pub fn avg_bitrate_bps(self) -> u32 {
        match self {
            ResolvedRateControl::PeakConstrainedVbr { mean_bps, .. }
            | ResolvedRateControl::Cbr { mean_bps, .. } => mean_bps,
            ResolvedRateControl::PureCqp { hint_avg_bps, .. } => hint_avg_bps,
        }
    }
}

/// Packs `(qp_i, qp_p, qp_b)` into the 64-bit `VT_UI8` format expected by
/// `CODECAPI_AVEncVideoEncodeQP` (bits 0..16 = I, 16..32 = P, 32..48 = B).
#[inline]
fn pack_encode_qp_u64(qp_i: u16, qp_p: u16, qp_b: u16) -> u64 {
    (qp_i as u64) | ((qp_p as u64) << 16) | ((qp_b as u64) << 32)
}

#[inline]
fn compute_vbv_buffer_bytes(mean_bps: u32) -> u32 {
    // 2-second VBV buffer in bytes (`mean_bps * 2 / 8`), clamped to [512 KB, 32 MB].
    ((mean_bps as u64).saturating_mul(2) / 8).clamp(512 * 1024, 32 * 1024 * 1024) as u32
}

impl EncoderConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn from_app_settings(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_mbps: u32,
        gop_secs: u32,
        rate_control: RateControlMode,
        quality_qp: u32,
        color_range: ColorRangeMode,
        latency_mode: EncoderLatencyMode,
        codec_choice: CodecChoice,
    ) -> Self {
        let (even_w, even_h) = OutputResolution::clamp_even(width, height);
        let safe_fps = fps.max(1);
        // Use `fps * gop_secs` capped at 180 frames (e.g. 120 frames for 60 FPS @ 2 s, 180 frames
        // for 90 FPS @ 2 s) to avoid bloated I-frame spam while keeping replay trimming crisp.
        let gop_size = safe_fps
            .saturating_mul(gop_secs.clamp(1, 3))
            .clamp(safe_fps, 180);
        Self {
            width: even_w,
            height: even_h,
            fps: safe_fps,
            bitrate: bitrate_mbps.saturating_mul(1_000_000),
            gop_size,
            rate_control,
            quality_qp: quality_qp.clamp(16, 35),
            color_range,
            latency_mode,
            codec_choice,
            gpu_vendor_id: 0,
            gpu_adapter_name: String::new(),
            quality_vs_speed_override: None,
        }
    }

    pub fn with_gpu_adapter(mut self, vendor_id: u32, adapter_name: impl Into<String>) -> Self {
        self.gpu_vendor_id = vendor_id;
        self.gpu_adapter_name = adapter_name.into();
        self
    }

    pub fn resolved_quality_vs_speed(&self, mft_name: &str) -> u32 {
        let vendor = GpuVendor::detect(self.gpu_vendor_id, &self.gpu_adapter_name, mft_name);
        let ceiling = select_initial_quality_vs_speed(
            self.gpu_vendor_id,
            &self.gpu_adapter_name,
            mft_name,
            self.latency_mode,
        );
        match self.quality_vs_speed_override {
            Some(ov) => {
                // Hard safety guard: NEVER exceed 70 on AMD even if an override was requested.
                let max_allowed = if vendor == GpuVendor::Amd { 70 } else { 75 };
                ov.clamp(QUALITY_VS_SPEED_FLOOR, max_allowed)
            }
            None => ceiling,
        }
    }

    /// Resolves exact Media Foundation rate-control parameters (`MeanBitRate`, `MaxBitRate`,
    /// `BufferSize`, or pure `AVEncVideoEncodeQP`) for the selected codec and user bitrate budget.
    pub fn resolved_rate_control(&self, codec: VideoCodec) -> ResolvedRateControl {
        let qp = self.quality_qp.clamp(16, 35);
        match self.rate_control {
            RateControlMode::Cbr => {
                let mean_bps = self.bitrate.clamp(2_000_000, 60_000_000);
                // Keep CBR tightly bounded (`1.1x` peak headroom so strict MFTs never reject MaxBitRate).
                let peak_bps = ((mean_bps as u64).saturating_mul(11) / 10).min(66_000_000) as u32;
                let vbv_bytes = compute_vbv_buffer_bytes(mean_bps);
                ResolvedRateControl::Cbr {
                    mean_bps,
                    peak_bps,
                    vbv_bytes,
                }
            }
            RateControlMode::Vbr => {
                let mean_bps = self.bitrate.clamp(2_000_000, 60_000_000);
                let peak_bps = ((mean_bps as u64).saturating_mul(3) / 2).min(90_000_000) as u32;
                let vbv_bytes = compute_vbv_buffer_bytes(mean_bps);
                ResolvedRateControl::PeakConstrainedVbr {
                    mean_bps,
                    peak_bps,
                    vbv_bytes,
                }
            }
            RateControlMode::Quality => {
                if self.bitrate > 0 {
                    // When the user configures `bitrate_mbps`, enforce a REAL bitrate ceiling via
                    // `PeakConstrainedVBR` on all GPUs (AMD AMF, NVIDIA NVENC, Intel QSV): hardware
                    // MFTs ignore `AVEncCommonMaxBitRate` in `eAVEncCommonRateControlMode_Quality`,
                    // which caused 1440p60 AV1 scenes (e.g. Forza Horizon 6) to spike to 520+ Mbps.
                    // Higher QP (> 23, e.g. Compact preset QP 29) softly reduces the mean target
                    // below the configured cap, while QP <= 23 targets the exact user `bitrate_mbps`.
                    let cap_bps = self.bitrate.clamp(2_000_000, 60_000_000);
                    let qp_scale_pct = if qp <= 23 {
                        100u64
                    } else {
                        (100u64.saturating_sub(((qp - 23) as u64).saturating_mul(3))).clamp(60, 100)
                    };
                    let mean_bps = ((cap_bps as u64) * qp_scale_pct / 100)
                        .clamp(2_000_000, cap_bps as u64) as u32;
                    let peak_bps = ((mean_bps as u64).saturating_mul(3) / 2)
                        .min(((cap_bps as u64).saturating_mul(3) / 2).min(90_000_000))
                        as u32;
                    let vbv_bytes = compute_vbv_buffer_bytes(mean_bps);
                    ResolvedRateControl::PeakConstrainedVbr {
                        mean_bps,
                        peak_bps,
                        vbv_bytes,
                    }
                } else {
                    // Explicit uncapped CQP (`bitrate == 0`): pass `CODECAPI_AVEncVideoEncodeQP`
                    // directly without setting an overriding high `AVEncCommonQuality`.
                    let (qp_i, qp_p, qp_b) = match codec {
                        // AV1 qindex scale (`0..=255`): map H.264-style QP 16..35 -> qindex 64..140.
                        VideoCodec::Av1 => {
                            let base = (qp * 4).clamp(64, 180) as u16;
                            (base, base.saturating_add(8).min(220), base.saturating_add(16).min(235))
                        }
                        VideoCodec::Hevc | VideoCodec::H264 => {
                            let base = qp as u16;
                            (base, base.saturating_add(2).min(51), base.saturating_add(4).min(51))
                        }
                    };
                    ResolvedRateControl::PureCqp {
                        qp_u64: pack_encode_qp_u64(qp_i, qp_p, qp_b),
                        fallback_mf_quality: self.mf_common_quality(),
                        safety_peak_bps: 40_000_000,
                        hint_avg_bps: 15_000_000,
                    }
                }
            }
        }
    }

    /// Returns the resolved target average bitrate in bps for `MF_MT_AVG_BITRATE` and
    /// `CODECAPI_AVEncCommonMeanBitRate`.
    pub fn effective_bitrate_for_codec(&self, codec: VideoCodec) -> u32 {
        self.resolved_rate_control(codec).avg_bitrate_bps()
    }

    /// Conservative fallback mapping from visual QP (`16..=35`) onto Media Foundation's
    /// `CODECAPI_AVEncCommonQuality` (`0..=100`), used ONLY when a driver rejects
    /// `CODECAPI_AVEncVideoEncodeQP` in pure CQP (`bitrate == 0`) mode:
    /// QP 20 -> 60, QP 23 -> 54, QP 29 -> 42 (prevents near-lossless 500+ Mbps spikes).
    pub fn mf_common_quality(&self) -> u32 {
        let qp = self.quality_qp.clamp(16, 35);
        100u32.saturating_sub(qp.saturating_mul(2)).clamp(30, 70)
    }

    pub fn mf_nominal_range(&self) -> u32 {
        match self.color_range {
            ColorRangeMode::Limited => MFNominalRange_16_235.0 as u32,
            ColorRangeMode::Full => MFNominalRange_0_255.0 as u32,
        }
    }
}

/// Per-frame breakdown of hardware MFT encoding time (in milliseconds).
#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeFrameTimings {
    /// Time spent waiting for `METransformNeedInput` (async MFT backpressure / GPU queue wait).
    pub wait_event_ms: f64,
    /// Time spent wrapping the NV12 D3D11 surface and calling `IMFTransform::ProcessInput`.
    pub process_input_ms: f64,
    /// Time spent draining `METransformHaveOutput` and calling `IMFTransform::ProcessOutput`.
    pub process_output_ms: f64,
}

impl EncodeFrameTimings {
    #[inline]
    pub fn total_ms(self) -> f64 {
        self.wait_event_ms + self.process_input_ms + self.process_output_ms
    }
}

/// Thread-safe wrapper around an independent cloned `IMFMediaType` (safe to pass between
/// MTA COM threads initialized with `COINIT_MULTITHREADED`).
pub struct SendMediaType(IMFMediaType);

// SAFETY: All threads initialize COM with COINIT_MULTITHREADED (MTA), and `SendMediaType`
// wraps a freshly cloned `IMFMediaType` (`CopyAllItems`) owned exclusively by the recipient.
unsafe impl Send for SendMediaType {}

impl SendMediaType {
    pub fn from_media_type(src: &IMFMediaType) -> Result<Self> {
        let cloned = unsafe { MFCreateMediaType().context("MFCreateMediaType failed")? };
        unsafe {
            src.CopyAllItems(&cloned)
                .context("IMFMediaType::CopyAllItems failed")?;
        }
        Ok(Self(cloned))
    }

    pub fn as_inner(&self) -> &IMFMediaType {
        &self.0
    }
}

/// Direct hardware Media Foundation video encoder operating on an Async `IMFTransform` (MFT).
/// Keeps encoding decoupled from disk I/O so packets can be fed into an in-memory Ring Buffer.
pub struct HardwareEncoder {
    mft: Option<IMFTransform>,
    event_gen: Option<IMFMediaEventGenerator>,
    activate: IMFActivate,
    codec: VideoCodec,
    mft_name: String,
    config: EncoderConfig,
    active_quality_vs_speed: u32,
    input_stream_id: u32,
    output_stream_id: u32,
    is_async: bool,
    mft_provides_samples: bool,
    output_buffer_size: u32,
    pending_input_requests: u32,
    output_media_type: IMFMediaType,
    output_type_version: u64,
    output_type_refreshed_after_first_frame: bool,
    pre_reinit_seq_header: Option<Vec<u8>>,
    seq_header_changed_on_reinit: bool,
    frames_submitted: u64,
    packets_produced: u64,
    drained: bool,
    device_lost: bool,
}

impl HardwareEncoder {
    /// Enumerates hardware video encoders via `MFTEnumEx(MFT_ENUM_FLAG_HARDWARE)`, logs them,
    /// and initializes the highest-priority working Direct Hardware MFT: AV1 -> HEVC -> H.264.
    pub fn new(dxgi_manager: &IMFDXGIDeviceManager, config: &EncoderConfig) -> Result<Self> {
        let all_hw = enumerate_hardware_activates(None)?;
        info!(
            count = all_hw.len(),
            "Enumerated Media Foundation hardware video encoders:"
        );
        for (idx, (name, _)) in all_hw.iter().enumerate() {
            info!("  [HW MFT #{idx}] {name}");
        }
        drop(all_hw);

        let priority = codec_fallback_priority(config.codec_choice);
        let preferred_codec = priority[0];
        let mut last_error: Option<anyhow::Error> = None;

        for (idx, codec) in priority.into_iter().enumerate() {
            let candidates = enumerate_hardware_activates(Some(codec.mf_subtype()))?;
            if candidates.is_empty() {
                if idx == 0 && config.codec_choice != CodecChoice::Auto {
                    warn!(
                        requested_codec = codec.name(),
                        "Requested hardware encoder is not available on this GPU; automatically falling back to next supported codec (AV1 -> HEVC -> H.264)"
                    );
                } else {
                    info!(codec = codec.name(), "No hardware MFT found");
                }
                continue;
            }

            let names: Vec<&str> = candidates.iter().map(|(n, _)| n.as_str()).collect();
            info!(
                codec = codec.name(),
                encoders = ?names,
                "Hardware MFT available"
            );

            for (mft_name, activate) in candidates {
                info!(
                    codec = codec.name(),
                    mft = %mft_name,
                    width = config.width,
                    height = config.height,
                    fps = config.fps,
                    bitrate_mbps = config.bitrate as f64 / 1_000_000.0,
                    gop = config.gop_size,
                    rate_control = ?config.rate_control,
                    color_range = ?config.color_range,
                    latency_mode = ?config.latency_mode,
                    "Initializing Direct Hardware MFT"
                );

                match Self::try_init_mft(activate, mft_name.clone(), dxgi_manager, config, codec) {
                    Ok(encoder) => {
                        if codec != preferred_codec && config.codec_choice != CodecChoice::Auto {
                            warn!(
                                requested_codec = preferred_codec.name(),
                                active_codec = codec.name(),
                                mft = %encoder.mft_name,
                                "Hardware encoder fell back automatically because requested codec was unsupported on this GPU"
                            );
                        }
                        let detected_vendor = GpuVendor::detect(
                            config.gpu_vendor_id,
                            &config.gpu_adapter_name,
                            &encoder.mft_name,
                        );
                        info!(
                            codec = codec.name(),
                            mft = %encoder.mft_name,
                            gpu_vendor = detected_vendor.name(),
                            quality_vs_speed = encoder.active_quality_vs_speed,
                            latency_mode = ?config.latency_mode,
                            is_async = encoder.is_async,
                            mft_provides_samples = encoder.mft_provides_samples,
                            "Direct Hardware MFT ready"
                        );
                        return Ok(encoder);
                    }
                    Err(err) => {
                        warn!(
                            codec = codec.name(),
                            mft = %mft_name,
                            error = %err,
                            "Failed to initialize hardware MFT; trying next candidate"
                        );
                        last_error = Some(err);
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!("No working hardware video encoder (AV1, HEVC, H.264) found")
        }))
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn mft_name(&self) -> &str {
        &self.mft_name
    }

    pub fn is_async(&self) -> bool {
        self.is_async
    }

    pub fn has_pending_input_slot(&self) -> bool {
        !self.is_async || self.pending_input_requests > 0
    }

    /// Returns `true` when the hardware MFT either still has frames in flight awaiting output
    /// packets or has not yet signaled the next `METransformNeedInput` slot.
    pub fn has_in_flight_work(&self) -> bool {
        self.frames_submitted > self.packets_produced || !self.has_pending_input_slot()
    }

    pub fn packets_produced(&self) -> u64 {
        self.packets_produced
    }

    pub fn current_quality_vs_speed(&self) -> u32 {
        self.active_quality_vs_speed
    }

    pub fn latency_mode(&self) -> EncoderLatencyMode {
        self.config.latency_mode
    }

    pub fn has_sequence_header_changed(&self) -> bool {
        self.seq_header_changed_on_reinit
    }

    /// Returns `true` once if the most recent MFT re-initialization produced different
    /// `MF_MT_MPEG_SEQUENCE_HEADER` extradata bytes after its first IDR packet.
    pub fn take_sequence_header_changed(&mut self) -> bool {
        std::mem::replace(&mut self.seq_header_changed_on_reinit, false)
    }

    /// Non-disruptive live step-down of `CODECAPI_AVEncCommonQualityVsSpeed` on the active MFT
    /// without restarting the stream or touching `AVLowLatencyMode` / `DefaultBPictureCount`.
    pub fn try_set_quality_vs_speed_live(&mut self, new_qvs: u32) -> bool {
        let vendor = GpuVendor::detect(
            self.config.gpu_vendor_id,
            &self.config.gpu_adapter_name,
            &self.mft_name,
        );
        let max_allowed = if vendor == GpuVendor::Amd { 70 } else { 75 };
        let clamped = new_qvs.clamp(QUALITY_VS_SPEED_FLOOR, max_allowed);
        let Some(ref mft) = self.mft else {
            return false;
        };
        let Ok(codec_api) = mft.cast::<ICodecAPI>() else {
            return false;
        };
        let variant = VARIANT::from(clamped);
        if unsafe { codec_api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &variant) }.is_ok() {
            self.active_quality_vs_speed = clamped;
            self.config.quality_vs_speed_override = Some(clamped);
            true
        } else {
            false
        }
    }

    /// Re-initializes the hardware MFT in-place on the encoder thread with a reduced
    /// `QualityVsSpeed` (`AVLowLatencyMode = false` and `DefaultBPictureCount = 0` stay intact).
    /// Flushes any already-encoded packets within a 40 ms cap before shutting down the old MFT
    /// and re-enumerates a fresh `IMFActivate` so drivers never fail on repeated `ActivateObject`.
    pub fn reinit_with_quality_vs_speed(
        &mut self,
        dxgi_manager: &IMFDXGIDeviceManager,
        new_qvs: u32,
    ) -> Result<Vec<EncodedPacket>> {
        let vendor = GpuVendor::detect(
            self.config.gpu_vendor_id,
            &self.config.gpu_adapter_name,
            &self.mft_name,
        );
        let max_allowed = if vendor == GpuVendor::Amd { 70 } else { 75 };
        let clamped = new_qvs.clamp(QUALITY_VS_SPEED_FLOOR, max_allowed);

        let flushed = self
            .drain_with_timeout(Duration::from_millis(40))
            .unwrap_or_default();
        let prev_seq_hdr = extract_sequence_header_blob(&self.output_media_type);
        let prev_frames = self.frames_submitted;
        let prev_packets = self.packets_produced;
        let prev_ver = self.output_type_version;

        // Cleanly detach and shut down the old MFT instance before re-activating.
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

        let mut updated_cfg = self.config.clone();
        updated_cfg.quality_vs_speed_override = Some(clamped);

        // Prefer a freshly enumerated IMFActivate for the exact same codec & MFT name because
        // Media Foundation activators are single-use after `ShutdownObject()` on several drivers.
        let candidates = enumerate_hardware_activates(Some(self.codec.mf_subtype()))?;
        let mut chosen_activate: Option<(String, IMFActivate)> = None;
        let mut other_activates: Vec<(String, IMFActivate)> = Vec::new();
        for (name, act) in candidates {
            if chosen_activate.is_none() && name == self.mft_name {
                chosen_activate = Some((name, act));
            } else {
                other_activates.push((name, act));
            }
        }
        if chosen_activate.is_none() && !other_activates.is_empty() {
            chosen_activate = Some(other_activates.remove(0));
        }

        let mut rebuilt = if let Some((name, act)) = chosen_activate {
            match Self::try_init_mft(act, name, dxgi_manager, &updated_cfg, self.codec) {
                Ok(enc) => enc,
                Err(_) => Self::new(dxgi_manager, &updated_cfg)?,
            }
        } else {
            Self::new(dxgi_manager, &updated_cfg)?
        };

        rebuilt.frames_submitted = prev_frames;
        rebuilt.packets_produced = prev_packets;
        // Keep `output_type_version == prev_ver` until the new MFT encodes its first IDR frame
        // and `refresh_output_media_type()` populates the real `av1C` / SPS+PPS extradata!
        // That prevents overwriting `SharedVideoMediaType` with an empty pre-frame-0 sequence
        // header if the user clicks "Save Replay" during the ~30-60 ms reinit window.
        rebuilt.output_type_version = prev_ver;
        if !prev_seq_hdr.is_empty() {
            let cur_hdr = extract_sequence_header_blob(&rebuilt.output_media_type);
            if !cur_hdr.is_empty() {
                rebuilt.seq_header_changed_on_reinit = cur_hdr != prev_seq_hdr;
                if rebuilt.seq_header_changed_on_reinit {
                    rebuilt.output_type_version = prev_ver.wrapping_add(1);
                }
            } else {
                rebuilt.pre_reinit_seq_header = Some(prev_seq_hdr);
            }
        }

        *self = rebuilt;
        Ok(flushed)
    }

    /// Monotonically incremented whenever `output_media_type` is refreshed (e.g. after the first
    /// encoded frame populates `av1C` / SPS+PPS sequence header extradata).
    pub fn output_type_version(&self) -> u64 {
        self.output_type_version
    }

    /// Returns a cloned, thread-safe snapshot of the encoder's current output `IMFMediaType`
    /// (including sequence header / `av1C` / SPS+PPS extradata) for the passthrough MP4 muxer.
    pub fn clone_output_media_type(&self) -> Result<SendMediaType> {
        SendMediaType::from_media_type(&self.output_media_type)
    }

    /// Non-blocking drain of all currently queued Async MFT events (`METransformNeedInput` and
    /// `METransformHaveOutput`). Safe to call while waiting for the next captured frame so output
    /// packets are emitted immediately and input slots are already ready when the next frame arrives.
    pub fn poll_events(&mut self) -> Result<(Vec<EncodedPacket>, f64)> {
        let mut packets = Vec::new();
        let output_ms = self.poll_events_into(&mut packets)?;
        Ok((packets, output_ms))
    }

    /// Allocation-reusing variant of [`Self::poll_events`] that appends ready packets into `packets`.
    pub fn poll_events_into(&mut self, packets: &mut Vec<EncodedPacket>) -> Result<f64> {
        packets.clear();
        if !self.is_async || self.device_lost || self.mft.is_none() {
            return Ok(0.0);
        }
        let mut output_ms = 0.0;
        if let Err(err) = self.poll_async_events_nonblocking(packets, &mut output_ms) {
            self.check_and_handle_device_loss(&err);
            return Err(err);
        }
        Ok(output_ms)
    }

    /// Submits a VRAM-resident NV12 `ID3D11Texture2D` to the hardware MFT via
    /// `MFCreateDXGISurfaceBuffer` and returns all compressed packets currently ready.
    pub fn encode_frame(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        pts_hns: i64,
        duration_hns: i64,
    ) -> Result<Vec<EncodedPacket>> {
        self.encode_frame_timed(nv12_texture, pts_hns, duration_hns)
            .map(|(packets, _)| packets)
    }

    /// Submits a VRAM-resident NV12 `ID3D11Texture2D` and returns ready compressed packets along
    /// with separate timings for `wait_event_ms`, `process_input_ms`, and `process_output_ms`.
    pub fn encode_frame_timed(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        pts_hns: i64,
        duration_hns: i64,
    ) -> Result<(Vec<EncodedPacket>, EncodeFrameTimings)> {
        let mut packets = Vec::new();
        let timings =
            self.encode_frame_timed_into(nv12_texture, pts_hns, duration_hns, &mut packets)?;
        Ok((packets, timings))
    }

    /// Allocation-reusing variant of [`Self::encode_frame_timed`] that writes encoded packets into
    /// a caller-owned reusable `Vec<EncodedPacket>`.
    pub fn encode_frame_timed_into(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        pts_hns: i64,
        duration_hns: i64,
        packets: &mut Vec<EncodedPacket>,
    ) -> Result<EncodeFrameTimings> {
        packets.clear();
        if self.device_lost || self.mft.is_none() {
            bail!("Hardware MFT is unavailable after GPU device removal/reset");
        }

        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { nv12_texture.GetDesc(&mut tex_desc) };
        if tex_desc.Width < 2 || tex_desc.Height < 2 {
            bail!(
                "Skipping invalid NV12 surface ({}x{}) before MFT ProcessInput",
                tex_desc.Width,
                tex_desc.Height
            );
        }

        let mut timings = EncodeFrameTimings::default();

        // 1. Drain any pending MFT events before feeding the next surface.
        if self.is_async {
            if let Err(err) =
                self.poll_async_events_nonblocking(packets, &mut timings.process_output_ms)
            {
                self.check_and_handle_device_loss(&err);
                return Err(err);
            }

            // Wait until the Async MFT signals METransformNeedInput (processing any output events
            // that arrive in the meantime).
            while self.pending_input_requests == 0 {
                if let Err(err) = self.wait_next_async_event(
                    packets,
                    &mut timings.wait_event_ms,
                    &mut timings.process_output_ms,
                ) {
                    self.check_and_handle_device_loss(&err);
                    return Err(err);
                }
            }
        }

        // 2. Wrap the GPU NV12 texture in a zero-copy DXGI surface buffer and IMFSample, then feed ProcessInput.
        let t_in = Instant::now();
        let sample = unsafe {
            let buffer =
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_texture, 0, false)
                    .context("MFCreateDXGISurfaceBuffer failed")?;
            let buffer_2d: IMF2DBuffer = buffer
                .cast()
                .context("Failed to query IMF2DBuffer from DXGI surface buffer")?;
            let contiguous_len = buffer_2d
                .GetContiguousLength()
                .context("IMF2DBuffer::GetContiguousLength failed")?;
            buffer
                .SetCurrentLength(contiguous_len)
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
            sample
        };

        // 3. Feed input sample to the hardware MFT (logging explicit HRESULT on any failure).
        let mft = self.mft.as_ref().context("MFT already shut down")?;
        if let Err(err) = unsafe { mft.ProcessInput(self.input_stream_id, &sample, 0) } {
            let hr = err.code().0 as u32;
            let wrapped = Err(err).with_context(|| {
                format!(
                    "IMFTransform::ProcessInput failed (codec={}, mft={}, {}x{}@{}fps, HRESULT=0x{hr:08x})",
                    self.codec.name(),
                    self.mft_name,
                    self.config.width,
                    self.config.height,
                    self.config.fps,
                )
            });
            if let Err(ref e) = wrapped {
                self.check_and_handle_device_loss(e);
            }
            return wrapped;
        }
        timings.process_input_ms = t_in.elapsed().as_secs_f64() * 1000.0;
        self.frames_submitted += 1;
        if self.is_async {
            self.pending_input_requests = self.pending_input_requests.saturating_sub(1);
        }

        // 4. Collect any output packets ready right away (non-blocking).
        let pull_res = if self.is_async {
            self.poll_async_events_nonblocking(packets, &mut timings.process_output_ms)
        } else {
            let t_out = Instant::now();
            let r = self.pull_sync_outputs(packets);
            timings.process_output_ms += t_out.elapsed().as_secs_f64() * 1000.0;
            r
        };
        if let Err(err) = pull_res {
            self.check_and_handle_device_loss(&err);
            return Err(err);
        }

        Ok(timings)
    }

    /// Returns `true` if the encoder detached its MFT due to a DXGI device-removed/reset error.
    pub fn is_device_lost(&self) -> bool {
        self.device_lost
    }

    fn check_and_handle_device_loss(&mut self, err: &anyhow::Error) {
        let is_lost = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<windows::core::Error>())
            .is_some_and(|we| is_dxgi_device_lost_hr(we.code()));
        if is_lost && !self.device_lost {
            self.device_lost = true;
            self.drained = true;
            let hr = extract_hresult(err);
            error!(
                codec = self.codec.name(),
                mft = %self.mft_name,
                hresult = format_args!("0x{hr:08X}"),
                error = %err,
                "GPU device removed/reset detected in hardware MFT — detaching stale COM interfaces cleanly to prevent driver crash"
            );
            self.event_gen.take();
            self.mft.take();
        }
    }

    /// Signals end-of-stream and drains all remaining buffered packets from the hardware MFT.
    pub fn drain(&mut self) -> Result<Vec<EncodedPacket>> {
        self.drain_with_timeout(Duration::from_millis(400))
    }

    fn drain_with_timeout(&mut self, timeout: Duration) -> Result<Vec<EncodedPacket>> {
        if self.drained {
            return Ok(Vec::new());
        }
        self.drained = true;

        let mut packets = Vec::new();
        let Some(mft) = self.mft.as_ref() else {
            return Ok(packets);
        };

        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }

        if self.is_async {
            // Poll non-blocking until METransformDrainComplete with a hard wall-clock
            // deadline so a stalled hardware MFT (e.g. AMDav1Encoder) can never hang shutdown.
            let deadline = Instant::now() + timeout;
            let mut drain_complete = false;
            for _ in 0..256 {
                if Instant::now() >= deadline {
                    break;
                }
                let Some(event_gen) = self.event_gen.as_ref() else {
                    break;
                };
                match unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(ev) => {
                        let ev_type = unsafe { ev.GetType()? };
                        if ev_type == METransformHaveOutput.0 as u32 {
                            self.pull_one_output(&mut packets)?;
                        } else if ev_type == METransformDrainComplete.0 as u32 {
                            debug!("Received METransformDrainComplete");
                            drain_complete = true;
                            break;
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            if !drain_complete {
                warn!(
                    codec = self.codec.name(),
                    timeout_ms = timeout.as_millis() as u64,
                    drained_packets = packets.len(),
                    "Hardware MFT drain reached timeout; proceeding with clean shutdown"
                );
            }
        } else {
            let _ = self.pull_sync_outputs(&mut packets);
        }

        info!(
            codec = self.codec.name(),
            frames_submitted = self.frames_submitted,
            packets_produced = self.packets_produced,
            drained_packets = packets.len(),
            "Hardware MFT drained cleanly"
        );
        Ok(packets)
    }

    fn try_init_mft(
        activate: IMFActivate,
        mft_name: String,
        dxgi_manager: &IMFDXGIDeviceManager,
        config: &EncoderConfig,
        codec: VideoCodec,
    ) -> Result<Self> {
        let mft: IMFTransform = unsafe {
            activate
                .ActivateObject()
                .context("IMFActivate::ActivateObject failed")?
        };

        // Wrap initialization in a closure so we call activate.ShutdownObject() on any failure.
        let init_result = (|| -> Result<Self> {
            // 1. Unlock Async MFT if required.
            let mft_attrs = unsafe {
                mft.GetAttributes()
                    .context("IMFTransform::GetAttributes failed")?
            };
            let is_async = unsafe { mft_attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) } != 0;
            if is_async {
                unsafe {
                    mft_attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .context("Failed to set MF_TRANSFORM_ASYNC_UNLOCK")?;
                }
                debug!(mft = %mft_name, "Unlocked Async MFT (MF_TRANSFORM_ASYNC_UNLOCK = 1)");
            }

            // 2. Bind IMFDXGIDeviceManager for zero-copy D3D11 NV12 surfaces.
            unsafe {
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_manager.as_raw() as usize)
                    .context("MFT_MESSAGE_SET_D3D_MANAGER failed")?;
            }

            // 3. Query stream IDs (E_NOTIMPL means fixed IDs 0 / 0 per MF spec).
            let mut in_ids = [0u32; 1];
            let mut out_ids = [0u32; 1];
            let (input_stream_id, output_stream_id) =
                match unsafe { mft.GetStreamIDs(&mut in_ids, &mut out_ids) } {
                    Ok(()) => (in_ids[0], out_ids[0]),
                    Err(e) if e.code() == E_NOTIMPL => (0, 0),
                    Err(e) => return Err(e).context("IMFTransform::GetStreamIDs failed"),
                };

            // 4. Configure ICodecAPI before setting media types (preferred by AMD AMF / Intel QSV).
            let resolved_qvs = config.resolved_quality_vs_speed(&mft_name);
            Self::configure_codec_api(&mft, config, codec, resolved_qvs, "pre-type");

            // 5. Set compressed OUTPUT media type first (required order for video encoder MFTs).
            // If an older GPU driver (e.g. GTX 1650/1660, RX 580/5700) rejects strict profile or
            // full color range metadata, retry with a minimal relaxed output media type before
            // letting the outer loop fall back to HEVC / H.264.
            let output_type = build_output_media_type(config, codec, false)?;
            if let Err(first_err) = unsafe { mft.SetOutputType(output_stream_id, &output_type, 0) } {
                let relaxed = build_output_media_type(config, codec, true)?;
                if let Err(second_err) = unsafe { mft.SetOutputType(output_stream_id, &relaxed, 0) }
                {
                    return Err(second_err).with_context(|| {
                        format!(
                            "IMFTransform::SetOutputType failed (strict: {first_err}; relaxed also rejected)"
                        )
                    });
                }
                warn!(
                    codec = codec.name(),
                    mft = %mft_name,
                    strict_error = %first_err,
                    "Hardware MFT rejected strict output type; initialized with relaxed output profile/color metadata"
                );
            }

            // 6. Set uncompressed NV12 INPUT media type (with relaxed fallback for older drivers).
            let input_type = build_input_media_type(config, false)?;
            if let Err(first_err) = unsafe { mft.SetInputType(input_stream_id, &input_type, 0) } {
                let relaxed_in = build_input_media_type(config, true)?;
                if let Err(second_err) =
                    unsafe { mft.SetInputType(input_stream_id, &relaxed_in, 0) }
                {
                    return Err(second_err).with_context(|| {
                        format!(
                            "IMFTransform::SetInputType failed (strict: {first_err}; relaxed also rejected)"
                        )
                    });
                }
                warn!(
                    codec = codec.name(),
                    mft = %mft_name,
                    strict_error = %first_err,
                    "Hardware MFT rejected strict NV12 input type; initialized with relaxed NV12 input type"
                );
            }

            // Re-apply ICodecAPI after media types in case the MFT only accepts certain properties
            // once resolution/framerate are established.
            Self::configure_codec_api(&mft, config, codec, resolved_qvs, "post-type");

            // 7. Query output stream allocation flags.
            let out_info = unsafe {
                mft.GetOutputStreamInfo(output_stream_id)
                    .context("IMFTransform::GetOutputStreamInfo failed")?
            };
            let provides_flags = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let mft_provides_samples = (out_info.dwFlags & provides_flags) != 0;

            // 8. Query IMFMediaEventGenerator for Async MFT event handling.
            let event_gen = if is_async {
                Some(
                    mft.cast::<IMFMediaEventGenerator>()
                        .context("Async MFT does not implement IMFMediaEventGenerator")?,
                )
            } else {
                None
            };

            // 9. Start streaming.
            unsafe {
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                    .context("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING failed")?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                    .context("MFT_MESSAGE_NOTIFY_START_OF_STREAM failed")?;
            }

            // Capture current output media type (will also be refreshed after first output packet
            // when the MFT populates sequence header / av1C extradata).
            let current_output_type = Self::snapshot_current_output_type(&mft, output_stream_id, config)?;

            Ok(Self {
                mft: Some(mft),
                event_gen,
                activate: activate.clone(),
                codec,
                mft_name,
                config: config.clone(),
                active_quality_vs_speed: resolved_qvs,
                input_stream_id,
                output_stream_id,
                is_async,
                mft_provides_samples,
                output_buffer_size: out_info.cbSize.max(256 * 1024),
                pending_input_requests: 0,
                output_media_type: current_output_type,
                output_type_version: 0,
                output_type_refreshed_after_first_frame: false,
                pre_reinit_seq_header: None,
                seq_header_changed_on_reinit: false,
                frames_submitted: 0,
                packets_produced: 0,
                drained: false,
                device_lost: false,
            })
        })();

        if init_result.is_err() {
            unsafe {
                let _ = activate.ShutdownObject();
            }
        }
        init_result
    }

    fn poll_async_events_nonblocking(
        &mut self,
        packets: &mut Vec<EncodedPacket>,
        output_ms: &mut f64,
    ) -> Result<()> {
        loop {
            let Some(event_gen) = self.event_gen.as_ref() else {
                return Ok(());
            };
            match unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let ev_type =
                        unsafe { event.GetType().context("IMFMediaEvent::GetType failed")? };
                    self.handle_event_type(ev_type, packets, output_ms)?;
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => return Err(e).context("IMFMediaEventGenerator::GetEvent(NO_WAIT) failed"),
            }
        }
        Ok(())
    }

    fn wait_next_async_event(
        &mut self,
        packets: &mut Vec<EncodedPacket>,
        wait_ms: &mut f64,
        output_ms: &mut f64,
    ) -> Result<()> {
        let event_gen = self
            .event_gen
            .as_ref()
            .context("Missing IMFMediaEventGenerator")?;
        let t_wait = Instant::now();
        let event = unsafe {
            event_gen
                .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                .context("IMFMediaEventGenerator::GetEvent(blocking) failed")?
        };
        *wait_ms += t_wait.elapsed().as_secs_f64() * 1000.0;
        let ev_type = unsafe { event.GetType().context("IMFMediaEvent::GetType failed")? };
        self.handle_event_type(ev_type, packets, output_ms)
    }

    fn handle_event_type(
        &mut self,
        ev_type: u32,
        packets: &mut Vec<EncodedPacket>,
        output_ms: &mut f64,
    ) -> Result<()> {
        if ev_type == METransformNeedInput.0 as u32 {
            self.pending_input_requests += 1;
        } else if ev_type == METransformHaveOutput.0 as u32 {
            let t_out = Instant::now();
            self.pull_one_output(packets)?;
            *output_ms += t_out.elapsed().as_secs_f64() * 1000.0;
        } else if ev_type == METransformDrainComplete.0 as u32 {
            debug!("Async MFT signaled METransformDrainComplete");
        } else {
            debug!(ev_type, "Ignored auxiliary MFT event");
        }
        Ok(())
    }

    fn pull_sync_outputs(&mut self, packets: &mut Vec<EncodedPacket>) -> Result<()> {
        while self.pull_one_output(packets)? {}
        Ok(())
    }

    /// Calls `IMFTransform::ProcessOutput` once and extracts an `EncodedPacket` if produced.
    /// Returns `Ok(true)` if an output sample was extracted, `Ok(false)` if MFT needs more input.
    fn pull_one_output(&mut self, packets: &mut Vec<EncodedPacket>) -> Result<bool> {
        let preallocated_sample = if self.mft_provides_samples {
            None
        } else {
            unsafe {
                let sample = MFCreateSample().context("MFCreateSample failed")?;
                let buffer = MFCreateMemoryBuffer(self.output_buffer_size)
                    .context("MFCreateMemoryBuffer failed")?;
                sample.AddBuffer(&buffer)?;
                Some(sample)
            }
        };

        let mut output_buffer = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output_stream_id,
            pSample: ManuallyDrop::new(preallocated_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status: u32 = 0;

        let mft = self.mft.as_ref().context("MFT already shut down")?;
        let process_res =
            unsafe { mft.ProcessOutput(0, std::slice::from_mut(&mut output_buffer), &mut status) };

        // Always take ownership of ManuallyDrop COM pointers so they are never leaked.
        let sample_opt = unsafe { ManuallyDrop::take(&mut output_buffer.pSample) };
        let _events_opt = unsafe { ManuallyDrop::take(&mut output_buffer.pEvents) };

        match process_res {
            Ok(()) => {
                if (output_buffer.dwStatus & MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE.0 as u32) != 0 {
                    debug!("MFT reported MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE; refreshing output type");
                    self.refresh_output_media_type()?;
                }

                if let Some(sample) = sample_opt {
                    if !self.output_type_refreshed_after_first_frame {
                        self.refresh_output_media_type()?;
                        self.output_type_refreshed_after_first_frame = true;
                    }

                    let packet = self.extract_packet(&sample)?;
                    if !packet.data.is_empty() {
                        self.packets_produced += 1;
                        packets.push(packet);
                    }
                    return Ok(true);
                }
                Ok(false)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                debug!("MFT reported MF_E_TRANSFORM_STREAM_CHANGE; negotiating updated output type");
                let mft = self.mft.as_ref().context("MFT already shut down")?;
                let new_type = unsafe {
                    mft.GetOutputAvailableType(self.output_stream_id, 0)
                        .context("GetOutputAvailableType after stream change failed")?
                };
                unsafe {
                    mft.SetOutputType(self.output_stream_id, &new_type, 0)
                        .context("SetOutputType after stream change failed")?;
                }
                self.refresh_output_media_type()?;
                Ok(false)
            }
            Err(e) => {
                let hr = e.code().0 as u32;
                Err(e).with_context(|| {
                    format!(
                        "IMFTransform::ProcessOutput failed (codec={}, mft={}, {}x{}@{}fps, HRESULT=0x{hr:08x})",
                        self.codec.name(),
                        self.mft_name,
                        self.config.width,
                        self.config.height,
                        self.config.fps,
                    )
                })
            }
        }
    }

    fn refresh_output_media_type(&mut self) -> Result<()> {
        let mft = self.mft.as_ref().context("MFT already shut down")?;
        self.output_media_type =
            Self::snapshot_current_output_type(mft, self.output_stream_id, &self.config)?;
        self.output_type_version = self.output_type_version.wrapping_add(1);

        let seq_hdr = extract_sequence_header_blob(&self.output_media_type);
        if !seq_hdr.is_empty() {
            if let Some(prev_hdr) = self.pre_reinit_seq_header.take() {
                if seq_hdr != prev_hdr {
                    self.seq_header_changed_on_reinit = true;
                }
            }
        }
        info!(
            codec = self.codec.name(),
            sequence_header_bytes = seq_hdr.len(),
            "Captured finalized MFT output IMFMediaType"
        );
        Ok(())
    }

    fn snapshot_current_output_type(
        mft: &IMFTransform,
        output_stream_id: u32,
        config: &EncoderConfig,
    ) -> Result<IMFMediaType> {
        let current = unsafe {
            mft.GetOutputCurrentType(output_stream_id)
                .context("IMFTransform::GetOutputCurrentType failed")?
        };
        let cloned = unsafe { MFCreateMediaType().context("MFCreateMediaType failed")? };
        unsafe {
            current
                .CopyAllItems(&cloned)
                .context("IMFMediaType::CopyAllItems failed")?;

            // Explicitly enforce BT.709 colorimetry and requested nominal range (Full 0-255 vs
            // Limited 16-235) for the MP4 muxer so players preserve crisp text contrast even when
            // a hardware MFT omits or resets `MF_MT_VIDEO_NOMINAL_RANGE` after initialization.
            let _ = cloned.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = cloned.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = cloned.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            let _ = cloned.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, config.mf_nominal_range());
            if cloned.GetUINT64(&MF_MT_FRAME_RATE).is_err() {
                let _ = cloned.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps, 1));
            }
            if cloned.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO).is_err() {
                let _ = cloned.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));
            }
        }
        Ok(cloned)
    }

    fn extract_packet(&self, sample: &IMFSample) -> Result<EncodedPacket> {
        let default_duration = 10_000_000i64 / self.config.fps.max(1) as i64;
        let pts_100ns = unsafe { sample.GetSampleTime().unwrap_or(0) };
        let duration_100ns = unsafe { sample.GetSampleDuration().unwrap_or(default_duration) };
        let is_keyframe =
            unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) } != 0;

        let buffer = unsafe {
            sample
                .ConvertToContiguousBuffer()
                .context("IMFSample::ConvertToContiguousBuffer failed")?
        };

        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut current_len: u32 = 0;
        unsafe {
            buffer
                .Lock(&mut ptr, None, Some(&mut current_len))
                .context("IMFMediaBuffer::Lock failed")?;
        }

        let data = if !ptr.is_null() && current_len > 0 {
            unsafe { std::slice::from_raw_parts(ptr, current_len as usize).to_vec() }
        } else {
            Vec::new()
        };

        unsafe {
            let _ = buffer.Unlock();
        }

        Ok(EncodedPacket {
            data,
            pts_100ns,
            duration_100ns,
            is_keyframe,
        })
    }

    fn configure_codec_api(
        mft: &IMFTransform,
        config: &EncoderConfig,
        codec: VideoCodec,
        quality_vs_speed: u32,
        stage: &str,
    ) {
        let Ok(codec_api) = mft.cast::<ICodecAPI>() else {
            if stage == "post-type" {
                warn!("Hardware MFT does not expose ICodecAPI");
            }
            return;
        };

        let resolved_rc = config.resolved_rate_control(codec);

        match resolved_rc {
            ResolvedRateControl::PeakConstrainedVbr {
                mean_bps,
                peak_bps,
                vbv_bytes,
            } => {
                let mut active_mode = "PeakConstrainedVBR";
                let vbr_peak =
                    VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
                if unsafe { codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &vbr_peak) }
                    .is_err()
                {
                    let vbr_unconstrained =
                        VARIANT::from(eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32);
                    if unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &vbr_unconstrained)
                    }
                    .is_ok()
                    {
                        active_mode = "UnconstrainedVBR";
                    } else {
                        active_mode = "CBR(Fallback)";
                        set_codec_u32(
                            &codec_api,
                            &CODECAPI_AVEncCommonRateControlMode,
                            eAVEncCommonRateControlMode_CBR.0 as u32,
                            "RateControlMode=CBR(Fallback)",
                            stage,
                        );
                    }
                }
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonMeanBitRate,
                    mean_bps,
                    "MeanBitRate",
                    stage,
                );
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonMaxBitRate,
                    peak_bps,
                    "MaxBitRate",
                    stage,
                );
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonBufferSize,
                    vbv_bytes,
                    "BufferSize(2sVBV)",
                    stage,
                );
                if stage == "post-type" {
                    info!(
                        codec = codec.short_name(),
                        requested_mode = ?config.rate_control,
                        active_mode,
                        qp = config.quality_qp,
                        mean_mbps = format_args!("{:.1}", mean_bps as f64 / 1_000_000.0),
                        peak_mbps = format_args!("{:.1}", peak_bps as f64 / 1_000_000.0),
                        vbv_bytes,
                        gop = config.gop_size,
                        "Rate control active: PeakConstrainedVBR"
                    );
                }
            }
            ResolvedRateControl::Cbr {
                mean_bps,
                peak_bps,
                vbv_bytes,
            } => {
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_CBR.0 as u32,
                    "RateControlMode=CBR",
                    stage,
                );
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonMeanBitRate,
                    mean_bps,
                    "MeanBitRate",
                    stage,
                );
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonMaxBitRate,
                    peak_bps,
                    "MaxBitRate(1.1x)",
                    stage,
                );
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonBufferSize,
                    vbv_bytes,
                    "BufferSize(2sVBV)",
                    stage,
                );
                if stage == "post-type" {
                    info!(
                        codec = codec.short_name(),
                        mean_mbps = format_args!("{:.1}", mean_bps as f64 / 1_000_000.0),
                        peak_mbps = format_args!("{:.1}", peak_bps as f64 / 1_000_000.0),
                        vbv_bytes,
                        gop = config.gop_size,
                        "Rate control active: CBR"
                    );
                }
            }
            ResolvedRateControl::PureCqp {
                qp_u64,
                fallback_mf_quality,
                safety_peak_bps,
                hint_avg_bps,
            } => {
                let rc_quality = VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32);
                let quality_ok = unsafe {
                    codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc_quality)
                }
                .is_ok();

                if quality_ok {
                    // Prefer explicit `CODECAPI_AVEncVideoEncodeQP` (VT_UI8) without setting an
                    // overriding `CODECAPI_AVEncCommonQuality`; only fall back to conservative
                    // `AVEncCommonQuality` if the driver rejects `AVEncVideoEncodeQP`.
                    let qp_var = VARIANT::from(qp_u64);
                    let qp_ok =
                        unsafe { codec_api.SetValue(&CODECAPI_AVEncVideoEncodeQP, &qp_var) }
                            .is_ok();
                    if !qp_ok {
                        set_codec_u32(
                            &codec_api,
                            &CODECAPI_AVEncCommonQuality,
                            fallback_mf_quality,
                            "CommonQuality(CQPFallback)",
                            stage,
                        );
                    }
                    set_codec_u32_quiet_einval(
                        &codec_api,
                        &CODECAPI_AVEncCommonMaxBitRate,
                        safety_peak_bps,
                        "MaxBitRate(SafetyCap)",
                        stage,
                    );
                    if stage == "post-type" {
                        info!(
                            codec = codec.short_name(),
                            qp = config.quality_qp,
                            encode_qp_applied = qp_ok,
                            fallback_mf_quality = if qp_ok { 0 } else { fallback_mf_quality },
                            safety_peak_mbps =
                                format_args!("{:.1}", safety_peak_bps as f64 / 1_000_000.0),
                            gop = config.gop_size,
                            "Rate control active: Pure CQP (Quality)"
                        );
                    }
                } else {
                    let vbr_peak_bps =
                        ((hint_avg_bps as u64).saturating_mul(3) / 2).min(60_000_000) as u32;
                    let vbv_bytes = compute_vbv_buffer_bytes(hint_avg_bps);
                    let vbr_rc =
                        VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
                    if unsafe { codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &vbr_rc) }
                        .is_err()
                    {
                        set_codec_u32(
                            &codec_api,
                            &CODECAPI_AVEncCommonRateControlMode,
                            eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32,
                            "RateControlMode=UnconstrainedVBR(Fallback)",
                            stage,
                        );
                    }
                    set_codec_u32(
                        &codec_api,
                        &CODECAPI_AVEncCommonMeanBitRate,
                        hint_avg_bps,
                        "MeanBitRate(VBRFallback)",
                        stage,
                    );
                    set_codec_u32(
                        &codec_api,
                        &CODECAPI_AVEncCommonMaxBitRate,
                        vbr_peak_bps,
                        "MaxBitRate(VBRFallback)",
                        stage,
                    );
                    set_codec_u32(
                        &codec_api,
                        &CODECAPI_AVEncCommonBufferSize,
                        vbv_bytes,
                        "BufferSize(2sVBV)",
                        stage,
                    );
                    if stage == "post-type" {
                        info!(
                            codec = codec.short_name(),
                            qp = config.quality_qp,
                            mean_mbps = format_args!("{:.1}", hint_avg_bps as f64 / 1_000_000.0),
                            peak_mbps = format_args!("{:.1}", vbr_peak_bps as f64 / 1_000_000.0),
                            vbv_bytes,
                            gop = config.gop_size,
                            "Driver does not support Quality mode; using PeakConstrainedVBR fallback"
                        );
                    }
                }
            }
        }

        set_codec_u32(
            &codec_api,
            &CODECAPI_AVEncMPVGOPSize,
            config.gop_size,
            "GOPSize",
            stage,
        );
        // Keep B-frames = 0 so passthrough MP4 muxing preserves monotonic PTS == DTS without
        // reorder delay. On NVIDIA NVENC MFT (especially LowLatency / post-type), setting
        // DefaultBPictureCount=0 often returns E_INVALIDARG (0x80070057) because 0 B-frames is
        // already enforced; log E_INVALIDARG at DEBUG to avoid noisy false warnings.
        set_codec_u32_quiet_einval(
            &codec_api,
            &CODECAPI_AVEncMPVDefaultBPictureCount,
            0,
            "DefaultBPictureCount=0",
            stage,
        );

        let is_low_latency = config.latency_mode == EncoderLatencyMode::LowLatency;
        set_codec_bool(
            &codec_api,
            &CODECAPI_AVLowLatencyMode,
            is_low_latency,
            "LowLatencyMode",
            stage,
        );
        // Per-vendor adaptive ceiling (`70` on AMD/Intel, `75` on NVIDIA, `65` on Other in Quality
        // mode; `50` in LowLatency). Never exceeds `70` on AMDav1Encoder where >= 74 activates an
        // offline 16-frame Pre-Analysis queue.
        set_codec_u32(
            &codec_api,
            &CODECAPI_AVEncCommonQualityVsSpeed,
            quality_vs_speed,
            "QualityVsSpeed",
            stage,
        );
    }
}

impl Drop for HardwareEncoder {
    fn drop(&mut self) {
        if !self.drained {
            let _ = self.drain();
        }
        // Explicitly notify end of streaming and detach IMFDXGIDeviceManager (0) BEFORE releasing
        // the MFT and shutting down the activator so AMD AMF / NVIDIA NVENC / Intel QSV release
        // internal D3D11 VRAM surfaces deterministically across repeated engine restarts.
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

fn build_output_media_type(
    config: &EncoderConfig,
    codec: VideoCodec,
    relaxed: bool,
) -> Result<IMFMediaType> {
    let media_type = unsafe { MFCreateMediaType().context("MFCreateMediaType failed")? };
    unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &codec.mf_subtype())?;
        media_type.SetUINT32(&MF_MT_AVG_BITRATE, config.effective_bitrate_for_codec(codec))?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(config.width, config.height))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps, 1))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;

        if !relaxed {
            media_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            media_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            media_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, config.mf_nominal_range())?;

            match codec {
                VideoCodec::H264 => {
                    media_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
                }
                VideoCodec::Hevc => {
                    media_type
                        .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32)?;
                }
                VideoCodec::Av1 => {}
            }
        }
    }
    Ok(media_type)
}

fn build_input_media_type(config: &EncoderConfig, relaxed: bool) -> Result<IMFMediaType> {
    let media_type = unsafe { MFCreateMediaType().context("MFCreateMediaType failed")? };
    unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(config.width, config.height))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps, 1))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        if !relaxed {
            media_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            media_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            media_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, config.mf_nominal_range())?;
        }
    }
    Ok(media_type)
}

fn enumerate_hardware_activates(output_subtype: Option<GUID>) -> Result<Vec<(String, IMFActivate)>> {
    let output_info = output_subtype.map(|guid| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: guid,
    });

    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;

    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            output_info.as_ref().map(|info| info as *const _),
            &mut activates_ptr,
            &mut count,
        )
        .context("MFTEnumEx(MFT_ENUM_FLAG_HARDWARE) failed")?;
    }

    let mut results = Vec::with_capacity(count as usize);

    if !activates_ptr.is_null() {
        let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
        for slot in slice.iter_mut() {
            if let Some(activate) = slot.take() {
                if let Ok(attrs) = activate.cast::<IMFAttributes>() {
                    let name = get_allocated_attr_string(&attrs, &MFT_FRIENDLY_NAME_Attribute)
                        .unwrap_or_else(|| "<Unknown Hardware MFT>".to_string());
                    results.push((name, activate));
                }
            }
        }
        unsafe {
            CoTaskMemFree(Some(activates_ptr as *const _));
        }
    }

    Ok(results)
}

fn get_allocated_attr_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut ptr = PWSTR::null();
    let mut len: u32 = 0;
    let res = unsafe { attrs.GetAllocatedString(key, &mut ptr, &mut len) };
    if res.is_err() || ptr.is_null() {
        return None;
    }
    let text = unsafe {
        let slice = std::slice::from_raw_parts(ptr.0, len as usize);
        String::from_utf16_lossy(slice)
    };
    unsafe {
        CoTaskMemFree(Some(ptr.0 as *const _));
    }
    Some(text)
}

fn set_codec_u32(codec_api: &ICodecAPI, key: &GUID, value: u32, label: &str, stage: &str) {
    let variant = VARIANT::from(value);
    match unsafe { codec_api.SetValue(key, &variant) } {
        Ok(()) => debug!(stage, property = label, value, "ICodecAPI property applied"),
        Err(err) => {
            if stage == "post-type" {
                warn!(
                    stage,
                    property = label,
                    value,
                    code = format_args!("0x{:08x}", err.code().0 as u32),
                    "ICodecAPI property rejected by MFT"
                );
            }
        }
    }
}

fn set_codec_u32_quiet_einval(
    codec_api: &ICodecAPI,
    key: &GUID,
    value: u32,
    label: &str,
    stage: &str,
) {
    const E_INVALIDARG_U32: u32 = 0x8007_0057;
    let variant = VARIANT::from(value);
    match unsafe { codec_api.SetValue(key, &variant) } {
        Ok(()) => debug!(stage, property = label, value, "ICodecAPI property applied"),
        Err(err) => {
            let code_u32 = err.code().0 as u32;
            if stage == "post-type" && code_u32 != E_INVALIDARG_U32 {
                warn!(
                    stage,
                    property = label,
                    value,
                    code = format_args!("0x{code_u32:08x}"),
                    "ICodecAPI property rejected by MFT"
                );
            } else {
                debug!(
                    stage,
                    property = label,
                    value,
                    code = format_args!("0x{code_u32:08x}"),
                    "ICodecAPI property skipped/unsupported by MFT"
                );
            }
        }
    }
}

fn set_codec_bool(codec_api: &ICodecAPI, key: &GUID, value: bool, label: &str, stage: &str) {
    let variant = VARIANT::from(value);
    match unsafe { codec_api.SetValue(key, &variant) } {
        Ok(()) => debug!(stage, property = label, value, "ICodecAPI property applied"),
        Err(err) => {
            if stage == "post-type" {
                warn!(
                    stage,
                    property = label,
                    value,
                    code = format_args!("0x{:08x}", err.code().0 as u32),
                    "ICodecAPI property rejected by MFT"
                );
            }
        }
    }
}

/// Extracts the underlying Win32/COM/MF/DXGI `HRESULT` hex value from an `anyhow::Error` chain
/// (returns `0` when the error does not wrap a `windows::core::Error`).
pub fn extract_hresult(err: &anyhow::Error) -> u32 {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<windows::core::Error>())
        .map(|we| we.code().0 as u32)
        .unwrap_or(0)
}

#[inline]
fn is_dxgi_device_lost_hr(code: windows::core::HRESULT) -> bool {
    const MF_E_DXGI_DEVICE_REMOVED: i32 = 0xC00D_3E86u32 as i32;
    code == DXGI_ERROR_DEVICE_REMOVED
        || code == DXGI_ERROR_DEVICE_RESET
        || code == DXGI_ERROR_DEVICE_HUNG
        || code.0 == MF_E_DXGI_DEVICE_REMOVED
}

#[inline]
fn pack_u32_pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

/// Snapshot of hardware video encoder MFTs available on this PC (queried once for UI badges).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvailableHwCodecs {
    pub av1: bool,
    pub hevc: bool,
    pub h264: bool,
}

impl Default for AvailableHwCodecs {
    fn default() -> Self {
        Self {
            av1: true,
            hevc: true,
            h264: true,
        }
    }
}

impl AvailableHwCodecs {
    pub fn supports(&self, choice: CodecChoice) -> bool {
        match choice {
            CodecChoice::Auto => self.av1 || self.hevc || self.h264,
            CodecChoice::Av1 => self.av1,
            CodecChoice::Hevc => self.hevc,
            CodecChoice::H264 => self.h264,
        }
    }
}

/// Probes Media Foundation once for hardware AV1 / HEVC / H.264 video encoders on the current GPU.
/// Safe to call from any thread (uses its own balanced COM + MFStartup/MFShutdown guard).
pub fn probe_available_hw_codecs() -> AvailableHwCodecs {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let mf_ok = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.is_ok();
    let result = if mf_ok {
        AvailableHwCodecs {
            av1: enumerate_hardware_activates(Some(VideoCodec::Av1.mf_subtype()))
                .map(|v| !v.is_empty())
                .unwrap_or(false),
            hevc: enumerate_hardware_activates(Some(VideoCodec::Hevc.mf_subtype()))
                .map(|v| !v.is_empty())
                .unwrap_or(false),
            h264: enumerate_hardware_activates(Some(VideoCodec::H264.mf_subtype()))
                .map(|v| !v.is_empty())
                .unwrap_or(false),
        }
    } else {
        AvailableHwCodecs::default()
    };
    if mf_ok {
        unsafe {
            let _ = MFShutdown();
        }
    }
    if com_ok {
        unsafe {
            CoUninitialize();
        }
    }
    result
}

/// Returns `Some((requested_name, active_name))` when the user explicitly chose a specific codec
/// (e.g. `CodecChoice::Av1`) and the engine fell back to another hardware codec (e.g. `"H.264"`).
/// Returns `None` for `CodecChoice::Auto` or when the requested codec is active.
pub fn codec_fallback_notice(
    requested: CodecChoice,
    active_codec_name: &str,
) -> Option<(&'static str, String)> {
    let active = active_codec_name.trim();
    if active.is_empty() {
        return None;
    }
    let expected = match requested {
        CodecChoice::Auto => return None,
        CodecChoice::Av1 => "AV1",
        CodecChoice::Hevc => "HEVC",
        CodecChoice::H264 => "H.264",
    };
    if active.eq_ignore_ascii_case(expected) {
        None
    } else {
        Some((expected, active.to_string()))
    }
}

fn codec_fallback_priority(choice: CodecChoice) -> [VideoCodec; 3] {
    match choice {
        CodecChoice::Auto | CodecChoice::Av1 => {
            [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
        }
        CodecChoice::Hevc => [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1],
        CodecChoice::H264 => [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
    }
}

fn extract_sequence_header_blob(mt: &IMFMediaType) -> Vec<u8> {
    let size = unsafe { mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).unwrap_or(0) };
    if size == 0 || size > 65_536 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe { mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None) }.is_ok() {
        buf
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_priority_always_falls_back_to_h264() {
        assert_eq!(
            codec_fallback_priority(CodecChoice::Auto),
            [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
        );
        assert_eq!(
            codec_fallback_priority(CodecChoice::Av1),
            [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
        );
        assert_eq!(
            codec_fallback_priority(CodecChoice::Hevc),
            [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1]
        );
        assert_eq!(
            codec_fallback_priority(CodecChoice::H264),
            [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1]
        );
    }

    #[test]
    fn codec_fallback_notice_triggers_only_for_explicit_codec_mismatch() {
        assert_eq!(codec_fallback_notice(CodecChoice::Auto, "H.264"), None);
        assert_eq!(codec_fallback_notice(CodecChoice::Av1, "AV1"), None);
        assert_eq!(codec_fallback_notice(CodecChoice::Av1, ""), None);
        assert_eq!(
            codec_fallback_notice(CodecChoice::Av1, "H.264"),
            Some(("AV1", "H.264".to_string()))
        );
        assert_eq!(
            codec_fallback_notice(CodecChoice::Av1, "HEVC"),
            Some(("AV1", "HEVC".to_string()))
        );
        assert_eq!(
            codec_fallback_notice(CodecChoice::Hevc, "H.264"),
            Some(("HEVC", "H.264".to_string()))
        );
    }

    #[test]
    fn adaptive_quality_vs_speed_respects_amd_70_ceiling_and_vendor_tiers() {
        // AMD RX 9070 XT / AMDav1Encoder MUST stay at 70 in Quality mode (never > 70).
        assert_eq!(
            select_initial_quality_vs_speed(
                0x1002,
                "AMD Radeon RX 9070 XT",
                "AMDav1Encoder",
                EncoderLatencyMode::Quality,
            ),
            70
        );
        assert_eq!(
            select_initial_quality_vs_speed(
                0,
                "Unknown Adapter",
                "AMD H.265 Hardware MFT",
                EncoderLatencyMode::Quality,
            ),
            70
        );

        // NVIDIA NVENC gets 75 in Quality mode.
        assert_eq!(
            select_initial_quality_vs_speed(
                0x10DE,
                "NVIDIA GeForce RTX 4070",
                "NVIDIA AV1 Encoder MFT",
                EncoderLatencyMode::Quality,
            ),
            75
        );

        // Intel QuickSync gets 70 in Quality mode.
        assert_eq!(
            select_initial_quality_vs_speed(
                0x8086,
                "Intel(R) Arc(TM) A770 Graphics",
                "Intel(R) Hardware AV1 Encoder MFT",
                EncoderLatencyMode::Quality,
            ),
            70
        );

        // Unknown vendor gets conservative 65 in Quality mode.
        assert_eq!(
            select_initial_quality_vs_speed(
                0x5143,
                "Custom Adapter",
                "Generic HW Encoder",
                EncoderLatencyMode::Quality,
            ),
            65
        );

        // LowLatency mode uses 50 across NVIDIA/AMD/Intel/Other for crisp 1080p/1440p motion
        // without NVENC P1/P2 blocking artifacts.
        for (vid, adapter, mft) in [
            (0x10DE, "NVIDIA GeForce RTX 3060 Ti", "NVIDIA H.264 Encoder MFT"),
            (0x10DE, "NVIDIA GeForce RTX 4060", "NVIDIA AV1 Encoder MFT"),
            (0x1002, "AMD Radeon RX 9070 XT", "AMDav1Encoder"),
            (0x8086, "Intel Arc", "Intel Encoder"),
            (0, "GPU", "Encoder"),
        ] {
            assert_eq!(
                select_initial_quality_vs_speed(
                    vid,
                    adapter,
                    mft,
                    EncoderLatencyMode::LowLatency,
                ),
                50
            );
        }

        // Override clamping never lets AMD exceed 70 or drop below floor 35.
        let mut cfg = EncoderConfig::from_app_settings(
            2560,
            1440,
            60,
            25,
            2,
            RateControlMode::Quality,
            23,
            ColorRangeMode::Full,
            EncoderLatencyMode::Quality,
            CodecChoice::Auto,
        )
        .with_gpu_adapter(0x1002, "AMD Radeon RX 9070 XT");
        cfg.quality_vs_speed_override = Some(90);
        assert_eq!(cfg.resolved_quality_vs_speed("AMDav1Encoder"), 70);
        cfg.quality_vs_speed_override = Some(10);
        assert_eq!(
            cfg.resolved_quality_vs_speed("AMDav1Encoder"),
            QUALITY_VS_SPEED_FLOOR
        );
    }

    #[test]
    fn rate_control_enforces_peak_constrained_vbr_when_bitrate_is_set() {
        // Reproduces exact Forza Horizon 6 settings: 1440p60 AV1, Quality, qp=23, bitrate=15 Mbps.
        // MUST resolve to PeakConstrainedVBR with Mean=15 Mbps, Peak=22.5 Mbps, VBV=3.75 MB (2s)
        // instead of uncapped CQP that spiked to 528 Mbps.
        let cfg = EncoderConfig::from_app_settings(
            2560,
            1440,
            60,
            15,
            2,
            RateControlMode::Quality,
            23,
            ColorRangeMode::Full,
            EncoderLatencyMode::Quality,
            CodecChoice::Av1,
        );
        for codec in [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264] {
            assert_eq!(
                cfg.resolved_rate_control(codec),
                ResolvedRateControl::PeakConstrainedVbr {
                    mean_bps: 15_000_000,
                    peak_bps: 22_500_000,
                    vbv_bytes: 3_750_000,
                }
            );
        }

        // Higher QP (e.g. Compact preset QP=29, bitrate=10 Mbps) lowers mean target below cap.
        let compact = EncoderConfig::from_app_settings(
            1920,
            1080,
            60,
            10,
            2,
            RateControlMode::Quality,
            29,
            ColorRangeMode::Full,
            EncoderLatencyMode::Quality,
            CodecChoice::Auto,
        );
        assert_eq!(
            compact.resolved_rate_control(VideoCodec::Av1),
            ResolvedRateControl::PeakConstrainedVbr {
                mean_bps: 8_200_000,
                peak_bps: 12_300_000,
                vbv_bytes: 2_050_000,
            }
        );

        // Explicit uncapped CQP (`bitrate_mbps == 0`) uses AVEncVideoEncodeQP (VT_UI8) with
        // codec-scaled QP and conservative fallback quality (never 77+).
        let pure_cqp = EncoderConfig::from_app_settings(
            2560,
            1440,
            60,
            0,
            2,
            RateControlMode::Quality,
            23,
            ColorRangeMode::Full,
            EncoderLatencyMode::Quality,
            CodecChoice::Av1,
        );
        assert_eq!(
            pure_cqp.resolved_rate_control(VideoCodec::Av1),
            ResolvedRateControl::PureCqp {
                qp_u64: pack_encode_qp_u64(92, 100, 108),
                fallback_mf_quality: 54,
                safety_peak_bps: 40_000_000,
                hint_avg_bps: 15_000_000,
            }
        );
        assert_eq!(
            pure_cqp.resolved_rate_control(VideoCodec::H264),
            ResolvedRateControl::PureCqp {
                qp_u64: pack_encode_qp_u64(23, 25, 27),
                fallback_mf_quality: 54,
                safety_peak_bps: 40_000_000,
                hint_avg_bps: 15_000_000,
            }
        );

        // CBR keeps tight 1.1x peak tolerance around exact target bitrate.
        let cbr = EncoderConfig::from_app_settings(
            1920,
            1080,
            60,
            20,
            2,
            RateControlMode::Cbr,
            23,
            ColorRangeMode::Full,
            EncoderLatencyMode::LowLatency,
            CodecChoice::H264,
        );
        assert_eq!(
            cbr.resolved_rate_control(VideoCodec::H264),
            ResolvedRateControl::Cbr {
                mean_bps: 20_000_000,
                peak_bps: 22_000_000,
                vbv_bytes: 5_000_000,
            }
        );
    }
}
