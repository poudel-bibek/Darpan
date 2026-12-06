//! Audio wire framing (`PROTOCOL.md` §12), Opus packet helpers, and adaptive `JitterBuffer`.
//!
//! Mirrors `mac/Sources/DarpanCore/Audio.swift`: 40–200 ms adaptive target, `FIRST` silence
//! preservation (inserts skipped slots as silence while audio is still buffered; re-primes when
//! empty or when the gap doesn't fit), and 1-in-256 sample drift compensation.

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
pub const OPUS_CHANNELS: usize = 2;
/// 10 ms at 48 kHz.
pub const OPUS_FRAME_SAMPLES: usize = 480;
pub const MAX_OPUS_PACKET_BYTES: usize = 1500;

/// 14-byte big-endian header of a binary AUDIO message (`0x03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    pub flags: u8,
    pub seq: u32,
    pub capture_us: u64,
}

impl AudioHeader {
    pub const SIZE: usize = 14;
    pub const KIND: u8 = 0x03;
    /// First packet after silence or dropped packets (`FIRST`).
    pub const FLAG_AFTER_SILENCE: u8 = 0x01;

    pub const fn new(flags: u8, seq: u32, capture_us: u64) -> Self {
        Self {
            flags,
            seq,
            capture_us,
        }
    }

    pub const fn after_silence(&self) -> bool {
        (self.flags & Self::FLAG_AFTER_SILENCE) != 0
    }

    /// Parses a binary AUDIO message. Requires at least 1 byte of Opus payload after the header.
    pub fn parse(buf: &[u8]) -> Option<(Self, &[u8])> {
        if buf.len() <= Self::SIZE || buf[0] != Self::KIND {
            return None;
        }
        let flags = buf[1];
        let seq = u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]);
        let capture_us = u64::from_be_bytes([
            buf[6], buf[7], buf[8], buf[9], buf[10], buf[11], buf[12], buf[13],
        ]);
        Some((Self { flags, seq, capture_us }, &buf[Self::SIZE..]))
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0] = Self::KIND;
        out[1] = self.flags;
        out[2..6].copy_from_slice(&self.seq.to_be_bytes());
        out[6..14].copy_from_slice(&self.capture_us.to_be_bytes());
        out
    }

    /// Encodes a complete binary AUDIO message (`header || opus_packet`).
    pub fn frame(&self, opus_packet: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE + opus_packet.len());
        out.extend_from_slice(&self.to_bytes());
        out.extend_from_slice(opus_packet);
        out
    }
}

/// Computes how many silent PCM frames (per channel) elapsed between `prev_slot` and `seq`
/// (each slot is 10 ms = 480 frames; capped at 100 slots = 1 s, matching `Audio.swift:263`).
pub fn skipped_silent_frames(prev_slot: Option<u32>, seq: u32) -> usize {
    let Some(prev) = prev_slot else {
        return 0;
    };
    let delta = seq.wrapping_sub(prev).clamp(1, 100);
    (delta as usize - 1) * OPUS_FRAME_SAMPLES
}

/// Parsed RFC 6716 Opus Table-of-Contents (TOC) byte for lightweight packet validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusToc {
    pub config: u8,
    pub stereo: bool,
    pub frame_count_code: u8,
    /// Single-frame duration in 48 kHz samples (120..=2880).
    pub frame_samples_48k: usize,
}

impl OpusToc {
    /// Inspects an Opus packet's TOC byte and validates basic framing constraints.
    pub fn parse(packet: &[u8]) -> Option<Self> {
        if packet.is_empty() || packet.len() > MAX_OPUS_PACKET_BYTES {
            return None;
        }
        let toc = packet[0];
        let config = toc >> 3;
        let stereo = (toc & 0x04) != 0;
        let frame_count_code = toc & 0x03;
        let frame_samples_48k = match config {
            // SILK-only (NB/MB/WB): 10, 20, 40, 60 ms
            0 | 4 | 8 => 480,
            1 | 5 | 9 => 960,
            2 | 6 | 10 => 1920,
            3 | 7 | 11 => 2880,
            // Hybrid (SWB/FB): 10, 20 ms
            12 | 14 => 480,
            13 | 15 => 960,
            // CELT-only (NB/WB/SWB/FB): 2.5, 5, 10, 20 ms
            16 | 20 | 24 | 28 => 120,
            17 | 21 | 25 | 29 => 240,
            18 | 22 | 26 | 30 => 480,
            19 | 23 | 27 | 31 => 960,
            _ => return None,
        };
        // Code 3 (arbitrary frame count) requires at least one additional header byte.
        if frame_count_code == 3 && packet.len() < 2 {
            return None;
        }
        Some(Self {
            config,
            stereo,
            frame_count_code,
            frame_samples_48k,
        })
    }

