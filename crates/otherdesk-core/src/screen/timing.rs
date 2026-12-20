use super::{Engine, FromWatcher, Samples, ScreenUpdate, StreamReport, ToWatcher, policy::Policy};
use crate::quality::STREAM_MEASURE_EVERY;
use otherdesk_proto::StreamLimit;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// A single sender waits on either a deadline or a change in viewer state.
/// Both backends latch a wake across the gap between unlocking and waiting.
pub(super) enum Wake {
    #[cfg(windows)]
    Precise(otherdesk_platform::FrameTimer),
    Portable(Mutex<bool>, Condvar),
}

impl Default for Wake {
    fn default() -> Self {
        #[cfg(windows)]
        if let Some(timer) = otherdesk_platform::FrameTimer::new() {
            return Self::Precise(timer);
        }
        Self::Portable(Mutex::new(false), Condvar::new())
    }
}

impl Wake {
    pub(super) fn notify_one(&self) {
        match self {
            #[cfg(windows)]
            Self::Precise(timer) => timer.notify(),
            Self::Portable(pending, ready) => {
                *pending.lock().unwrap_or_else(|e| e.into_inner()) = true;
                ready.notify_one();
            }
        }
    }

    #[cfg(all(test, windows))]
    pub(super) fn notify_all(&self) {
        self.notify_one();
    }

    pub(super) fn wait(&self, timeout: Duration) -> bool {
        match self {
            #[cfg(windows)]
            Self::Precise(timer) => timer.wait(timeout),
            Self::Portable(pending, ready) => {
                let guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                let (mut guard, _) =
                    ready.wait_timeout_while(guard, timeout, |p| !*p).unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *guard)
            }
        }
    }
}

/// The next slot stays on the same monotonic grid through scheduler jitter.
/// Missed slots expire; do not repay them with a burst.
pub(super) struct Pacer {
    next: Instant,
    visible: bool,
    drain: Option<Instant>,
    send_after: Instant,
}

impl Pacer {
    pub fn new(now: Instant) -> Self {
        Self { next: now, visible: true, drain: None, send_after: now }
    }

    #[cfg(test)]
    pub(super) fn deadline(&self) -> Instant {
        self.next
    }

    pub fn captured(&mut self, start: Instant, end: Instant, changed: bool, period: Duration) {
        // Copying a new picture is work in the current slot, not a late
        // start. A timeout or pointer-only wake still needs an anti-spin
        // deadline after the wait. Output spacing is enforced separately.
        self.advance(if changed { start } else { end }, period);
    }

    pub fn advance(&mut self, now: Instant, period: Duration) {
        let late = now.saturating_duration_since(self.next);
        let residual = Duration::from_nanos((late.as_nanos() % period.as_nanos()) as u64);
        self.next = now + (period - residual);
        if self.next - now < period / 2 {
            self.next += period;
        }
        self.drain = None;
    }

    /// Poll a delayed transform once during unused time in its original
    /// slot. Draining its output must not consume a second capture slot.
    pub fn buffered(&mut self, now: Instant) {
        self.drain = Some(now + Duration::from_millis(2));
    }

    /// Output spacing is independent of capture slots. If a delayed packet
    /// arrives just as the next picture is due, acquire and encode it on
    /// time; only wait if the new packet would go out in the same burst.
    pub fn before_send(&mut self, gap: Duration) -> Instant {
        let wait = self.send_after.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        let now = Instant::now();
        self.sent(now, gap);
        now
    }

    fn sent(&mut self, now: Instant, gap: Duration) {
        self.send_after = now + gap.min(Duration::from_millis(33)) / 2;
    }

    pub fn early_poll(&mut self, now: Instant) -> bool {
        self.drain.take().is_some() && now < self.next
    }

    /// Wait before acquiring a picture. ACKs, visibility changes and
    /// shutdown can wake us even during a long hidden-desktop interval.
    pub fn wait(&mut self, from: &FromWatcher) -> bool {
        let mut flow = from.flow();
        let now = Instant::now();
        if self.visible != flow.is_visible() {
            self.visible = flow.is_visible();
            self.next = now;
            self.send_after = now;
        }
        let wait = if flow.waiting(now) {
            // A full queue must receive credit. A byte budget can also
            // recover with time, so reconsider it within a frame.
            flow.period().min(Duration::from_millis(100))
        } else {
            let wake = self.drain.map_or(self.next, |t| t.min(self.next));
            wake.saturating_duration_since(now)
        };
        if wait.is_zero() {
            return false;
        }
        drop(flow);
        from.wake.wait(wait);
        true
    }
}

