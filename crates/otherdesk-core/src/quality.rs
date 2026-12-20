//! How good the connection to another computer is: how long a message
//! takes there and back, how steady that is, and, while its screen shows
//! here, how much the stream carries.
//!
//! The round trip is timed with the `Ping` each side sends now and then,
//! answered at once with `Pong`. Each connection is ordered, so the n-th
//! `Pong` answers the n-th `Ping`: no numbering is needed on the wire, and
//! any Otherdesk answers. On a screen stream the `Pong` comes after the
//! pictures sent before it, so it times the delay the stream adds too.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use otherdesk_platform::Viewer;
use otherdesk_proto::{Engine, Fallback, StreamLimit, StreamReport, VideoCodec, VideoFormat};

/// How long a message takes to the other computer and back, smoothed, and
/// how much that varies.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Latency {
    /// There and back, smoothed over the last few measurements.
    pub round_trip: Duration,
    /// How much one round trip differs from the smoothed one, on average:
    /// a steady connection's is a millisecond or two.
    pub jitter: Duration,
}

impl Latency {
    pub fn quality(&self) -> Quality {
        Quality::of(self)
    }
}

/// How the connection feels, from its latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Quality {
    /// The other computer's screen keeps up with the hand that moves it.
    Excellent,
    /// A delay too short to notice while typing; quick motion lags a
    /// little behind.
    Good,
    /// Noticeably behind: fine for reading and typing, not for quick work.
    Fair,
    /// Slow, or uneven enough to stutter.
    Poor,
}

/// Milliseconds of a round trip, plus twice its jitter (an uneven
/// connection feels as slow as its slower moments), that each quality
/// stays under.
const EXCELLENT_UNDER: f64 = 30.0;
const GOOD_UNDER: f64 = 80.0;
const FAIR_UNDER: f64 = 160.0;

impl Quality {
    pub fn of(latency: &Latency) -> Quality {
        let ms = (latency.round_trip + 2 * latency.jitter).as_secs_f64() * 1000.0;
        if ms < EXCELLENT_UNDER {
            Quality::Excellent
        } else if ms < GOOD_UNDER {
            Quality::Good
        } else if ms < FAIR_UNDER {
            Quality::Fair
        } else {
            Quality::Poor
        }
    }

    /// The word for it, as a person says it: "Excellent".
    pub fn word(self) -> &'static str {
        match self {
            Quality::Excellent => "Excellent",
            Quality::Good => "Good",
            Quality::Fair => "Fair",
            Quality::Poor => "Poor",
        }
    }

    /// Bars of a signal meter it fills, of 4.
    pub fn bars(self) -> u8 {
        match self {
            Quality::Excellent => 4,
            Quality::Good => 3,
            Quality::Fair => 2,
            Quality::Poor => 1,
        }
    }
}

/// What the stream of another computer's screen into this one carries,
/// measured over the last second or so.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Streaming {
    /// The delay the stream adds there and back: the network's and the
    /// pictures queued ahead. [`None`] until measured, or when the other
    /// computer's Otherdesk doesn't answer on the stream (an older one).
    pub latency: Option<Latency>,
    /// What arrives, in bits a second: pictures and sound.
    pub bits_per_second: u64,
    /// Video packets received and pictures decoded in this interval.
    /// A buffering decoder can consume a packet without producing a picture.
    pub received: u32,
    pub decoded: u32,
    /// Pictures shown here a second.
    pub pictures_per_second: f32,
    /// Decoded pictures superseded or hidden before presentation.
    pub skipped: u32,
    /// From receiving a complete packet through decode and Present.
    pub display_p95: Option<Duration>,
    /// The pictures' size, in pixels, and how they are encoded; [`None`]
    /// before the first.
    pub picture: Option<(u16, u16, VideoCodec)>,
    pub format: Option<VideoFormat>,
    pub encoder: Engine,
    pub decoder: Engine,
    pub target_fps: Option<u32>,
    /// Outstanding video credits sampled on the sender.
    pub in_flight: Option<u8>,
    /// Time between successful presentations, not packet arrivals.
    pub interval_p95: Option<Duration>,
    pub interval_p99: Option<Duration>,
    pub source_interval_p95: Option<Duration>,
    /// Time in capture (including acquisition wait) on a changed frame.
    pub capture_p95: Option<Duration>,
    pub conversion_p95: Option<Duration>,
    /// Codec calls include their internal conversions.
    pub encode_p95: Option<Duration>,
    pub send_p95: Option<Duration>,
    /// A complete packet waiting for the decoder.
    pub queue_p95: Option<Duration>,
    pub decode_p95: Option<Duration>,
    pub decode_conversion_p95: Option<Duration>,
    pub present_queue_p95: Option<Duration>,
    pub present_p95: Option<Duration>,
    /// Local input queue peak and remote injection time, not input-to-photon.
    pub input_wait_max: Option<Duration>,
    pub input_p95: Option<Duration>,
    pub fallback: Option<&'static str>,
    pub limited_by: Option<&'static str>,
}