    /// True if this packet matches Darpan's wire contract (10 ms, 48 kHz, stereo).
    pub fn is_darpan_10ms_stereo(&self) -> bool {
        self.stereo && self.frame_samples_48k == OPUS_FRAME_SAMPLES && self.frame_count_code == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JitterStats {
    /// Buffered audio duration in seconds.
    pub depth: f64,
    /// Current target buffer depth in seconds (0.040..=0.200).
    pub target: f64,
    pub underruns: usize,
    /// Samples dropped or repeated for clock-drift compensation.
    pub adjusted: usize,
}

/// Adaptive stereo f32 jitter buffer matching `mac/Sources/DarpanCore/Audio.swift`.
///
/// Targets `MIN_TARGET` (40 ms) initially, grows by +10 ms (up to `MAX_TARGET` = 200 ms) on
/// late packets after running dry, shrinks by -5 ms after 10 s without underrun, preserves
/// pauses after `FIRST` when they fit, and compensates clock drift by dropping/repeating 1 in
/// 256 samples when depth strays >20 ms from target.
#[derive(Debug, Clone)]
pub struct JitterBuffer {
    rate: f64,
    ring: Vec<f32>, // interleaved stereo L, R
    head: usize,
    count: usize, // stereo frames
    target: f64,
    priming: bool,
    dry: bool,
    underruns: usize,
    adjusted: usize,
    since_underrun: usize,
    drift: usize,
    last_push_ms: f64,
}

impl JitterBuffer {
    pub const MIN_TARGET: f64 = 0.040;
    pub const MAX_TARGET: f64 = 0.200;

    pub fn new(rate: f64) -> Self {
        let cap_frames = ((rate * Self::MAX_TARGET) as usize).max(1);
        Self {
            rate,
            ring: vec![0.0; cap_frames * 2],
            head: 0,
            count: 0,
            target: Self::MIN_TARGET,
            priming: true,
            dry: false,
            underruns: 0,
            adjusted: 0,
            since_underrun: 0,
            drift: 0,
            last_push_ms: -1e9,
        }
    }

    pub fn capacity(&self) -> usize {
        self.ring.len() / 2
    }

    /// Pushes interleaved stereo samples (`L, R, L, R, ...`).
    /// `now_ms` records arrival time for `idle_ms()`.
    pub fn push(
        &mut self,
        samples: &[f32],
        after_silence: bool,
        silent_frames: usize,
        now_ms: f64,
    ) {
        self.last_push_ms = now_ms;
        if self.dry && !after_silence {
            self.underruns += 1;
            self.target = Self::MAX_TARGET.min(self.target + 0.010);
            self.since_underrun = 0;
        }
        self.dry = false;
        let frames = samples.len() / 2;
        let cap = self.capacity();
        if after_silence {
            if self.count > 0 && self.count.saturating_add(silent_frames).saturating_add(frames) <= cap {
                for _ in 0..silent_frames {
                    let w = (self.head + self.count) % cap;
                    self.ring[w * 2] = 0.0;
                    self.ring[w * 2 + 1] = 0.0;
                    self.count += 1;
                }
            } else {
                self.head = 0;
                self.count = 0;
                self.priming = true;
            }
        }
        for i in 0..frames {
            if self.count == cap {
                self.head = (self.head + 1) % cap;
                self.count -= 1;
            }
            let w = (self.head + self.count) % cap;
            self.ring[w * 2] = samples[i * 2];
            self.ring[w * 2 + 1] = samples[i * 2 + 1];
            self.count += 1;
        }
        if self.priming && (self.count as f64) >= self.target * self.rate {
            self.priming = false;
        }
    }

    /// Render side (planar): fills `frames` samples into `left` and `right`.
    pub fn pull_planar(&mut self, left: &mut [f32], right: &mut [f32]) {
        let frames = left.len().min(right.len());
        self.pull_with(frames, |i, l, r| {
            left[i] = l;
            right[i] = r;
        });
    }

    /// Render side (interleaved stereo for WASAPI): fills `out` (`L, R, L, R, ...`).
    pub fn pull_interleaved(&mut self, out: &mut [f32]) {
        let frames = out.len() / 2;
        self.pull_with(frames, |i, l, r| {
            out[i * 2] = l;
            out[i * 2 + 1] = r;
        });
    }

    fn pull_with(&mut self, frames: usize, mut write: impl FnMut(usize, f32, f32)) {
        let cap = self.capacity();
        let mut i = 0usize;
        if !self.priming {
            let high = (self.count as f64) > (self.target + 0.020) * self.rate;
            let low = (self.count as f64) < (self.target - 0.020) * self.rate;
            while i < frames && self.count > 0 {
                self.drift += 1;
                if self.drift >= 256 && (high || low) {
                    self.drift = 0;
                    self.adjusted += 1;
                    if high {
                        self.head = (self.head + 1) % cap;
                        self.count -= 1;
                        if self.count == 0 {
                            break;
                        }
                    } else {
                        write(i, self.ring[self.head * 2], self.ring[self.head * 2 + 1]);
                        i += 1;
                        continue;
                    }
                }
                write(i, self.ring[self.head * 2], self.ring[self.head * 2 + 1]);
                self.head = (self.head + 1) % cap;
                self.count -= 1;
                i += 1;
            }
            self.since_underrun += i;
            if i < frames {
                self.priming = true;
                self.dry = true;
            } else if (self.since_underrun as f64) > 10.0 * self.rate
                && self.target > Self::MIN_TARGET
            {
                self.target = Self::MIN_TARGET.max(self.target - 0.005);
                self.since_underrun = 0;
            }
        }
        while i < frames {
            write(i, 0.0, 0.0);
            i += 1;
        }
    }

    pub fn idle_ms(&self, now_ms: f64) -> f64 {
        now_ms - self.last_push_ms
    }

    pub fn stats(&self) -> JitterStats {
        JitterStats {
            depth: self.count as f64 / self.rate,
            target: self.target,
            underruns: self.underruns,
            adjusted: self.adjusted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn audio_header_roundtrip_matches_mac_vectors() {
        let h = AudioHeader::new(
            AudioHeader::FLAG_AFTER_SILENCE,
            0x0102_0304,
            0x1122_3344_5566_7788,
        );
        let hdr = h.to_bytes();
        assert_eq!(hdr.len(), AudioHeader::SIZE);
        assert_eq!(hex(&hdr), "0301010203041122334455667788");

        let msg = h.frame(&[0xAA]);
        let (back, payload) = AudioHeader::parse(&msg).unwrap();
        assert_eq!(back, h);
        assert!(back.after_silence());
        assert_eq!(payload, &[0xAA]);

        // Header without payload refused.
        assert!(AudioHeader::parse(&hdr).is_none());
        // Other kinds refused.
        let mut wrong = [0u8; 15];
        wrong[0] = 0x01;
        assert!(AudioHeader::parse(&wrong).is_none());
    }

    #[test]
    fn opus_toc_and_slot_gap_helpers() {
        // CELT FB 10 ms stereo, 1 frame: config=30 (0b11110), stereo=1, code=0 => 0xF4
        let pkt = [0xF4u8, 0x10, 0x20];
        let toc = OpusToc::parse(&pkt).unwrap();
        assert_eq!(toc.config, 30);
        assert!(toc.stereo);
        assert_eq!(toc.frame_samples_48k, 480);
        assert!(toc.is_darpan_10ms_stereo());

        assert!(OpusToc::parse(&[]).is_none());
        assert!(OpusToc::parse(&[0xF7]).is_none()); // code 3 missing count byte
        assert!(OpusToc::parse(&vec![0xF4; 1501]).is_none());

        assert_eq!(skipped_silent_frames(None, 5), 0);
        assert_eq!(skipped_silent_frames(Some(10), 11), 0);
        assert_eq!(skipped_silent_frames(Some(10), 13), 2 * 480);
        assert_eq!(skipped_silent_frames(Some(u32::MAX), 1), 480); // wrap-around jump of 2 -> 1 skipped
        assert_eq!(skipped_silent_frames(Some(0), 500), 99 * 480); // capped at 1 s
    }

    #[test]
    fn jitter_buffer_matches_mac_audio_tests() {
        let mut j = JitterBuffer::new(48_000.0);
        let packet = vec![0.25f32; 960]; // 10 ms stereo
        let pull = |buf: &mut JitterBuffer, n: usize| -> (Vec<f32>, Vec<f32>) {
            let mut l = vec![1.0f32; n];
            let mut r = vec![1.0f32; n];
            buf.pull_planar(&mut l, &mut r);
            (l, r)
        };

        j.push(&packet, true, 0, 0.0);
        let (l, _) = pull(&mut j, 480);
        assert!(l.iter().all(|&x| x == 0.0), "priming outputs silence");

        for _ in 0..3 {
            j.push(&packet, false, 0, 10.0);
        }
        let (l, r) = pull(&mut j, 480);
        assert!(l.iter().all(|&x| x == 0.25) && r.iter().all(|&x| x == 0.25));
        assert_eq!(j.stats().underruns, 0);

        pull(&mut j, 480);
        pull(&mut j, 480);
        pull(&mut j, 480);
        let (l, _) = pull(&mut j, 480);
        assert_eq!(*l.last().unwrap(), 0.0);
        assert_eq!(j.stats().underruns, 0, "dry alone is not yet an underrun");

        j.push(&packet, false, 0, 50.0);
        assert_eq!(j.stats().underruns, 1);
        assert!((j.stats().target - 0.050).abs() < 1e-9);

        // Silence then FIRST: no underrun, target unchanged.
        let mut q = JitterBuffer::new(48_000.0);
        for _ in 0..4 {
            q.push(&packet, false, 0, 0.0);
        }
        for _ in 0..5 {
            pull(&mut q, 480);
        }
        q.push(&packet, true, 0, 60.0);
        assert_eq!(q.stats().underruns, 0);
        assert!((q.stats().target - 0.040).abs() < 1e-9);

        // Resume at new 50 ms target.
        for _ in 0..4 {
            j.push(&packet, false, 0, 60.0);
        }
        let (l, _) = pull(&mut j, 480);
        assert!(l.iter().all(|&x| x == 0.25));

        // Drift compensation: drop 1 in 256 when > 20 ms above target.
        let mut k = JitterBuffer::new(48_000.0);
        for _ in 0..20 {
            k.push(&packet, false, 0, 0.0);
        }
        let before = k.stats().depth;
        pull(&mut k, 4800);
        assert!(k.stats().adjusted >= 18);
        assert!(before - k.stats().depth > 0.100);

        // FIRST while audio is still buffered inserts skipped silence frames.
        let mut f = JitterBuffer::new(48_000.0);
        for _ in 0..4 {
            f.push(&packet, false, 0, 0.0);
        }
        f.push(&packet, true, 960, 40.0); // 40 ms + 20 ms pause + 10 ms sound = 70 ms
        assert!((f.stats().depth - 0.070).abs() < 1e-9);
        let (l, _) = pull(&mut f, 1900);
        assert!(l.iter().all(|&x| x == 0.25));
        let (l, _) = pull(&mut f, 960);
        assert!(l.iter().filter(|&&x| x == 0.0).count() >= 930);
        assert_eq!(f.stats().underruns, 0);

        // Empty + FIRST re-primes.
        let mut e = JitterBuffer::new(48_000.0);
        e.push(&packet, true, 48_000, 0.0);
        let (l, _) = pull(&mut e, 480);
        assert!(l.iter().all(|&x| x == 0.0));

        // Oversized gap resets cleanly.
        let mut g = JitterBuffer::new(48_000.0);
        for _ in 0..4 {
            g.push(&packet, false, 0, 0.0);
        }
        g.push(&packet, true, 48_000, 100.0);
        assert!((g.stats().depth - 0.010).abs() < 1e-9);

        // Capped at 200 ms.
        let mut c = JitterBuffer::new(48_000.0);
        for _ in 0..40 {
            c.push(&packet, false, 0, 0.0);
        }
        assert!(c.stats().depth <= JitterBuffer::MAX_TARGET + 1e-9);

        // Target shrinks after 10 s without underrun.
        let mut m = JitterBuffer::new(1000.0);
        m.push(&vec![0.1; 80], true, 0, 0.0);
        pull(&mut m, 60);
        m.push(&vec![0.1; 20], false, 0, 60.0);
        let grown = m.stats().target;
        for _ in 0..5 {
            m.push(&vec![0.1; 20], false, 0, 70.0);
        }
        for step in 0..1100 {
            m.push(&vec![0.1; 20], false, 0, 100.0 + step as f64 * 10.0);
            let mut out = vec![0.0f32; 20];
            m.pull_interleaved(&mut out);
        }
        assert_eq!(m.stats().underruns, 1);
        assert!(m.stats().target < grown);
        assert!((m.idle_ms(12_000.0) - (12_000.0 - 11_090.0)).abs() < 1e-6);
    }
}
