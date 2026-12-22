//! Sender-side flow control. Credits cover complete, ordered video packets.
//! Queuing decisions happen before encoding: a delta already produced is
//! always sent, even when it is larger than the budget.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{Adaptive, MOST_IN_FLIGHT, REFINE};
use otherdesk_proto::StreamLimit;

const FPS: [u32; 8] = [120, 90, 60, 50, 40, 30, 24, 15];
const MOTION: [u8; 5] = [18, 21, 24, 27, 30];
const RAMP: [u8; 2] = [18, 10];
const MS: Duration = Duration::from_millis(1);
const PAUSE: Duration = Duration::from_millis(500);

struct Packet {
    sent: Instant,
    bytes: usize,
    motion: bool,
    solo: bool,
    encode: Duration,
}

pub(super) struct Flow {
    requested: Adaptive,
    mode: Adaptive,
    cap: usize,
    // Older generations still own the first credits in the ordered stream.
    retired: usize,
    pending: VecDeque<Packet>,
    visible: bool,
    probe: Option<Instant>,
    floor: Option<Duration>,
    // Estimated time to move one byte, from packets sent with an empty queue.
    seconds_per_byte: Option<(Instant, f64)>,
    compression: usize,
    ceiling: u32,
    fps: u32,
    pacing: Option<StreamLimit>,
    congested: u8,
    slow: u8,
    pressure_since: Option<Instant>,
    good_since: Option<Instant>,
    last_change: Option<Instant>,
    last_motion: Option<Instant>,
    last_ack: Option<Instant>,
    // A rate chosen by number: drop pictures that don't fit, never lower it.
    fixed: bool,
}

impl Default for Flow {
    fn default() -> Self {
        Self::new(Adaptive::Off, 2, 60)
    }
}

impl Flow {
    pub(super) fn new(mode: Adaptive, limit: u8, ceiling: u32) -> Self {
        let ceiling = ceiling.clamp(1, FPS[0]);
        Self {
            requested: mode,
            mode,
            cap: limit.clamp(1, MOST_IN_FLIGHT) as usize,
            retired: 0,
            pending: VecDeque::new(),
            visible: true,
            probe: Some(Instant::now()),
            floor: None,
            seconds_per_byte: None,
            compression: 0,
            ceiling,
            fps: ceiling,
            pacing: None,
            congested: 0,
            slow: 0,
            pressure_since: None,
            good_since: None,
            last_change: None,
            last_motion: None,
            last_ack: None,
            fixed: false,
        }
    }

    /// Keep the ceiling: pressure drops pictures (no credit, a full
    /// queue) and can lower detail, but never the rate.
    pub(super) fn keep_rate(mut self, fixed: bool) -> Self {
        self.fixed = fixed;
        self
    }

    pub(super) fn visible(&mut self, visible: bool, now: Instant) {
        if self.visible != visible {
            self.new_generation();
            self.visible = visible;
        }
        // The first reply to ScreenReady precedes any decoding.
        if let Some(sent) = self.probe.take() {
            self.floor = Some(now.saturating_duration_since(sent));
        }
    }

    pub(super) fn sent(&mut self, sent: Instant, bytes: usize, motion: bool, encode: Duration) {
        self.expire(sent);
        let motion = motion && self.visible && self.mode != Adaptive::Off;
        if motion {
            self.last_motion = Some(sent);
        }
        self.pending.push_back(Packet { sent, bytes, motion, solo: self.pending.is_empty(), encode });
    }