/// Mbit/s, with one decimal under 10: "8.4 Mbit/s", "23 Mbit/s".
pub fn megabits(bits_per_second: u64) -> String {
    let mbit = bits_per_second as f64 / 1_000_000.0;
    if mbit < 0.05 && bits_per_second > 0 {
        format!("{} kbit/s", (bits_per_second as f64 / 1000.0).round().max(1.0))
    } else if mbit < 10.0 {
        format!("{mbit:.1} Mbit/s")
    } else {
        format!("{mbit:.0} Mbit/s")
    }
}

/// Milliseconds, whole, at least 1: "4 ms". Under 1 ms rounds up, since
/// nothing takes no time.
pub fn millis(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1000.0;
    if ms < 1.0 { "<1 ms".to_owned() } else { format!("{} ms", ms.round()) }
}

/// Pings outstanding at most: more mean the other computer stopped
/// answering, and the connection ends soon anyway.
const MOST_PENDING: usize = 8;
/// How much each new measurement moves the smoothed values (RFC 6298
/// uses 1/8 and 1/4 for TCP; a person looking wants it to follow a
/// little sooner).
const SMOOTHING: f64 = 0.25;

/// Times the round trips of one connection.
#[derive(Debug, Default)]
pub(crate) struct RoundTrips {
    /// When each `Ping` not answered yet was sent, oldest first.
    pending: VecDeque<Instant>,
    /// Smoothed round trip and jitter, in seconds.
    smoothed: Option<(f64, f64)>,
}

impl RoundTrips {
    /// A `Ping` is being sent.
    pub(crate) fn sent(&mut self, at: Instant) {
        if self.pending.len() == MOST_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back(at);
    }

    /// A `Pong` came: true when it answered a `Ping` timed here.
    pub(crate) fn answered(&mut self, at: Instant) -> bool {
        let Some(sent) = self.pending.pop_front() else { return false };
        let sample = at.saturating_duration_since(sent).as_secs_f64();
        self.smoothed = Some(match self.smoothed {
            None => (sample, 0.0),
            Some((rtt, var)) => {
                let var = (1.0 - SMOOTHING) * var + SMOOTHING * (rtt - sample).abs();
                let rtt = (1.0 - SMOOTHING) * rtt + SMOOTHING * sample;
                (rtt, var)
            }
        });
        true
    }

    /// The latency as of `now`, once measured. A `Ping` that has waited
    /// longer than the round trip so far counts already: a connection
    /// that stalls shows it before its answer comes.
    pub(crate) fn latency(&self, now: Instant) -> Option<Latency> {
        let (rtt, var) = self.smoothed?;
        let waiting = self.pending.front().map_or(0.0, |t| now.saturating_duration_since(*t).as_secs_f64());
        Some(Latency { round_trip: Duration::from_secs_f64(rtt.max(waiting)), jitter: Duration::from_secs_f64(var) })
    }
}

/// How often the watcher pings on a screen stream, and how long it
/// counts what arrives before saying how much that was.
pub(crate) const STREAM_MEASURE_EVERY: Duration = Duration::from_secs(1);
/// A break in motion ends a run of pressure samples, not the stream.
pub(crate) const STREAM_PAUSE: Duration = Duration::from_millis(500);

