//! Round-trip time and host clock offset estimation (`PROTOCOL.md` §3.4).
//!
//! Matches `ClockSync` in `mac/Sources/DarpanCore/HostAddress.swift` and the web client:
//! RTT is smoothed via EWMA (0.7 / 0.3); host clock offset comes from the tightest RTT sample
//! and refreshes after 30 s.

#[derive(Debug, Clone)]
pub struct ClockSync {
    rtt: Option<f64>,
    /// Host monotonic µs minus local ms × 1000.
    offset_us: Option<f64>,
    rtt_min: f64,
    rtt_min_at: f64,
}

impl Default for ClockSync {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSync {
    pub const fn new() -> Self {
        Self {
            rtt: None,
            offset_us: None,
            rtt_min: f64::INFINITY,
            rtt_min_at: 0.0,
        }
    }

    pub fn rtt(&self) -> Option<f64> {
        self.rtt
    }

    pub fn offset_us(&self) -> Option<f64> {
        self.offset_us
    }

    /// Processes a `pong` (`c`: client send time ms, `s`: host monotonic µs) received at `now` ms.
    pub fn pong(&mut self, c: f64, s: f64, now: f64) {
        let r = now - c;
        if !(0.0..60_000.0).contains(&r) || !s.is_finite() || !c.is_finite() || !now.is_finite() {
            return;
        }
        self.rtt = Some(match self.rtt {
            Some(prev) => prev * 0.7 + r * 0.3,
            None => r,
        });
        if r <= self.rtt_min || now - self.rtt_min_at > 30_000.0 {
            self.rtt_min = r;
            self.rtt_min_at = now;
            self.offset_us = Some(s - (c + r / 2.0) * 1000.0);
        }
    }

    /// Estimates host capture (`capture_us`) → local display (`now` ms) latency in milliseconds.
    pub fn latency(&self, capture_us: u64, now: f64) -> Option<f64> {
        let o = self.offset_us?;
        Some((now * 1000.0 + o - capture_us as f64) / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_sync_and_latency_matches_mac_vectors() {
        let mut c = ClockSync::new();
        assert_eq!(c.latency(1, 1.0), None);

        // Host clock = local + 5 s. Ping at 1000 ms, pong at 1020 ms.
        c.pong(1000.0, (1010.0 + 5000.0) * 1000.0, 1020.0);
        assert_eq!(c.rtt(), Some(20.0));
        assert_eq!(c.offset_us(), Some(5_000_000.0));
        assert_eq!(c.latency(6_000_000, 1030.0), Some(30.0));

        // Slower sample: RTT smoothed via EWMA, tightest offset kept.
        c.pong(2000.0, (2040.0 + 5000.0) * 1000.0, 2080.0);
        assert!((c.rtt().unwrap() - (20.0 * 0.7 + 80.0 * 0.3)).abs() < 1e-9);
        assert_eq!(c.offset_us(), Some(5_000_000.0));

        // After 30 s the newest sample refreshes the offset.
        c.pong(40_000.0, (40_005.0 + 5000.0) * 1000.0 + 700.0, 40_010.0);
        assert_eq!(c.offset_us(), Some(5_000_700.0));

        // Negative / absurd RTT ignored.
        c.pong(50_000.0, 1000.0, 49_000.0);
        assert_eq!(c.offset_us(), Some(5_000_700.0));
    }
}