    pub(super) fn ack(&mut self, now: Instant, decode: Duration, busy: bool) {
        self.expire(now);
        if self.retired > 0 {
            self.retired -= 1;
            return;
        }
        let Some(packet) = self.pending.pop_front() else { return };
        let previous = self.last_ack.replace(now);
        if !packet.motion {
            return;
        }
        self.last_motion = Some(now);
        if self.last_change.is_some_and(|changed| packet.sent < changed) {
            return;
        }
        let gap = self.period();
        // The viewer measures from arrival, including time behind another
        // decode. Subtract it all from the RTT, but don't count the same
        // processing interval twice when ordered ACKs catch up in a burst.
        let work = previous.map_or(decode, |last| decode.min(now.duration_since(last)));
        let threshold = gap + (gap / 8).min(2 * MS);
        let overload = busy || packet.encode.max(decode) > threshold;
        let slow = busy || packet.encode.max(work) > threshold;
        let elapsed = now.saturating_duration_since(packet.sent);
        let net = elapsed.saturating_sub(decode);
        let base = self.floor.map_or(net, |d| d.min(net));
        let extra = net - base;
        // A busy viewer can delay ACKs even after subtracting decode time.
        // Don't learn bandwidth or sacrifice detail from that backlog.
        let queued = !overload && extra > gap.max(10 * MS);
        self.slow = if slow { self.slow.saturating_add(1) } else { 0 };
        self.congested = if queued { self.congested.saturating_add(1) } else { 0 };
        let streak = self.slow.max(self.congested);
        if streak == 1 {
            self.pressure_since = Some(now);
        }
        if !overload {
            self.floor = Some(base);
            if packet.solo && packet.bytes >= 8192 && self.congested != 1 {
                let sample = extra.as_secs_f64() / packet.bytes as f64;
                let rate = self.seconds_per_byte.map_or(sample, |(_, old)| old * 0.75 + sample * 0.25);
                self.seconds_per_byte = Some((now, rate));
            }
        }
        // Require headroom for the *next* step for the whole recovery
        // window. One cheap frame cannot lift an unsustainable rate.
        let faster = FPS.iter().rev().copied().find(|&n| n > self.fps).unwrap_or(self.ceiling).min(self.ceiling);
        let target = if self.compression > 0 { gap } else { Duration::from_secs(1) / faster };
        if overload || packet.encode.max(decode) > target || extra > target.max(10 * MS) * 3 / 4 {
            self.good_since = None;
        } else {
            self.good_since.get_or_insert(now);
        }
        if self.last_change.is_some_and(|last| now.duration_since(last) < 220 * MS) {
            return;
        }
        let old = (self.compression, self.fps);
        // One stall can delay all three ACKs. Confirm queue pressure on a
        // new picture; distinct per-frame encode/decode costs stand alone.
        let fresh = self.pressure_since.is_some_and(|start| packet.sent >= start);
        if streak >= 3 && (fresh || (slow && !busy)) {
            if self.congested >= 3 && self.mode == Adaptive::Motion && self.compression + 1 < MOTION.len() {
                self.compression += 1;
            } else if !self.fixed
                && let Some(&slower) = FPS.iter().find(|&&n| n < self.fps)
            {
                self.fps = slower;
                self.pacing = Some(if busy {
                    StreamLimit::Display
                } else if !overload {
                    StreamLimit::Network
                } else if packet.encode > work {
                    StreamLimit::Encoder
                } else {
                    StreamLimit::Decoder
                });
            }
        } else if self.good_since.is_some_and(|t| now.duration_since(t) >= 1200 * MS) {
            if self.compression > 0 {
                self.compression -= 1;
            } else {
                self.fps = faster;
                if faster == self.ceiling {
                    self.pacing = None;
                }
            }
        }
        if old != (self.compression, self.fps) {
            self.last_change = Some(now);
            self.reset_samples();
        }
    }

    fn reset_samples(&mut self) {
        self.slow = 0;
        self.congested = 0;
        self.pressure_since = None;
        self.good_since = None;
    }

    /// A QP refusal belongs to the old encoder, not to the viewer. Pauses
    /// and visibility changes on the same encoder must keep that refusal.
    pub(super) fn new_encoder(&mut self) {
        self.mode = self.requested;
        self.new_generation();
    }