/// Bound memory even if a window overruns or a device reports thousands
/// of events per second. Sort only once per window and reuse the capacity.
#[derive(Debug, Default)]
pub(crate) struct Samples(Vec<Duration>);

impl Samples {
    pub(crate) fn add(&mut self, elapsed: Duration) {
        if self.0.len() < 256 && !elapsed.is_zero() {
            self.0.push(elapsed);
        }
    }

    fn take(&mut self) -> (Option<Duration>, Option<Duration>) {
        self.0.sort_unstable();
        let percentile = |p: usize| (!self.0.is_empty()).then(|| self.0[(self.0.len() * p).div_ceil(100) - 1]);
        let result = (percentile(95), percentile(99));
        self.0.clear();
        result
    }

    pub(crate) fn micros(&mut self) -> Option<u32> {
        self.take().0.map(|d| d.as_nanos().div_ceil(1000).min(u32::MAX.into()) as u32)
    }
}

#[derive(Debug, Default)]
struct Presentations {
    times: Samples,
    last: Option<Instant>,
    intervals: Samples,
    queued: Samples,
    present: Samples,
    shown: u32,
    skipped: u32,
    busy: bool,
    resumed: Option<Instant>,
}

impl Presentations {
    fn complete(&mut self, now: Instant, arrived: Instant, queued: Instant, cost: Option<Duration>) {
        self.shown += 1;
        self.times.add(now.saturating_duration_since(arrived));
        if let Some(last) = self.last.replace(now) {
            self.intervals.add(now.saturating_duration_since(last));
        }
        if let Some(present) = cost {
            self.present.add(present);
            self.queued.add(now.saturating_duration_since(queued).saturating_sub(present));
        }
    }
}

/// Counts what a screen stream carries.
#[derive(Debug)]
pub(crate) struct StreamMeter {
    pub(crate) trips: RoundTrips,
    since: Instant,
    bytes: u64,
    received: u32,
    last_picture: Option<Instant>,
    decoded: u32,
    display: Arc<Mutex<Presentations>>,
    picture: Option<(u16, u16, VideoCodec)>,
    pub(crate) format: Option<VideoFormat>,
    pub(crate) decoder: Engine,
    pub(crate) remote: Option<StreamReport>,
    pub(crate) queue: Samples,
    pub(crate) decode: Samples,
    pub(crate) conversion: Samples,
    last_ping: Option<Instant>,
}

impl StreamMeter {
    pub(crate) fn new(now: Instant) -> Self {
        StreamMeter {
            trips: RoundTrips::default(),
            since: now,
            bytes: 0,
            received: 0,
            last_picture: None,
            decoded: 0,
            display: Arc::default(),
            picture: None,
            format: None,
            decoder: Engine::Unknown,
            remote: None,
            queue: Samples::default(),
            decode: Samples::default(),
            conversion: Samples::default(),
            last_ping: None,
        }
    }

    /// `bytes` arrived.
    pub(crate) fn arrived(&mut self, bytes: usize) {
        self.bytes += bytes as u64;
    }

    pub(crate) fn received_picture(&mut self, arrived: Instant) {
        self.received += 1;
        if self.last_picture.replace(arrived).is_some_and(|last| arrived.duration_since(last) > STREAM_PAUSE) {
            // A replacement after the last ACK can leave busy set. A late
            // callback for that same burst must not set it again either.
            let mut stats = self.display.lock().unwrap_or_else(|e| e.into_inner());
            stats.busy = false;
            stats.resumed = Some(arrived);
        }
    }

