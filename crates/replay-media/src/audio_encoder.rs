use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use tracing::{debug, info, warn};
use windows::Win32::Media::MediaFoundation::{
    AACMFTEncoder, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

use replay_core::{
    AAC_FRAME_DURATION_HNS, AUDIO_BITS_PER_SAMPLE, AUDIO_BYTES_PER_FRAME, AUDIO_CHANNELS,
    AUDIO_SAMPLE_RATE, DEFAULT_AAC_BITRATE_KBPS, EncodedAudioPacket,
};

use crate::encoder::SendMediaType;

/// Windows Media Foundation AAC Encoder MFT (`CLSID_AACMFTEncoder`).
/// Input: 48000 Hz, 2ch stereo, 16-bit signed PCM.
/// Output: Raw AAC-LC (192 kbps) with AudioSpecificConfig (`MF_MT_USER_DATA`) for MP4 passthrough.
pub struct AacEncoder {
    mft: IMFTransform,
    output_media_type: IMFMediaType,
    mft_provides_samples: bool,
    output_buffer_size: u32,
    /// Reusable COM input sample + buffer (resized only if a larger PCM chunk arrives),
    /// eliminating ~47-94 `MFCreateSample` + `MFCreateMemoryBuffer` allocations/sec.
    reusable_in_sample: Option<IMFSample>,
    reusable_in_buffer: Option<IMFMediaBuffer>,
    reusable_in_capacity: u32,
    /// Reusable COM output sample + buffer when `mft_provides_samples == false`.
    reusable_out_sample: Option<IMFSample>,
    reusable_out_buffer: Option<IMFMediaBuffer>,
    drained: bool,
    packets_produced: u64,
    label: String,
}

impl AacEncoder {
    /// Creates an AAC-LC MFT encoder at `requested_bitrate_kbps` (128/192/256/320).
    /// Tries requested bitrate -> 256 kbps -> 192 kbps cleanly so older Windows AAC MFT builds
    /// never fail initialization.
    pub fn new(label: impl Into<String>, requested_bitrate_kbps: u32) -> Result<Self> {
        let label = label.into();

        let mft: IMFTransform = unsafe {
            CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)
                .context("CoCreateInstance(CLSID_AACMFTEncoder) failed")?
        };

        // Per Microsoft AAC Encoder MFT docs, INPUT media type MUST be set BEFORE OUTPUT type.
        let input_type = build_pcm_input_type()?;
        unsafe {
            mft.SetInputType(0, &input_type, 0)
                .context("AAC MFT SetInputType(PCM 48kHz stereo 16-bit) failed")?;
        }

        let mut candidates = vec![requested_bitrate_kbps];
        for fallback in [DEFAULT_AAC_BITRATE_KBPS, 192] {
            if !candidates.contains(&fallback) {
                candidates.push(fallback);
            }
        }

        let mut active_bitrate_kbps = requested_bitrate_kbps;
        let mut last_err: Option<windows::core::Error> = None;
        let mut set_ok = false;

        for &kbps in &candidates {
            let output_type = build_aac_output_type(kbps)?;
            match unsafe { mft.SetOutputType(0, &output_type, 0) } {
                Ok(()) => {
                    if kbps != requested_bitrate_kbps {
                        warn!(
                            track = %label,
                            requested_kbps = requested_bitrate_kbps,
                            active_kbps = kbps,
                            "Windows AAC MFT rejected requested bitrate; falling back safely"
                        );
                    }
                    active_bitrate_kbps = kbps;
                    set_ok = true;
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        if !set_ok {
            let err = last_err
                .map(anyhow::Error::from)
                .unwrap_or_else(|| anyhow::anyhow!("No supported AAC bitrate candidate succeeded"));
            return Err(err).context("AAC MFT SetOutputType failed for all bitrates");
        }

        // Retrieve the finalized output type populated by the AAC MFT (contains MF_MT_USER_DATA /
        // HEAACWAVEINFO + AudioSpecificConfig needed by IMFSinkWriter passthrough).
        let current_out_type = unsafe {
            mft.GetOutputCurrentType(0)
                .context("AAC MFT GetOutputCurrentType failed")?
        };
        let user_data_len = unsafe {
            current_out_type
                .GetBlobSize(&MF_MT_USER_DATA)
                .unwrap_or(0)
        };

        let out_info = unsafe {
            mft.GetOutputStreamInfo(0)
                .context("AAC MFT GetOutputStreamInfo failed")?
        };
        let provides_flags = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
            | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        let mft_provides_samples = (out_info.dwFlags & provides_flags) != 0;
        let output_buffer_size = out_info.cbSize.max(8192);

        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("AAC MFT MFT_MESSAGE_NOTIFY_BEGIN_STREAMING failed")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("AAC MFT MFT_MESSAGE_NOTIFY_START_OF_STREAM failed")?;
        }

        info!(
            track = %label,
            sample_rate = AUDIO_SAMPLE_RATE,
            channels = AUDIO_CHANNELS,
            bitrate_kbps = active_bitrate_kbps,
            user_data_bytes = user_data_len,
            mft_provides_samples,
            "Media Foundation AAC Encoder MFT ready"
        );

        let (reusable_out_sample, reusable_out_buffer) = if mft_provides_samples {
            (None, None)
        } else {
            let sample = unsafe { MFCreateSample().context("MFCreateSample(aac out) failed")? };
            let buffer = unsafe {
                MFCreateMemoryBuffer(output_buffer_size)
                    .context("MFCreateMemoryBuffer(aac out) failed")?
            };
            unsafe {
                sample.AddBuffer(&buffer)?;
            }
            (Some(sample), Some(buffer))
        };

        Ok(Self {
            mft,
            output_media_type: current_out_type,
            mft_provides_samples,
            output_buffer_size,
            reusable_in_sample: None,
            reusable_in_buffer: None,
            reusable_in_capacity: 0,
            reusable_out_sample,
            reusable_out_buffer,
            drained: false,
            packets_produced: 0,
            label,
        })
    }

    /// Returns a cloned, thread-safe snapshot of the AAC output `IMFMediaType` (with `MF_MT_USER_DATA`)
    /// for passthrough MP4 muxing.
    pub fn clone_output_media_type(&self) -> Result<SendMediaType> {
        SendMediaType::from_media_type(&self.output_media_type)
    }

    /// Feeds interleaved stereo 16-bit PCM samples (`samples.len() == frames * 2`) with the given
    /// timestamp in 100ns units and collects any AAC packets emitted by the MFT.
    pub fn encode_pcm(
        &mut self,
        pcm_interleaved_i16: &[i16],
        pts_100ns: i64,
    ) -> Result<Vec<EncodedAudioPacket>> {
        let mut packets = Vec::new();
        self.encode_pcm_into(pcm_interleaved_i16, pts_100ns, &mut packets)?;
        Ok(packets)
    }

    /// Allocation-reusing variant of [`Self::encode_pcm`] that appends AAC packets into `packets`.
    pub fn encode_pcm_into(
        &mut self,
        pcm_interleaved_i16: &[i16],
        pts_100ns: i64,
        packets: &mut Vec<EncodedAudioPacket>,
    ) -> Result<()> {
        packets.clear();
        if pcm_interleaved_i16.is_empty() {
            return Ok(());
        }

        let frames = pcm_interleaved_i16.len() / AUDIO_CHANNELS as usize;
        if frames == 0 {
            return Ok(());
        }
        let byte_len = (frames * AUDIO_BYTES_PER_FRAME as usize) as u32;
        let duration_hns = (frames as i64 * 10_000_000) / AUDIO_SAMPLE_RATE as i64;

        // Reuse the COM input `IMFSample` + `IMFMediaBuffer` across ticks; only reallocate if a
        // larger PCM chunk arrives. `CLSID_AACMFTEncoder` is a synchronous MFT that copies PCM
        // inside `ProcessInput`, so resetting `SetCurrentLength` is safe and allocation-free.
        if self.reusable_in_sample.is_none() || byte_len > self.reusable_in_capacity {
            let alloc_len = byte_len.max(8192);
            let buffer = unsafe {
                MFCreateMemoryBuffer(alloc_len).context("MFCreateMemoryBuffer failed")?
            };
            let sample = unsafe { MFCreateSample().context("MFCreateSample failed")? };
            unsafe {
                sample.AddBuffer(&buffer)?;
            }
            self.reusable_in_sample = Some(sample);
            self.reusable_in_buffer = Some(buffer);
            self.reusable_in_capacity = alloc_len;
        }

        let sample = self
            .reusable_in_sample
            .as_ref()
            .context("Missing reusable AAC input sample")?;
        let buffer = self
            .reusable_in_buffer
            .as_ref()
            .context("Missing reusable AAC input buffer")?;

        unsafe {
            let mut dst: *mut u8 = std::ptr::null_mut();
            buffer
                .Lock(&mut dst, None, None)
                .context("IMFMediaBuffer::Lock failed")?;
            if dst.is_null() {
                let _ = buffer.Unlock();
                anyhow::bail!("IMFMediaBuffer::Lock(audio) returned null pointer");
            }
            std::ptr::copy_nonoverlapping(
                pcm_interleaved_i16.as_ptr() as *const u8,
                dst,
                byte_len as usize,
            );
            buffer
                .Unlock()
                .context("IMFMediaBuffer::Unlock failed")?;
            buffer
                .SetCurrentLength(byte_len)
                .context("IMFMediaBuffer::SetCurrentLength failed")?;
            sample.SetSampleTime(pts_100ns)?;
            sample.SetSampleDuration(duration_hns)?;
        }

        unsafe {
            self.mft
                .ProcessInput(0, sample, 0)
                .context("AAC MFT ProcessInput failed")?;
        }

        self.pull_outputs(packets)
    }

    /// Drains any remaining AAC packets buffered inside the MFT at stream end.
    pub fn drain(&mut self) -> Result<Vec<EncodedAudioPacket>> {
        if self.drained {
            return Ok(Vec::new());
        }
        self.drained = true;

        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }

        let mut packets = Vec::new();
        let _ = self.pull_outputs(&mut packets);
        debug!(
            track = %self.label,
            total_packets = self.packets_produced,
            drained = packets.len(),
            "AAC Encoder MFT drained"
        );
        Ok(packets)
    }

    fn pull_outputs(&mut self, packets: &mut Vec<EncodedAudioPacket>) -> Result<()> {
        loop {
            let preallocated = if self.mft_provides_samples {
                None
            } else {
                if let Some(ref buf) = self.reusable_out_buffer {
                    unsafe {
                        let _ = buf.SetCurrentLength(0);
                    }
                }
                if let Some(ref sample) = self.reusable_out_sample {
                    Some(sample.clone())
                } else {
                    unsafe {
                        let sample = MFCreateSample().context("MFCreateSample failed")?;
                        let buffer = MFCreateMemoryBuffer(self.output_buffer_size)
                            .context("MFCreateMemoryBuffer failed")?;
                        sample.AddBuffer(&buffer)?;
                        Some(sample)
                    }
                }
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(preallocated),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status: u32 = 0;

            let res = unsafe {
                self.mft
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };

            let sample_opt = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
            let _events_opt = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };

            match res {
                Ok(()) => {
                    if let Some(sample) = sample_opt {
                        let pkt = extract_audio_packet(&sample)?;
                        if !pkt.data.is_empty() {
                            self.packets_produced += 1;
                            packets.push(pkt);
                        }
                    } else {
                        break;
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) => return Err(e).context("AAC MFT ProcessOutput failed"),
            }
        }
        Ok(())
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        if !self.drained {
            let _ = self.drain();
        }
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

fn build_pcm_input_type() -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType failed")? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, AUDIO_BITS_PER_SAMPLE)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)?;
        mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, AUDIO_BYTES_PER_FRAME)?;
        mt.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            AUDIO_SAMPLE_RATE * AUDIO_BYTES_PER_FRAME,
        )?;
    }
    Ok(mt)
}

