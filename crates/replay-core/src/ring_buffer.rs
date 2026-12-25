use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::packet::{AudioTrack, EncodedAudioPacket, EncodedPacket};

/// Extra safety margin retained in audio ring buffers so audio packets overlapping the
/// oldest video GOP are never evicted prematurely before video trims that GOP.
const AUDIO_TRIM_MARGIN_HNS: i64 = 2 * 10_000_000; // 2 seconds

#[derive(Debug, Clone, Copy)]
pub struct RingBufferStats {
    pub video_packets: usize,
    pub system_audio_packets: usize,
    pub mic_audio_packets: usize,
    pub total_bytes: usize,
    pub duration_secs: f64,
}

/// Zero-copy synchronized A/V snapshot ready for passthrough MP4 muxing.
/// `video[0]` is guaranteed to be a keyframe with `start_pts = video[0].pts_100ns`.
/// Both audio tracks are trimmed strictly to packets overlapping `[start_pts, end_pts]`.
/// Only `Arc` handles are cloned during `snapshot()` — compressed `Vec<u8>` bytes are never copied.
pub struct ReplaySnapshot {
    pub video: Vec<Arc<EncodedPacket>>,
    pub system_audio: Vec<Arc<EncodedAudioPacket>>,
    pub mic_audio: Vec<Arc<EncodedAudioPacket>>,
    pub start_pts_100ns: i64,
    pub end_pts_100ns: i64,
}

struct RingBufferInner {
    video: VecDeque<Arc<EncodedPacket>>,
    system_audio: VecDeque<Arc<EncodedAudioPacket>>,
    mic_audio: VecDeque<Arc<EncodedAudioPacket>>,
    max_duration_hns: i64,
    total_bytes: usize,
}

/// Thread-safe multi-track A/V ring buffer in RAM (`Video` + `GameSystem Audio` + `Mic Audio`).
/// Uses `Arc<EncodedPacket>` / `Arc<EncodedAudioPacket>` for zero-copy snapshots.
/// Video eviction always trims complete GOPs so `video[0].is_keyframe == true`.
pub struct RingBuffer {
    inner: Mutex<RingBufferInner>,
}

impl RingBuffer {
    pub fn new(max_duration: Duration) -> Self {
        let max_duration_hns = i64::try_from(max_duration.as_nanos() / 100).unwrap_or(i64::MAX);
        Self {
            inner: Mutex::new(RingBufferInner {
                video: VecDeque::with_capacity(2048),
                system_audio: VecDeque::with_capacity(2048),
                mic_audio: VecDeque::with_capacity(2048),
                max_duration_hns: max_duration_hns.max(10_000_000),
                total_bytes: 0,
            }),
        }
    }

    /// Pushes a compressed video packet and evicts whole GOPs from the front whenever the
    /// video time span exceeds `max_duration`, guaranteeing a keyframe at index 0.
    pub fn push_video(&self, packet: Arc<EncodedPacket>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Never start the video buffer on a non-keyframe.
        if inner.video.is_empty() && !packet.is_keyframe {
            return;
        }

        inner.total_bytes += packet.data.len();
        inner.video.push_back(packet);

        while let (Some(front), Some(back)) = (inner.video.front(), inner.video.back()) {
            let span_hns = back.pts_100ns.saturating_sub(front.pts_100ns);
            if span_hns <= inner.max_duration_hns {
                break;
            }

            let next_kf_idx = inner
                .video
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, p)| p.is_keyframe)
                .map(|(idx, _)| idx);