    pub(crate) fn presenting(
        &mut self,
        width: u16,
        height: u16,
        codec: VideoCodec,
        arrived: Instant,
        viewer: Option<Weak<dyn Viewer>>,
        request_keyframe: impl FnOnce() + Send + 'static,
    ) -> Box<dyn FnOnce(bool) + Send> {
        self.decoded += 1;
        self.picture = Some((width, height, codec));
        let display = self.display.clone();
        let queued = Instant::now();
        Box::new(move |presented| {
            let now = Instant::now();
            let viewer = viewer.and_then(|v| v.upgrade());
            let recover = !presented && viewer.as_ref().is_some_and(|v| v.take_keyframe_request());
            if recover {
                request_keyframe();
            }
            let cost = if presented { viewer.and_then(|v| v.last_present()) } else { None };
            let mut stats = display.lock().unwrap_or_else(|e| e.into_inner());
            if presented {
                stats.complete(now, arrived, queued, cost);
            } else {
                stats.skipped += 1;
                stats.busy |= !recover && stats.resumed.is_none_or(|start| arrived >= start);
            }
        })
    }

    pub(crate) fn display_busy(&self) -> bool {
        std::mem::take(&mut self.display.lock().unwrap_or_else(|e| e.into_inner()).busy)
    }

    /// Whether to ping now; if so, the ping counts as sent.
    pub(crate) fn ping_due(&mut self, now: Instant) -> bool {
        if self.last_ping.is_some_and(|t| now.saturating_duration_since(t) < STREAM_MEASURE_EVERY) {
            return false;
        }
        self.last_ping = Some(now);
        self.trips.sent(now);
        true
    }

    /// What the stream carried since last asked, once a second has
    /// passed; it starts counting again then.
    pub(crate) fn reading(&mut self, now: Instant) -> Option<Streaming> {
        let span = now.saturating_duration_since(self.since);
        if span < STREAM_MEASURE_EVERY {
            return None;
        }
        let secs = span.as_secs_f64();
        let (shown, skipped, display_p95, intervals, present_queue_p95, present_p95) = {
            let mut stats = self.display.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::mem::take(&mut stats.shown),
                std::mem::take(&mut stats.skipped),
                stats.times.take().0,
                stats.intervals.take(),
                stats.queued.take().0,
                stats.present.take().0,
            )
        };
        let us = |v: u32| Duration::from_micros(v.into());
        let host = self.remote.unwrap_or_default();
        if let Some(remote) = self.remote.as_mut() {
            // Do not present old costs as new observations in quiet windows.
            remote.capture_p95 = None;
            remote.source_interval_p95 = None;
            remote.conversion_p95 = None;
            remote.encode_p95 = None;
            remote.send_p95 = None;
            remote.input_p95 = None;
        }
        let reading = Streaming {
            latency: self.trips.latency(now),
            bits_per_second: (self.bytes as f64 * 8.0 / secs).round() as u64,
            received: std::mem::take(&mut self.received),
            decoded: std::mem::take(&mut self.decoded),
            pictures_per_second: (f64::from(shown) / secs) as f32,
            display_p95,
            skipped,
            picture: self.picture,
            format: self.format,
            encoder: host.encoder,
            decoder: self.decoder,
            target_fps: host.target_fps,
            in_flight: self.remote.map(|r| r.in_flight),
            interval_p95: intervals.0,
            interval_p99: intervals.1,
            source_interval_p95: host.source_interval_p95.map(us),
            capture_p95: host.capture_p95.map(us),
            conversion_p95: host.conversion_p95.map(us),
            encode_p95: host.encode_p95.map(us),
            send_p95: host.send_p95.map(us),
            queue_p95: self.queue.take().0,
            decode_p95: self.decode.take().0,
            decode_conversion_p95: self.conversion.take().0,
            present_queue_p95,
            present_p95,
            input_wait_max: None,
            input_p95: host.input_p95.map(us),
            fallback: host.fallback.map(|why| match why {
                Fallback::Codec => "preferred codec unavailable",
                Fallback::Chroma => "chroma unavailable",
                Fallback::Mixed => "mixed engines",
                Fallback::Encoder => "encoder failed",
                Fallback::Decoder => "decoder failed",
                Fallback::Throughput => "codec too slow",
                Fallback::Lossless => "lossless unavailable",
            }),
            limited_by: host.limited_by.map(|why| match why {
                StreamLimit::Refresh => "refresh rate",
                StreamLimit::Engine => "engine",
                StreamLimit::Hidden => "hidden",
                StreamLimit::Encoder => "encoder",
                StreamLimit::Decoder => "decoder",
                StreamLimit::Display => "display",
                StreamLimit::Network => "network",
            }),
        };
        self.since = now;
        self.bytes = 0;
        Some(reading)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Within a microsecond: the smoothing is done in floating point.
    fn near(a: Duration, b: Duration) -> bool {
        a.abs_diff(b) < Duration::from_micros(1)
    }

