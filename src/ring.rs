//! Packet ring buffer.
//!
//! The whole point of the app: we never store pixels, only already-encoded
//! samples. Keeping N seconds of history is therefore just keeping N seconds
//! worth of compressed bytes, and saving a clip is a mux, not an encode.
//!
//! Invariant: the oldest packet in the ring is always a keyframe, and the ring
//! is always no longer than `keep_secs`. That guarantees a clipped segment can
//! start decodable.

use std::collections::VecDeque;

/// Encoded video sample. Times are in 100 ns units (Media Foundation).
#[derive(Clone)]
pub struct Packet {
    pub pts: i64,
    /// Duration in 100 ns units. Filled in when the next packet arrives.
    pub dur: i64,
    pub keyframe: bool,
    /// Length-prefixed NAL units (4-byte lengths), ready for MP4 muxing.
    pub data: Vec<u8>,
}

pub struct Ring {
    packets: VecDeque<Packet>,
    bytes: usize,
    /// How much history to retain, in 100 ns units.
    keep_ns: i64,
    /// Hard memory ceiling for the ring.
    max_bytes: usize,
    /// Packets evicted because of the byte ceiling but before `keep_ns`.
    pub pruned_by_memory: u64,
    /// Frames handed to us but dropped because the ring was full.
    pub dropped_frames: u64,
}

impl Ring {
    pub fn new(keep_secs: f32, max_bytes: usize) -> Self {
        Self {
            packets: VecDeque::new(),
            bytes: 0,
            keep_ns: (keep_secs as f64 * 10_000_000.0) as i64,
            max_bytes,
            pruned_by_memory: 0,
            dropped_frames: 0,
        }
    }

    pub fn push(&mut self, p: Packet) {
        // Derive this packet's duration from the previous packet's pts so the
        // muxer sees a continuous timeline even when capture frames jitter.
        if let Some(prev) = self.packets.back_mut() {
            let d = p.pts - prev.pts;
            if d > 0 {
                prev.dur = d;
            }
        }

        self.bytes += p.data.len();
        self.packets.push_back(p);

        self.prune();
    }

    fn prune(&mut self) {
        loop {
            if self.packets.len() < 2 {
                break;
            }
            let last = self.packets.back().unwrap();
            let newest_end = last.pts + last.dur.max(1);
            let span_ok = newest_end - self.packets.front().unwrap().pts <= self.keep_ns;
            let bytes_ok = self.bytes <= self.max_bytes;
            if span_ok && bytes_ok {
                break;
            }

            // Evict by whole GOPs so the head stays a keyframe. Never evict the
            // newest GOP: without it there is nothing decodable left to save.
            let mut cut = None;
            for (i, p) in self.packets.iter().enumerate().skip(1) {
                if p.keyframe {
                    cut = Some(i);
                    break;
                }
            }
            let Some(cut) = cut else { break };

            let over_memory = !bytes_ok;
            for _ in 0..cut {
                let removed = self.packets.pop_front().unwrap();
                self.bytes -= removed.data.len();
                if over_memory {
                    self.pruned_by_memory += 1;
                }
            }
        }
    }

    pub fn clear(&mut self) {
        self.packets.clear();
        self.bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn max_bytes_capacity(&self) -> usize {
        self.max_bytes
    }

    /// Covered duration in seconds.
    pub fn span_secs(&self) -> f32 {
        match (self.packets.front(), self.packets.back()) {
            (Some(f), Some(l)) => ((l.pts + l.dur.max(1) - f.pts) as f64 / 1e7) as f32,
            _ => 0.0,
        }
    }

    /// Take the most recent `secs` seconds, starting at the newest keyframe at
    /// (almost) or before the requested start. Returns owned packets ready to
    /// mux.
    ///
    /// Integer frame durations drift a little against wall-clock time, so exact
    /// equality would snap the anchor back a whole GOP for no reason. A one
    /// frame tolerance keeps the clip close to the requested length while the
    /// result still never starts on a non-keyframe.
    pub fn extract(&self, secs: f32) -> Vec<Packet> {
        if self.packets.is_empty() {
            return Vec::new();
        }
        let want_ns = (secs as f64 * 10_000_000.0) as i64;
        let last = self.packets.back().unwrap();
        let end = last.pts + last.dur.max(1);
        let tolerance = last.dur.max(1).min(want_ns / 4);
        let target_start = end - want_ns + tolerance;

        // Newest keyframe at or before the target start; if the ring is younger
        // than the requested length, fall back to the ring's own start (which is
        // a keyframe by invariant).
        let mut start_idx = 0usize;
        for (i, p) in self.packets.iter().enumerate() {
            if p.keyframe && p.pts <= target_start {
                start_idx = i;
            }
        }

        self.packets
            .iter()
            .skip(start_idx)
            .cloned()
            .collect::<Vec<_>>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(pts: i64, size: usize, key: bool) -> Packet {
        Packet {
            pts,
            dur: 0,
            keyframe: key,
            data: vec![0u8; size],
        }
    }

    const FRAME: i64 = 166_667; // ~60 fps in 100ns units

    #[test]
    fn ring_starts_on_keyframe() {
        let mut r = Ring::new(2.0, 10_000_000);
        // Keyframes every 30 frames (0.5 s).
        for i in 0..600 {
            r.push(pkt(i * FRAME, 1000, i % 30 == 0));
        }
        assert!(r.packets.front().unwrap().keyframe);
        assert!(r.span_secs() <= 2.05, "span {}", r.span_secs());
    }

    #[test]
    fn extract_is_keyframe_aligned_and_long_enough() {
        let mut r = Ring::new(60.0, 100_000_000);
        for i in 0..3600 {
            r.push(pkt(i * FRAME, 1000, i % 60 == 0));
        }
        let clip = r.extract(30.0);
        assert!(clip[0].keyframe);
        let span = (clip.last().unwrap().pts + clip.last().unwrap().dur - clip[0].pts) as f64 / 1e7;
        assert!((29.9..=31.1).contains(&span), "clip span {span}");
    }

    #[test]
    fn young_ring_returns_everything() {
        let mut r = Ring::new(60.0, 100_000_000);
        for i in 0..120 {
            r.push(pkt(i * FRAME, 1000, i % 60 == 0));
        }
        let clip = r.extract(30.0);
        assert!(clip[0].keyframe);
        assert_eq!(clip.len(), 120);
    }

    #[test]
    fn memory_ceiling_is_enforced() {
        // Ceiling of ~2.5 GOPs: pruning happens, but never below one full GOP
        // (60 frames x 1000 bytes = 60 kB).
        let mut r = Ring::new(600.0, 150_000);
        for i in 0..3600 {
            r.push(pkt(i * FRAME, 1000, i % 60 == 0));
        }
        assert!(r.bytes() <= 150_000, "bytes {}", r.bytes());
        assert!(r.pruned_by_memory > 0);
        assert!(r.packets.front().unwrap().keyframe);
        assert!(r.bytes() >= 60_000, "must retain one full GOP");
    }
}