    /// A different capture or encoder can have the same negotiated rate.
    /// Retain only the credit debt, not old byte costs or ACK intervals.
    pub(super) fn new_generation(&mut self) {
        self.retired += self.pending.len();
        self.pending.clear();
        self.probe = None;
        self.last_motion = None;
        self.last_ack = None;
        self.last_change = None;
        self.seconds_per_byte = None;
        self.floor = None;
        self.fps = self.ceiling;
        self.pacing = None;
        self.compression = 0;
        self.reset_samples();
    }

    fn expire(&mut self, now: Instant) {
        // Motion still on its way is a slow link, not a pause: forgetting
        // it would never let the link's pressure count.
        let moving = self.pending.iter().any(|p| p.motion);
        if !moving && self.last_motion.is_some_and(|last| now.duration_since(last) > PAUSE) {
            self.new_generation();
        } else if self.seconds_per_byte.is_some_and(|(at, _)| now.duration_since(at) > PAUSE) {
            // Overlapping packets can go a long time without another
            // isolated sample, even while motion continues.
            self.seconds_per_byte = None;
        }
    }

    /// The effective negotiated ceiling, including capture/display limits.
    pub(super) fn set_fps(&mut self, fps: u32) {
        let fps = fps.clamp(1, FPS[0]);
        if fps == self.ceiling {
            return;
        }
        self.ceiling = fps;
        // Auto can revise its processing budget without changing generation.
        // Keep link estimates, motion quality and any stricter pacing limit.
        if self.pacing.is_none() || self.fps > fps {
            self.fps = fps;
            self.pacing = None;
            self.reset_samples();
        }
    }

    pub(super) fn in_flight(&self) -> u8 {
        (self.retired + self.pending.len()) as u8
    }

    pub(super) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(super) fn limited_by(&self) -> Option<StreamLimit> {
        if !self.visible {
            Some(StreamLimit::Hidden)
        } else {
            self.pacing.or((self.compression > 0).then_some(StreamLimit::Network))
        }
    }

    pub(super) fn period(&self) -> Duration {
        Duration::from_secs(1) / if self.visible { self.fps } else { 2 }
    }