    #[test]
    fn each_pong_answers_the_oldest_ping() {
        let t = Instant::now();
        let mut trips = RoundTrips::default();
        assert!(trips.latency(t).is_none());
        assert!(!trips.answered(t), "a pong nobody timed");
        trips.sent(t);
        trips.sent(t + ms(10));
        assert!(trips.answered(t + ms(20)));
        let first = trips.latency(t + ms(20)).unwrap();
        // The ping sent at 10 ms is still out, but for less than 20 ms.
        assert!(near(first.round_trip, ms(20)), "{first:?}");
        assert_eq!(first.jitter, Duration::ZERO);
        assert!(trips.answered(t + ms(30)));
        let second = trips.latency(t + ms(30)).unwrap();
        // 20 ms, then 20 ms again: steady.
        assert!(near(second.round_trip, ms(20)), "{second:?}");
        assert_eq!(second.jitter, Duration::ZERO);
    }

    #[test]
    fn an_uneven_connection_shows_jitter_and_feels_slower() {
        let t = Instant::now();
        let mut trips = RoundTrips::default();
        for (i, rtt) in [5, 45, 5, 45, 5, 45, 5, 45].into_iter().enumerate() {
            let at = t + Duration::from_secs(i as u64);
            trips.sent(at);
            trips.answered(at + ms(rtt));
        }
        let latency = trips.latency(t + Duration::from_secs(9)).unwrap();
        assert!(latency.jitter > ms(10), "{latency:?}");
        let steady = Latency { round_trip: latency.round_trip, jitter: Duration::ZERO };
        assert!(latency.quality() > steady.quality(), "{latency:?}");
    }

    #[test]
    fn a_stalled_connection_shows_before_its_answer_comes() {
        let t = Instant::now();
        let mut trips = RoundTrips::default();
        trips.sent(t);
        trips.answered(t + ms(4));
        trips.sent(t + ms(100));
        let stalled = trips.latency(t + ms(600)).unwrap();
        assert!(near(stalled.round_trip, ms(500)), "{stalled:?}");
        assert_eq!(stalled.quality(), Quality::Poor);
    }

    #[test]
    fn quality_follows_the_delay() {
        let of = |rtt, jitter| Quality::of(&Latency { round_trip: ms(rtt), jitter: ms(jitter) });
        assert_eq!(of(2, 1), Quality::Excellent);
        assert_eq!(of(25, 5), Quality::Good);
        assert_eq!(of(60, 5), Quality::Good);
        assert_eq!(of(100, 10), Quality::Fair);
        assert_eq!(of(150, 20), Quality::Poor);
        assert_eq!(of(300, 0), Quality::Poor);
    }

    #[test]
    fn a_stream_says_what_it_carried_each_second() {
        let t = Instant::now();
        let mut meter = StreamMeter::new(t);
        assert!(meter.ping_due(t));
        assert!(!meter.ping_due(t + ms(500)), "one ping a second");
        for _ in 0..60 {
            meter.arrived(25_000);
            meter.received_picture(t);
            meter.presenting(1920, 1080, VideoCodec::H264, t, None, || unreachable!())(true);
        }
        meter.received_picture(t);
        meter.presenting(1920, 1080, VideoCodec::H264, t, None, || unreachable!())(false);
        meter.received_picture(t); // buffered
        assert!(meter.display_busy());
        assert!(!meter.display_busy());
        assert!(meter.trips.answered(t + ms(8)));
        assert!(meter.reading(t + ms(900)).is_none(), "not a second yet");
        let r = meter.reading(t + ms(1000)).unwrap();
        assert_eq!(r.bits_per_second, 12_000_000);
        assert_eq!(r.pictures_per_second, 60.0);
        assert_eq!((r.received, r.decoded, r.skipped), (62, 61, 1));
        assert!(r.display_p95.is_some());
        assert_eq!(r.picture, Some((1920, 1080, VideoCodec::H264)));
        assert!(near(r.latency.unwrap().round_trip, ms(8)));
        // Counting starts over.
        let r = meter.reading(t + ms(2000)).unwrap();
        assert_eq!((r.bits_per_second, r.pictures_per_second), (0, 0.0));
        assert_eq!((r.received, r.decoded, r.skipped, r.display_p95), (0, 0, 0, None));
    }

