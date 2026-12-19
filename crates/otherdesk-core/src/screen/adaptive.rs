//! Sender-side flow control. Credits cover complete, ordered video packets.
//! Queuing decisions happen before encoding: a delta already produced is
//! always sent, even when it is larger than the budget.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{Adaptive, MOST_IN_FLIGHT, REFINE};

const FPS: [u32; 6] = [60, 50, 40, 30, 24, 15];
const MOTION: [u8; 5] = [18, 21, 24, 27, 30];
const RAMP: [u8; 2] = [18, 10];
const MS: Duration = Duration::from_millis(1);

struct Packet {
    sent: Instant,
    bytes: usize,
    motion: bool,
    solo: bool,
    encode: Duration,
}

pub(super) struct Flow {
    mode: Adaptive,
    cap: usize,
    pending: VecDeque<Packet>,
    visible: bool,
    probe: Option<Instant>,
    floor: Option<Duration>,
    // Estimated time to move one byte, from packets sent with an empty queue.
    seconds_per_byte: Option<f64>,
    compression: usize,
    cadence: usize,
    congested: u8,
    slow: u8,
    good_since: Option<Instant>,
    last_change: Option<Instant>,
    last_motion: Option<Instant>,
}

impl Default for Flow {
    fn default() -> Self {
        Self::new(Adaptive::Off, 2)
    }
}

impl Flow {
    pub(super) fn new(mode: Adaptive, limit: u8) -> Self {
        Self {
            mode,
            cap: limit.clamp(1, MOST_IN_FLIGHT) as usize,
            pending: VecDeque::new(),
            visible: true,
            probe: Some(Instant::now()),
            floor: None,
            seconds_per_byte: None,
            compression: 0,
            cadence: 0,
            congested: 0,
            slow: 0,
            good_since: None,
            last_change: None,
            last_motion: None,
        }
    }

    pub(super) fn visible(&mut self, visible: bool, now: Instant) {
        // The first reply to ScreenReady precedes any decoding.
        if let Some(sent) = self.probe.take() {
            self.floor = Some(now.saturating_duration_since(sent));
        }
        self.visible = visible;
    }

    pub(super) fn sent(&mut self, sent: Instant, bytes: usize, motion: bool, encode: Duration) {
        self.pending.push_back(Packet { sent, bytes, motion, solo: self.pending.is_empty(), encode });
    }

    pub(super) fn ack(&mut self, now: Instant, decode: Duration, busy: bool) {
        let Some(packet) = self.pending.pop_front() else { return };
        if self.mode == Adaptive::Off || !self.visible || !packet.motion {
            return;
        }
        let elapsed = now.saturating_duration_since(packet.sent);
        let net = elapsed.saturating_sub(decode.min(elapsed));
        let base = self.floor.map_or(net, |d| d.min(net));
        self.floor = Some(base);
        let extra = net - base;
        if packet.solo && packet.bytes >= 8192 {
            let sample = extra.as_secs_f64() / packet.bytes as f64;
            self.seconds_per_byte = Some(self.seconds_per_byte.map_or(sample, |old| old * 0.75 + sample * 0.25));
        }
        // A long pause is not evidence of sustained trouble or recovery.
        if self.last_motion.is_none_or(|last| now.duration_since(last) > 500 * MS) {
            self.reset_samples();
        }
        self.last_motion = Some(now);
        let gap = self.period(60);
        let overload = busy || packet.encode.max(decode) > gap + 2 * MS;
        let queued = extra > gap.max(22 * MS);
        self.slow = if overload { self.slow.saturating_add(1) } else { 0 };
        self.congested = if queued { self.congested.saturating_add(1) } else { 0 };
        if overload || extra > gap.max(22 * MS) * 3 / 4 {
            self.good_since = None;
        } else {
            self.good_since.get_or_insert(now);
        }
        if self.last_change.is_some_and(|last| now.duration_since(last) < 220 * MS) {
            return;
        }
        let old = (self.compression, self.cadence);
        if self.congested >= 3 || extra > 140 * MS {
            if self.mode == Adaptive::Motion && self.compression + 1 < MOTION.len() {
                self.compression += 1;
            } else {
                self.cadence = (self.cadence + 1).min(FPS.len() - 1);
            }
        } else if self.slow >= 3 {
            // A slow decoder alone should not cost text detail.
            self.cadence = (self.cadence + 1).min(FPS.len() - 1);
        } else if self.good_since.is_some_and(|t| now.duration_since(t) >= 1200 * MS) {
            if self.compression > 0 {
                self.compression -= 1;
            } else if self.cadence > 0 && packet.encode.max(decode) <= Duration::from_secs(1) / FPS[self.cadence - 1] {
                self.cadence -= 1;
            }
        }
        if old != (self.compression, self.cadence) {
            self.last_change = Some(now);
            self.reset_samples();
        }
    }

    fn reset_samples(&mut self) {
        self.slow = 0;
        self.congested = 0;
        self.good_since = None;
    }

    pub(super) fn period(&self, fps: u32) -> Duration {
        let limit = if !self.visible { 2 } else { fps.min(FPS[self.cadence]) };
        Duration::from_secs(1) / limit
    }