            match next_kf_idx {
                Some(idx) => {
                    let removed_bytes: usize =
                        inner.video.drain(0..idx).map(|p| p.data.len()).sum();
                    inner.total_bytes = inner.total_bytes.saturating_sub(removed_bytes);
                }
                None => break,
            }
        }
    }

    /// Pushes a compressed AAC audio packet onto the specified track and evicts stale packets
    /// older than `max_duration + margin`.
    pub fn push_audio(&self, track: AudioTrack, packet: Arc<EncodedAudioPacket>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let max_span = inner.max_duration_hns.saturating_add(AUDIO_TRIM_MARGIN_HNS);
        inner.total_bytes += packet.data.len();

        let queue = match track {
            AudioTrack::GameSystem => &mut inner.system_audio,
            AudioTrack::Microphone => &mut inner.mic_audio,
        };
        queue.push_back(packet);

        let mut removed_bytes = 0usize;
        while let (Some(front), Some(back)) = (queue.front(), queue.back()) {
            if back.pts_100ns.saturating_sub(front.pts_100ns) <= max_span {
                break;
            }
            if let Some(old) = queue.pop_front() {
                removed_bytes += old.data.len();
            }
        }
        inner.total_bytes = inner.total_bytes.saturating_sub(removed_bytes);
    }

    /// Zero-copy RAM snapshot: clones only `Arc` references starting from the first video keyframe
    /// (`start_pts ..= end_pts`) and extracts all audio packets overlapping `[start_pts, end_pts]`.
    pub fn snapshot(&self) -> Option<ReplaySnapshot> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let first_kf_idx = inner.video.iter().position(|p| p.is_keyframe)?;

        let mut video = Vec::with_capacity(inner.video.len() - first_kf_idx);
        for pkt in inner.video.iter().skip(first_kf_idx) {
            video.push(Arc::clone(pkt));
        }
        let last_v = video.last()?;
        let start_pts = video[0].pts_100ns;
        let end_pts = last_v.pts_100ns.saturating_add(last_v.duration_100ns);

        let system_audio = slice_audio_range(&inner.system_audio, start_pts, end_pts);
        let mic_audio = slice_audio_range(&inner.mic_audio, start_pts, end_pts);

        Some(ReplaySnapshot {
            video,
            system_audio,
            mic_audio,
            start_pts_100ns: start_pts,
            end_pts_100ns: end_pts,
        })
    }

    pub fn stats(&self) -> RingBufferStats {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let duration_secs = match (inner.video.front(), inner.video.back()) {
            (Some(front), Some(back)) => {
                let span_hns = back
                    .pts_100ns
                    .saturating_sub(front.pts_100ns)
                    .saturating_add(back.duration_100ns);
                span_hns as f64 / 10_000_000.0
            }
            _ => 0.0,
        };
        RingBufferStats {
            video_packets: inner.video.len(),
            system_audio_packets: inner.system_audio.len(),
            mic_audio_packets: inner.mic_audio.len(),
            total_bytes: inner.total_bytes,
            duration_secs,
        }
    }

    /// Evicts only video packets older than `min_pts_100ns` (preserving audio tracks and any
    /// keyframes at or after `min_pts_100ns`). Used only if an in-place MFT re-initialization
    /// produces changed sequence-header extradata bytes.
    pub fn trim_video_before_pts(&self, min_pts_100ns: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed_bytes = 0usize;
        while inner
            .video
            .front()
            .is_some_and(|p| p.pts_100ns < min_pts_100ns || !p.is_keyframe)
        {
            if let Some(old) = inner.video.pop_front() {
                removed_bytes += old.data.len();
            }
        }
        inner.total_bytes = inner.total_bytes.saturating_sub(removed_bytes);
    }
}

fn slice_audio_range(
    queue: &VecDeque<Arc<EncodedAudioPacket>>,
    start_pts: i64,
    end_pts: i64,
) -> Vec<Arc<EncodedAudioPacket>> {
    queue
        .iter()
        .filter(|pkt| {
            let pkt_end = pkt.pts_100ns.saturating_add(pkt.duration_100ns);
            pkt_end > start_pts && pkt.pts_100ns <= end_pts
        })
        .map(Arc::clone)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_video_before_pts_preserves_new_idr_and_audio() {
        let rb = RingBuffer::new(Duration::from_secs(60));
        rb.push_video(Arc::new(EncodedPacket {
            data: vec![1; 100],
            pts_100ns: 0,
            duration_100ns: 166_666,
            is_keyframe: true,
        }));
        rb.push_video(Arc::new(EncodedPacket {
            data: vec![2; 80],
            pts_100ns: 166_666,
            duration_100ns: 166_666,
            is_keyframe: false,
        }));
        rb.push_video(Arc::new(EncodedPacket {
            data: vec![3; 120],
            pts_100ns: 10_000_000,
            duration_100ns: 166_666,
            is_keyframe: true,
        }));
        rb.push_audio(
            AudioTrack::GameSystem,
            Arc::new(EncodedAudioPacket {
                data: vec![9; 40],
                pts_100ns: 10_000_000,
                duration_100ns: 213_333,
            }),
        );

        rb.trim_video_before_pts(10_000_000);
        let snap = rb.snapshot().expect("snapshot after trim");
        assert_eq!(snap.video.len(), 1);
        assert!(snap.video[0].is_keyframe);
        assert_eq!(snap.video[0].pts_100ns, 10_000_000);
        assert_eq!(snap.system_audio.len(), 1);
    }
}