fn build_aac_output_type(bitrate_kbps: u32) -> Result<IMFMediaType> {
    let avg_bytes_per_sec = (bitrate_kbps.saturating_mul(1000)) / 8;
    let mt = unsafe { MFCreateMediaType().context("MFCreateMediaType failed")? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, AUDIO_BITS_PER_SAMPLE)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_per_sec)?;
        // Payload type 0 = raw AAC frames (required for MP4 muxing via IMFSinkWriter).
        mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
    }
    Ok(mt)
}

fn extract_audio_packet(sample: &IMFSample) -> Result<EncodedAudioPacket> {
    let pts_100ns = unsafe { sample.GetSampleTime().unwrap_or(0) };
    let duration_100ns = unsafe { sample.GetSampleDuration().unwrap_or(AAC_FRAME_DURATION_HNS) };

    let buffer = unsafe {
        sample
            .ConvertToContiguousBuffer()
            .context("Audio IMFSample::ConvertToContiguousBuffer failed")?
    };

    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut current_len: u32 = 0;
    unsafe {
        buffer
            .Lock(&mut ptr, None, Some(&mut current_len))
            .context("Audio IMFMediaBuffer::Lock failed")?;
    }

    let data = if !ptr.is_null() && current_len > 0 {
        unsafe { std::slice::from_raw_parts(ptr, current_len as usize).to_vec() }
    } else {
        Vec::new()
    };

    unsafe {
        let _ = buffer.Unlock();
    }

    Ok(EncodedAudioPacket {
        data,
        pts_100ns,
        duration_100ns,
    })
}