    pub(super) fn waiting(&mut self, now: Instant) -> bool {
        self.expire(now);
        if self.retired + self.pending.len() >= self.cap {
            return true;
        }
        let Some(first) = self.pending.front() else { return false };
        if self.mode == Adaptive::Off {
            return false;
        }
        // Bytes drain while a credit is outstanding. Waiting for a full
        // round trip on every large packet can make the *next* delta grow.
        let age = now.saturating_duration_since(first.sent);
        let rate = self.seconds_per_byte.map_or(0., |(_, rate)| rate);
        let budget = self.period().clamp(10 * MS, 24 * MS);
        let late = self
            .floor
            .is_some_and(|base| age.saturating_sub(base + 2 * budget).as_secs_f64() > rate * first.bytes as f64);
        // An idle wire between packets can't pay for a later packet.
        let mut drain = 0f64;
        for p in &self.pending {
            drain = drain.max(p.sent.duration_since(first.sent).as_secs_f64()) + rate * p.bytes as f64;
        }
        late || drain - age.as_secs_f64() > budget.as_secs_f64()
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
                // At a fixed rate a repeated picture is usually in flight.
                || ((self.in_flight() == 0 || self.fixed)
                    && quiet >= if self.compression == 0 { 85 * MS } else { 160 * MS }))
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
        let mut f = Flow::new(Adaptive::Motion, 2, 60);
        let now = run(&mut f, Instant::now(), 8, 100, 8);
        let now = run(&mut f, now, 1, 350, 8);
        run(&mut f, now, 8, 100, 8);
        assert_eq!(f.motion_qp(), Some(18));
        assert_eq!(f.period(), Duration::from_secs(1) / 60);
    }

    #[test]
    fn one_stall_affecting_every_outstanding_credit_is_not_sustained_pressure() {
        for decode in [false, true] {
            let mut f = Flow::new(Adaptive::Motion, 3, 120);
            let now = run(&mut f, Instant::now(), 1, 2, 1);
            for i in 0..3 {
                f.sent(now + 9 * i * MS, 100_000, true, MS);
            }
            for i in 0..3 {
                let cost = if decode { (41 - 8 * i) * MS } else { MS };
                f.ack(now + (43 + i) * MS, cost, false);
            }
            run(&mut f, now + 46 * MS, 3, 2, 1);
            assert_eq!(f.limited_by(), None);
            assert_eq!(f.period(), Duration::from_secs(1) / 120);
        }
    }

    #[test]
    fn distinct_processing_costs_do_not_need_a_second_round_trip() {
        for reason in [StreamLimit::Encoder, StreamLimit::Decoder] {
            let mut f = Flow::new(Adaptive::Motion, 3, 120);
            let now = Instant::now();
            for i in 0..3 {
                let encode = if reason == StreamLimit::Encoder { 15 * MS } else { MS };
                f.sent(now + 16 * i * MS, 100_000, true, encode);
            }
            for i in 0..3 {
                let decode = if reason == StreamLimit::Decoder { 15 * MS } else { MS };
                f.ack(now + (100 + 16 * i) * MS, decode, false);
            }
            assert_eq!(f.period(), Duration::from_secs(1) / 90);
            assert_eq!(f.limited_by(), Some(reason));
            assert_eq!(f.motion_qp(), Some(18));
        }
    }

    #[test]
    fn sustained_network_pressure_slows_even_one_credit_and_a_full_pipeline() {
        for credits in [1, 3] {
            let mut f = Flow::new(Adaptive::Detail, credits, 120);
            let mut now = run(&mut f, Instant::now(), 1, 2, 1);
            for _ in 0..3 {
                for _ in 0..credits {
                    assert!(!f.waiting(now));
                    f.sent(now, 100, true, MS);
                    now += 9 * MS;
                }
                assert!(f.waiting(now));
                now += 35 * MS;
                for _ in 0..credits {
                    f.ack(now, MS, false);
                    now += MS;
                }
            }
            assert!(f.period() > Duration::from_secs(1) / 120);
            assert_eq!(f.limited_by(), Some(StreamLimit::Network));
        }
    }

    #[test]
    fn a_fixed_rate_drops_pictures_but_never_lowers_the_rate() {
        let gap = Duration::from_secs(1) / 120;
        let pressed = |fixed: bool| {
            let mut f = Flow::new(Adaptive::Detail, 2, 120).keep_rate(fixed);
            // Decodes too slow for 120, then a congested link.
            let mut now = run(&mut f, Instant::now(), 30, 4, 20);
            for _ in 0..4 {
                for _ in 0..2 {
                    f.sent(now, 100, true, MS);
                    now += 9 * MS;
                }
                // No credit left: the next picture waits (is dropped).
                assert!(f.waiting(now));
                now += 35 * MS;
                for _ in 0..2 {
                    f.ack(now, MS, false);
                    now += MS;
                }
            }
            f.period()
        };
        assert_eq!(pressed(true), gap);
        assert!(pressed(false) > gap);
    }

    #[test]
    fn a_fixed_rate_refines_with_a_repeated_picture_in_flight() {
        let now = Instant::now();
        for (fixed, refines) in [(true, true), (false, false)] {
            let mut f = Flow::new(Adaptive::Detail, 2, 120).keep_rate(fixed);
            f.sent(now, 300, false, MS);
            assert_eq!(f.can_refine(100 * MS), refines);
            assert!(!f.can_refine(10 * MS));
        }
    }

    #[test]
    fn queue_budget_counts_only_time_on_the_wire_and_expires_without_fresh_samples() {
        let mut f = Flow::new(Adaptive::Detail, u8::MAX, 120);
        let mut now = Instant::now();
        // Learn a 100 ms path, plus 8 ms to transmit 100 kB.
        f.sent(now, 100, true, MS);
        now += 101 * MS;
        f.ack(now, MS, false);
        now = run(&mut f, now, 1, 108, 1);
        f.sent(now, 100, true, MS);
        now += 30 * MS;
        assert!(!f.waiting(now));
        f.sent(now, 200_000, true, MS);
        assert!(f.waiting(now), "the earlier idle time cannot drain this packet");
        now += 10 * MS;
        assert!(!f.waiting(now), "the full RTT should not be charged per packet");
        f.sent(now, 100, true, MS);
        assert!(f.waiting(now), "the maximum credit count still applies");
        for delay in [61, 107, 108] {
            f.ack(now + delay * MS, MS, false);
        }
        now += 108 * MS;
        for _ in 0..6 {
            f.sent(now, 100, true, MS);
            now += 101 * MS;
            f.ack(now, MS, false);
        }
        f.sent(now, 200_000, true, MS);
        assert!(!f.waiting(now), "old throughput no longer predicts this burst");
        assert!(f.waiting(now + 150 * MS), "a late ACK should stop further queueing");
    }

    #[test]
    fn a_burst_that_fits_at_sixty_can_exceed_the_high_rate_budget() {
        for fps in [30, 60, 90, 120] {
            let mut f = Flow::new(Adaptive::Motion, 2, fps);
            let now = run(&mut f, Instant::now(), 1, 60, 4);
            run(&mut f, now, 3, 74, 4);
            assert_eq!(f.limited_by(), (fps > 60).then_some(StreamLimit::Network));
            assert_eq!(f.motion_qp(), Some(if fps > 60 { 21 } else { 18 }));
            assert_eq!(f.period(), Duration::from_secs(1) / fps);
        }
    }

    #[test]
    fn network_pressure_bounds_bytes_and_recovers_gradually() {
        let mut f = Flow::new(Adaptive::Motion, 2, 60);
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
        assert_eq!(f.period(), Duration::from_secs(1) / 60);
        assert_eq!(f.limited_by(), None);
    }

    #[test]
    fn default_auto_keeps_best_quantizers_even_when_the_link_is_slow() {
        let mut f = Flow::new(Adaptive::Detail, 2, 60);
        let now = run(&mut f, Instant::now(), 1, 4, 5);
        run(&mut f, now, 30, 120, 8);
        assert_eq!(f.motion_qp(), Some(18));
        assert_eq!(f.refine_qp(1), Some(4));
        assert!(f.period() > Duration::from_secs(1) / 60);
        assert_eq!(f.limited_by(), Some(StreamLimit::Network));
    }

    #[test]
    fn an_encoder_refusing_motion_changes_falls_back_to_pacing() {
        let mut f = Flow::new(Adaptive::Motion, 2, 60);
        let now = run(&mut f, Instant::now(), 1, 5, 8);
        let now = run(&mut f, now, 15, 90, 8);
        assert_ne!(f.motion_qp(), Some(18));
        f.fixed_quality();
        run(&mut f, now, 15, 90, 8);
        assert_eq!(f.motion_qp(), Some(18));
        assert!(f.period() > 17 * MS);
        f.new_generation();
        assert_eq!(f.mode, Adaptive::Detail);
        f.new_encoder();
        let now = run(&mut f, Instant::now(), 1, 5, 8);
        run(&mut f, now, 15, 90, 8);
        assert_ne!(f.motion_qp(), Some(18));
    }

    #[test]
    fn cpu_and_manual_modes_preserve_detail_and_credits() {
        for auto in [false, true] {
            let mut f = Flow::new(if auto { Adaptive::Detail } else { Adaptive::Off }, 2, 60);
            let now = run(&mut f, Instant::now(), 30, 5, 40);
            assert_eq!(f.motion_qp(), auto.then_some(18));
            assert_eq!(f.period() > 17 * MS, auto);
            f.ack(now, MS, false);
            f.sent(now, 10, false, MS);
            assert!(!f.waiting(now));
            f.sent(now, 10, false, MS);
            assert!(f.waiting(now));
            f.visible(false, now);
            assert!(!f.can_refine(500 * MS));
            assert_eq!(f.period(), 500 * MS);
        }
    }

    #[test]
    fn load_and_recovery_use_the_negotiated_ceiling_even_between_steps() {
        for (fps, slower) in [(30, 24), (60, 50), (75, 60), (90, 60), (120, 90)] {
            let mut f = Flow::new(Adaptive::Detail, 2, fps);
            let gap = Duration::from_secs(1) / fps;
            assert_eq!(f.period(), gap);
            let now = run(&mut f, Instant::now(), 3, 4, gap.as_millis() as u32 + 4);
            assert_eq!(f.period(), Duration::from_secs(1) / slower);
            let now = run(&mut f, now, 50, 10, 4);
            assert_eq!(f.period(), Duration::from_secs(1) / slower);
            run(&mut f, now, 300, 10, 4);
            assert_eq!(f.period(), gap);
            assert_eq!(f.limited_by(), None);
        }
    }

    #[test]
    fn processing_backlog_is_not_network_congestion() {
        for (encode, decode, busy, reason) in [
            (22, 3, false, StreamLimit::Encoder),
            (3, 22, false, StreamLimit::Decoder),
            (3, 3, true, StreamLimit::Display),
        ] {
            let mut f = Flow::new(Adaptive::Motion, 2, 120);
            let mut now = run(&mut f, Instant::now(), 1, 5, 3);
            for _ in 0..3 {
                f.sent(now, 100_000, true, encode * MS);
                now += (180 + decode) * MS;
                f.ack(now, decode * MS, busy);
            }
            assert_eq!(f.period(), Duration::from_secs(1) / 90);
            assert_eq!(f.limited_by(), Some(reason));
            assert_eq!(f.motion_qp(), Some(18));
            f.sent(now, 200_000, true, MS);
            assert!(!f.waiting(now));
        }
    }

    #[test]
    fn isolated_fast_frames_do_not_trigger_a_recovery_cycle() {
        let mut f = Flow::new(Adaptive::Detail, 1, 120);
        let mut now = run(&mut f, Instant::now(), 3, 5, 10);
        for _ in 0..3 {
            now = run(&mut f, now, 100, 5, 10);
            now = run(&mut f, now, 1, 5, 3);
            assert_eq!(f.period(), Duration::from_secs(1) / 90);
        }
    }

    /// A screen in motion over a link of `mbps` for `seconds`: a picture is
    /// 200 kB at the finest motion quantizer and half that every 6 steps,
    /// as video roughly is. Returns when it ends, the longest delay of a
    /// picture in the last half and the quantizer then.
    fn on_a_link(f: &mut Flow, start: Instant, mbps: f64, seconds: u32) -> (Instant, Duration, u8) {
        let trip = 20 * MS;
        let (mut now, mut wire) = (start, start);
        let mut acks = VecDeque::new();
        let mut next = start;
        let mut delivered = Vec::new();
        let end = start + Duration::from_secs(seconds.into());
        while now < end {
            while acks.front().is_some_and(|&at| at <= now) {
                f.ack(acks.pop_front().unwrap(), MS, false);
            }
            if now >= next && !f.waiting(now) {
                let qp = f.motion_qp().unwrap();
                let bytes = (200_000. * 0.5f64.powf(f64::from(qp - 18) / 6.)) as usize;
                f.sent(now, bytes, true, MS);
                wire = wire.max(now) + Duration::from_secs_f64(bytes as f64 * 8e-6 / mbps);
                acks.push_back(wire + trip + MS);
                delivered.push((now, wire + trip / 2));
                next = now + f.period();
            }
            now += MS;
        }
        for at in acks {
            f.ack(at, MS, false);
            now = now.max(at);
        }
        let last: Vec<_> = delivered.into_iter().filter(|(_, at)| *at >= start + (end - start) / 2).collect();
        let slowest = last.iter().map(|(sent, at)| *at - *sent).max().unwrap();
        (now, slowest, f.motion_qp().unwrap())
    }

    #[test]
    fn pictures_slower_than_a_pause_still_lower_the_detail_and_a_better_link_restores_it() {
        // 400 ms a picture at first, then 800 ms and 1.6 s.
        for mbps in [4., 2., 1.] {
            let mut f = Flow::new(Adaptive::Motion, 2, 60);
            // Not the time these lines take, long on a busy computer.
            let start = f.probe.unwrap();
            f.visible(true, start + 20 * MS);
            let (now, _, qp) = on_a_link(&mut f, start, mbps, 30);
            assert_eq!(qp, 30, "{mbps} Mbit/s kept the detail it can't carry");
            assert_eq!(f.limited_by(), Some(StreamLimit::Network));
            let (_, slowest, qp) = on_a_link(&mut f, now, 1000., 20);
            assert_eq!(qp, 18, "{mbps} Mbit/s: the detail didn't come back");
            assert!(slowest < 30 * MS, "{slowest:?}");
        }
    }

    #[test]
    fn a_lone_stall_longer_than_a_pause_costs_nothing_and_queues_nothing() {
        let mut f = Flow::new(Adaptive::Motion, 2, 60);
        let mut now = run(&mut f, Instant::now(), 20, 5, 4);
        f.sent(now, 100_000, true, MS);
        for _ in 0..90 {
            now += 10 * MS;
            assert!(now - f.pending[0].sent < 40 * MS || f.waiting(now), "another picture sent into a stalled link");
        }
        f.ack(now, 4 * MS, false);
        run(&mut f, now, 20, 5, 4);
        assert_eq!((f.motion_qp(), f.limited_by()), (Some(18), None));
        assert_eq!(f.period(), Duration::from_secs(1) / 60);
    }

    #[test]
    fn pauses_forget_costs_and_queue_estimates_but_never_return_credits() {
        for hide in [false, true] {
            let mut f = Flow::new(Adaptive::Motion, 2, 90);
            let now = run(&mut f, Instant::now(), 1, 5, 4);
            let now = run(&mut f, now, 15, 90, 4);
            assert_eq!(f.limited_by(), Some(StreamLimit::Network));
            assert!(f.period() > Duration::from_secs(1) / 90);
            f.sent(now, 200_000, true, MS);
            assert!(f.waiting(now));
            let resume = if hide {
                f.visible(false, now);
                assert!(!f.is_visible());
                assert_eq!(f.limited_by(), Some(StreamLimit::Hidden));
                f.visible(true, now + 50 * MS);
                now + 50 * MS
            } else {
                assert!(f.waiting(now + 2 * PAUSE), "a picture on its way isn't a pause");
                f.ack(now + 2 * PAUSE, 3 * MS, false);
                assert!(f.period() > Duration::from_secs(1) / 90);
                now + 4 * PAUSE
            };
            let debt = u8::from(hide);
            assert!(!f.waiting(resume));
            assert!(f.is_visible());
            assert_eq!(f.period(), Duration::from_secs(1) / 90);
            assert_eq!(f.motion_qp(), Some(18));
            f.sent(resume, 100_000, true, MS);
            assert_eq!(f.in_flight(), 1 + debt);
            assert_eq!(f.waiting(resume), hide);
            if hide {
                f.ack(resume + MS, MS, true);
            }
            assert_eq!(f.in_flight(), 1);
            f.ack(resume + 120 * MS, 3 * MS, false);
            run(&mut f, resume + 120 * MS, 10, 117, 3);
            assert_eq!(f.limited_by(), None);
            assert_eq!(f.in_flight(), 0);
        }
    }

    #[test]
    fn new_generations_keep_ordered_credit_debt_but_not_old_measurements() {
        let mut f = Flow::new(Adaptive::Motion, 3, 90);
        let now = run(&mut f, Instant::now(), 1, 5, 4);
        let now = run(&mut f, now, 15, 90, 4);
        f.sent(now, 200_000, true, MS);
        assert!(f.waiting(now));
        assert!(f.period() > Duration::from_secs(1) / 90);
        assert!(f.motion_qp().unwrap() > 18);

        f.new_generation();
        assert_eq!(f.period(), Duration::from_secs(1) / 90);
        assert_eq!(f.motion_qp(), Some(18));
        assert_eq!(f.limited_by(), None);
        assert!(!f.waiting(now));
        assert!(!f.can_refine(200 * MS));
        f.sent(now, 100_000, true, MS);
        f.new_generation();
        f.sent(now, 100_000, true, MS);
        assert_eq!(f.in_flight(), 3);
        assert!(f.waiting(now));

        f.ack(now + 18 * MS, MS, true);
        assert_eq!(f.in_flight(), 2);
        assert!(!f.waiting(now + 18 * MS));
        f.ack(now + 19 * MS, MS, true);
        assert_eq!(f.in_flight(), 1);
        // The old ACK one millisecond ago must not clip this generation's
        // first decode sample or impose the old adjustment cooldown.
        f.ack(now + 20 * MS, 15 * MS, false);
        let now = run(&mut f, now + 20 * MS, 1, 5, 15);
        assert_eq!(f.limited_by(), None);
        run(&mut f, now, 1, 5, 15);
        assert_eq!(f.limited_by(), Some(StreamLimit::Decoder));
        assert_eq!(f.in_flight(), 0);
    }

    #[test]
    fn hidden_restart_and_a_late_ack_preserve_the_single_credit_and_ceiling() {
        let mut f = Flow::new(Adaptive::Detail, 1, 120);
        let now = Instant::now();
        f.set_fps(75);
        f.visible(false, now);
        f.sent(now, 100, true, MS);
        f.new_generation();
        assert_eq!(f.limited_by(), Some(StreamLimit::Hidden));
        assert_eq!(f.period(), 500 * MS);
        f.visible(true, now);
        assert_eq!(f.period(), Duration::from_secs(1) / 75);
        assert!(f.waiting(now));
        f.ack(now + MS, MS, false);
        assert!(!f.waiting(now + MS));
        f.sent(now + MS, 100, true, MS);
        f.ack(now + 2 * PAUSE, MS, true);
        assert_eq!(f.in_flight(), 0);
        assert_eq!(f.limited_by(), None);
    }

    #[test]
    fn auto_budget_updates_are_not_generation_boundaries() {
        let mut f = Flow::new(Adaptive::Motion, 2, 120);
        let now = run(&mut f, Instant::now(), 1, 5, 4);
        let now = run(&mut f, now, 15, 90, 4);
        let limited = f.period();
        assert_eq!(limited, Duration::from_secs(1) / 90);
        f.sent(now, 200_000, true, MS);
        for fps in [120, 90, 120] {
            f.set_fps(fps);
            assert_eq!(f.period(), limited);
            assert_eq!(f.motion_qp(), Some(30));
            assert!(f.waiting(now));
        }
        f.ack(now + 10 * MS, MS, false);
        run(&mut f, now + 10 * MS, 1000, 5, 4);
        assert_eq!(f.period(), Duration::from_secs(1) / 120);
        assert_eq!(f.limited_by(), None);
    }

    #[test]
    fn changing_the_effective_ceiling_keeps_hidden_and_manual_limits() {
        let mut f = Flow::new(Adaptive::Off, 0, 60);
        let mut now = Instant::now();
        for fps in [120, 90, 60, 30] {
            f.visible(false, now);
            f.set_fps(fps);
            assert_eq!(f.period(), 500 * MS);
            f.sent(now, 100_000, true, MS);
            assert!(f.waiting(now));
            f.visible(true, now);
            f.ack(now, MS, true);
            now = run(&mut f, now, 20, 110, 40);
            assert_eq!(f.period(), Duration::from_secs(1) / fps);
            assert_eq!(f.limited_by(), None);
        }
    }
}