    pub(super) fn waiting(&self, now: Instant) -> bool {
        if self.pending.len() >= self.cap {
            return true;
        }
        let Some(first) = self.pending.front() else { return false };
        if self.mode == Adaptive::Off {
            return false;
        }
        let bytes: usize = self.pending.iter().map(|p| p.bytes).sum();
        // Bytes drain while a credit is outstanding. Waiting for a full
        // round trip on every large packet can make the *next* delta grow.
        let age = now.saturating_duration_since(first.sent);
        let transfer = self.seconds_per_byte.unwrap_or(0.) * bytes as f64;
        let late = self.floor.is_some_and(|base| age.saturating_sub(base + 48 * MS).as_secs_f64() > transfer);
        late || transfer - age.as_secs_f64() > 0.024
    }

    pub(super) fn fixed_quality(&mut self) {
        if self.mode == Adaptive::Motion {
            self.mode = Adaptive::Detail;
            self.compression = 0;
        }
    }

    pub(super) fn motion_qp(&self) -> Option<u8> {
        (self.mode != Adaptive::Off).then_some(MOTION[self.compression])
    }

    // Reserve the final three passes at exactly Best's still QP. When the
    // link is strained, ease into the refinement to avoid a single spike.
    pub(super) fn passes(&self) -> u32 {
        REFINE + if self.compression > 0 { RAMP.len() as u32 } else { 0 }
    }

    pub(super) fn refine_qp(&self, left: u32) -> Option<u8> {
        if self.mode == Adaptive::Off {
            return None;
        }
        Some(if left > REFINE { RAMP[(REFINE + RAMP.len() as u32 - left) as usize] } else { 4 })
    }

    pub(super) fn can_refine(&self, quiet: Duration) -> bool {
        self.visible
            && (self.mode == Adaptive::Off
                || (self.pending.is_empty() && quiet >= if self.compression == 0 { 85 * MS } else { 160 * MS }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(flow: &mut Flow, start: Instant, count: u32, net: u32, decode: u32) -> Instant {
        let mut now = start;
        for _ in 0..count {
            flow.sent(now, 100_000, true, 3 * MS);
            now += (net + decode) * MS;
            flow.ack(now, decode * MS, false);
        }
        now
    }

    #[test]
    fn stable_long_path_and_a_single_spike_do_not_reduce_quality() {
        let mut f = Flow::new(Adaptive::Motion, 2);
        let now = run(&mut f, Instant::now(), 8, 100, 8);
        let now = run(&mut f, now, 1, 150, 8);
        run(&mut f, now, 8, 100, 8);
        assert_eq!(f.motion_qp(), Some(18));
        assert_eq!(f.period(60), Duration::from_secs(1) / 60);
    }

    #[test]
    fn network_pressure_bounds_bytes_and_recovers_gradually() {
        let mut f = Flow::new(Adaptive::Motion, 2);
        let now = run(&mut f, Instant::now(), 1, 5, 8);
        let now = run(&mut f, now, 15, 90, 8);
        assert_eq!(f.motion_qp(), Some(30));
        f.sent(now, 200_000, true, 3 * MS);
        assert!(f.waiting(now));
        assert!(!f.can_refine(Duration::from_secs(1)));
        f.ack(now + 10 * MS, 3 * MS, false);
        assert!(f.can_refine(170 * MS));
        assert_eq!((1..=f.passes()).rev().map(|n| f.refine_qp(n).unwrap()).collect::<Vec<_>>(), [18, 10, 4, 4, 4]);
        let now = run(&mut f, now + 20 * MS, 100, 5, 8);
        assert_eq!(f.motion_qp(), Some(27));
        run(&mut f, now, 800, 5, 8);
        assert_eq!(f.motion_qp(), Some(18));
        assert_eq!(f.cadence, 0);
    }

    #[test]
    fn default_auto_keeps_best_quantizers_even_when_the_link_is_slow() {
        let mut f = Flow::new(Adaptive::Detail, 2);
        let now = run(&mut f, Instant::now(), 1, 4, 5);
        run(&mut f, now, 30, 120, 8);
        assert_eq!(f.motion_qp(), Some(18));
        assert_eq!(f.refine_qp(1), Some(4));
        assert!(f.period(60) > Duration::from_secs(1) / 60);
    }

    #[test]
    fn an_encoder_refusing_motion_changes_falls_back_to_pacing() {
        let mut f = Flow::new(Adaptive::Motion, 2);
        let now = run(&mut f, Instant::now(), 1, 5, 8);
        let now = run(&mut f, now, 15, 90, 8);
        assert_ne!(f.motion_qp(), Some(18));
        f.fixed_quality();
        run(&mut f, now, 15, 90, 8);
        assert_eq!(f.motion_qp(), Some(18));
        assert!(f.period(60) > 17 * MS);
    }

    #[test]
    fn cpu_and_manual_modes_preserve_detail_and_credits() {
        for auto in [false, true] {
            let mut f = Flow::new(if auto { Adaptive::Detail } else { Adaptive::Off }, 2);
            let now = run(&mut f, Instant::now(), 30, 5, 40);
            assert_eq!(f.motion_qp(), auto.then_some(18));
            assert_eq!(f.period(60) > 17 * MS, auto);
            f.ack(now, MS, false);
            f.sent(now, 10, false, MS);
            assert!(!f.waiting(now));
            f.sent(now, 10, false, MS);
            assert!(f.waiting(now));
            f.visible(false, now);
            assert!(!f.can_refine(500 * MS));
            assert_eq!(f.period(60), 500 * MS);
        }
    }
}