    #[test]
    fn a_skip_after_the_final_refinement_ack_does_not_follow_a_pause() {
        let t = Instant::now();
        let mut meter = StreamMeter::new(t);
        meter.received_picture(t);
        let pending = meter.presenting(16, 16, VideoCodec::H264, t, None, || unreachable!());
        let last = t + ms(100);
        meter.received_picture(last);
        assert!(!meter.display_busy()); // ACK before replacing the pending picture
        pending(false);
        let late = meter.presenting(16, 16, VideoCodec::H264, last, None, || unreachable!());
        let resumed = last + STREAM_PAUSE + ms(1);
        meter.received_picture(resumed);
        assert!(!meter.display_busy());
        late(false);
        assert!(!meter.display_busy());
        assert_eq!(meter.reading(t + ms(1000)).unwrap().skipped, 2);
    }

    #[test]
    fn out_of_order_callbacks_cannot_erase_current_display_pressure() {
        let t = Instant::now();
        let mut meter = StreamMeter::new(t);
        meter.received_picture(t);
        let old = meter.presenting(16, 16, VideoCodec::H264, t, None, || unreachable!());
        let resumed = t + ms(1000);
        meter.received_picture(resumed);
        let blocked = meter.presenting(16, 16, VideoCodec::H264, resumed, None, || unreachable!());
        // Pictures kept arriving while the presenting thread was blocked.
        for i in 1..=8 {
            meter.received_picture(resumed + ms(100 * i));
            assert!(!meter.display_busy());
        }
        blocked(false);
        old(false);
        assert!(meter.display_busy());
        assert!(!meter.display_busy());
    }

    #[test]
    fn presentation_intervals_span_windows_and_missing_measurements_stay_absent() {
        let t = Instant::now();
        let mut meter = StreamMeter::new(t);
        meter.remote = Some(StreamReport { encode_p95: Some(2300), ..Default::default() });
        let mut now = t;
        for i in 0..=100 {
            now += ms(match i {
                100 => 70,
                97.. => 20,
                _ => 8,
            });
            meter.display.lock().unwrap().complete(now, now - ms(6), now - ms(4), Some(ms(1)));
        }
        let r = meter.reading(t + ms(1000)).unwrap();
        assert_eq!((r.interval_p95, r.interval_p99), (Some(ms(8)), Some(ms(20))));
        assert_eq!((r.present_p95, r.present_queue_p95), (Some(ms(1)), Some(ms(3))));
        assert_eq!(r.encode_p95, Some(Duration::from_micros(2300)));
        assert_eq!((r.conversion_p95, r.input_p95, r.queue_p95), (None, None, None));
        meter.display.lock().unwrap().complete(t + ms(1010), t + ms(1000), t + ms(1005), None);
        let r = meter.reading(t + ms(2000)).unwrap();
        assert_eq!(r.interval_p95, Some((t + ms(1010)) - now));
        assert_eq!((r.present_p95, r.present_queue_p95, r.encode_p95), (None, None, None));
    }

    #[test]
    fn rates_read_as_people_write_them() {
        assert_eq!(megabits(8_420_000), "8.4 Mbit/s");
        assert_eq!(megabits(23_400_000), "23 Mbit/s");
        assert_eq!(megabits(12_000), "12 kbit/s");
        assert_eq!(megabits(0), "0.0 Mbit/s");
        assert_eq!(millis(ms(4)), "4 ms");
        assert_eq!(millis(Duration::from_micros(300)), "<1 ms");
    }
}