#[derive(Default)]
pub(super) struct SenderTimes {
    pub capture: Samples,
    pub source: Samples,
    pub conversion: Samples,
    pub encode: Samples,
    pub send: Samples,
    pub reported: Option<(Instant, Engine)>,
}

impl SenderTimes {
    pub fn report(
        &mut self,
        from: &FromWatcher,
        out: &ToWatcher,
        policy: &Policy,
        engine: Engine,
    ) -> crate::Result<()> {
        // A hardware transform can be Unknown until its first output. The
        // watcher must learn the resolved engine before decoding that packet.
        if self.reported.is_some_and(|(t, last)| last == engine && t.elapsed() < STREAM_MEASURE_EVERY) {
            return Ok(());
        }
        let (target, in_flight, limit) = {
            let flow = from.flow();
            let limit = flow.limited_by().or(if policy.effective() < policy.fps {
                Some(StreamLimit::Engine)
            } else {
                policy.limit
            });
            ((1.0 / flow.period().as_secs_f64()).round() as u32, flow.in_flight(), limit)
        };
        let report = StreamReport {
            encoder: engine,
            codec_fps: Some(policy.fps),
            target_fps: Some(target),
            in_flight,
            capture_p95: self.capture.micros(),
            source_interval_p95: self.source.micros(),
            conversion_p95: self.conversion.micros(),
            encode_p95: self.encode.micros(),
            send_p95: self.send.micros(),
            input_p95: from.injection.lock().unwrap_or_else(|e| e.into_inner()).micros(),
            fallback: policy.fallback,
            limited_by: limit,
        };
        out.put(&ScreenUpdate::Report(report))?;
        self.reported = Some((Instant::now(), engine));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn wakes() -> [Wake; 2] {
        [Wake::default(), Wake::Portable(Mutex::new(false), Condvar::new())]
    }

    #[test]
    fn notifications_latch_once_and_rearming_honors_the_drain_timeout() {
        for wake in wakes() {
            wake.notify_one();
            wake.notify_one();
            assert!(wake.wait(Duration::from_secs(1)));
            assert!(!wake.wait(Duration::ZERO));
            let start = Instant::now();
            assert!(!wake.wait(Duration::from_millis(2)));
            assert!(start.elapsed() >= Duration::from_millis(1));
        }
    }

    #[test]
    fn credit_and_shutdown_can_wake_the_sender_across_unlock() {
        for wake in wakes() {
            let from = FromWatcher { wake, ..Default::default() };
            let mut flow = from.flow();
            flow.sent(Instant::now(), 100, true, Duration::ZERO);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    from.flow().ack(Instant::now(), Duration::ZERO, false);
                    from.wake.notify_one();
                });
                drop(flow);
                assert!(from.wake.wait(Duration::from_secs(2)));
                assert_eq!(from.flow().in_flight(), 0);
            });
            from.done.store(true, Ordering::SeqCst);
            from.wake.notify_one();
            assert!(from.wake.wait(Duration::ZERO));
        }
    }

    #[test]
    fn monitor_wake_keeps_the_deadline_and_visibility_resets_it() {
        for wake in wakes() {
            let from = FromWatcher { wake, ..Default::default() };
            let start = Instant::now();
            let mut pace = Pacer::new(start);
            from.flow().visible(false, start);
            assert!(!pace.wait(&from));
            pace.advance(Instant::now(), from.flow().period());
            let hidden = pace.deadline();
            *from.monitor.lock().unwrap() = (Some(1), true);
            from.wake.notify_one();
            assert!(pace.wait(&from));
            assert_eq!(pace.deadline(), hidden);
            from.flow().visible(true, Instant::now());
            from.wake.notify_one();
            assert!(!pace.wait(&from));
            assert!(pace.deadline() <= Instant::now());
        }
    }

    #[test]
    fn an_immediate_pointer_only_wake_waits_one_slot_not_the_idle_timeout() {
        let start = Instant::now();
        let mut pace = Pacer::new(start);
        let gap = Duration::from_secs(1) / 120;
        let now = start + Duration::from_micros(10);
        pace.captured(start, now, false, gap);
        assert!(pace.deadline() > now && pace.deadline() <= now + gap);
    }

    #[test]
    fn capture_work_within_the_slot_does_not_halve_the_requested_rate() {
        let start = Instant::now();
        let ms = Duration::from_millis(1);
        for (fps, copy) in [(60, 8), (60, 9), (30, 20), (90, 6), (120, 5)] {
            let gap = Duration::from_secs(1) / fps;
            let mut pace = Pacer::new(start);
            for i in 0..60 {
                let due = start + gap * i;
                let ready = due + copy * ms;
                pace.captured(due, ready, true, gap);
                assert_eq!(pace.deadline(), due + gap, "{fps} Hz with {copy} ms capture");
            }
        }
    }

    #[test]
    fn slow_acquisition_expires_slots_without_bursting_or_polling_an_idle_source() {
        let start = Instant::now();
        let gap = Duration::from_secs(1) / 60;
        let late = start + 2 * gap + gap * 3 / 4;
        let mut pace = Pacer::new(start);
        pace.captured(start, late, false, gap);
        assert!(pace.deadline() >= late + gap / 2);

        let mut pace = Pacer::new(start);
        pace.captured(start, late, true, gap);
        pace.sent(late, gap);
        assert!(pace.deadline() <= late);
        assert_eq!(pace.send_after, late + gap / 2);
        pace.captured(late, late, true, gap);
        assert_eq!(pace.deadline(), start + 4 * gap);
    }

    #[test]
    fn slower_sources_do_not_accumulate_capture_debt_at_sixty_hz() {
        let start = Instant::now();
        let gap = Duration::from_secs(1) / 60;
        let ms = Duration::from_millis(1);
        // DXGI takes whole milliseconds. Exercise both a motion timeout
        // and an idle acquisition that blocks until the picture arrives.
        for hz in [24, 30] {
            let source = Duration::from_secs(1) / hz;
            for timeout in [16 * ms, 100 * ms] {
                let mut pace = Pacer::new(start);
                let mut free = start;
                for i in 0..4 * hz {
                    let ready = start + 9 * ms + source * i;
                    loop {
                        let enter = pace.deadline().max(free);
                        let end = ready.max(enter).min(enter + timeout);
                        pace.captured(enter, end, end >= ready, gap);
                        assert!(pace.deadline() >= enter + gap / 2);
                        if end < ready {
                            assert!(pace.deadline() > end);
                            continue;
                        }
                        assert!(end < ready + source, "missed a {hz} Hz picture");
                        assert!(end >= pace.send_after, "outputs bunched up");
                        pace.sent(end, gap);
                        free = end + 3 * ms; // one credit, returned after decode
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn a_late_output_does_not_consume_the_next_capture_slot() {
        let start = Instant::now();
        let mut pace = Pacer::new(start);
        let gap = Duration::from_secs(1) / 60;
        pace.advance(start, gap);
        pace.buffered(start);
        assert!(pace.early_poll(start + Duration::from_millis(2)));
        pace.sent(start + Duration::from_millis(2), gap);
        assert_eq!(pace.deadline(), start + gap);
        assert!(pace.send_after < pace.deadline());
        // No output at the poll. It only becomes ready at the deadline.
        let due = pace.deadline();
        pace.sent(due, gap);
        assert_eq!(pace.deadline(), due);
        assert!(pace.send_after > due);
        pace.advance(due + Duration::from_micros(50), gap);
        assert_eq!(pace.deadline(), due + gap);
    }

    #[test]
    fn jitter_does_not_accumulate_and_late_slots_expire() {
        let start = Instant::now();
        let mut p = Pacer::new(start);
        let gap = Duration::from_secs(1) / 120;
        for i in 0..120 {
            p.advance(start + gap * i + Duration::from_micros(600), gap);
            assert_eq!(p.deadline(), start + gap * (i + 1));
        }
        p.advance(start + gap * 240 - Duration::from_micros(100), gap);
        assert_eq!(p.next, start + gap * 241);
    }
}
