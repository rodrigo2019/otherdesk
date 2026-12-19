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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use otherdesk_proto::VideoCodec;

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
#[derive(Debug, Clone, Copy, PartialEq)]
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

#[derive(Debug, Default)]
struct Presentations {
    times: Vec<Duration>,
    skipped: u32,
    busy: bool,
}

/// Counts what a screen stream carries.
#[derive(Debug)]
pub(crate) struct StreamMeter {
    pub(crate) trips: RoundTrips,
    since: Instant,
    bytes: u64,
    received: u32,
    decoded: u32,
    display: Arc<Mutex<Presentations>>,
    picture: Option<(u16, u16, VideoCodec)>,
    last_ping: Option<Instant>,
}

impl StreamMeter {
    pub(crate) fn new(now: Instant) -> Self {
        StreamMeter {
            trips: RoundTrips::default(),
            since: now,
            bytes: 0,
            received: 0,
            decoded: 0,
            display: Arc::default(),
            picture: None,
            last_ping: None,
        }
    }

    /// `bytes` arrived.
    pub(crate) fn arrived(&mut self, bytes: usize) {
        self.bytes += bytes as u64;
    }

    pub(crate) fn received_picture(&mut self) {
        self.received += 1;
    }

    pub(crate) fn presenting(
        &mut self,
        width: u16,
        height: u16,
        codec: VideoCodec,
        arrived: Instant,
    ) -> Box<dyn FnOnce(bool) + Send> {
        self.decoded += 1;
        self.picture = Some((width, height, codec));
        let display = self.display.clone();
        Box::new(move |presented| {
            let mut stats = display.lock().unwrap_or_else(|e| e.into_inner());
            if presented {
                stats.times.push(arrived.elapsed());
            } else {
                stats.skipped += 1;
                stats.busy = true;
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
        let (mut times, skipped) = {
            let mut stats = self.display.lock().unwrap_or_else(|e| e.into_inner());
            (std::mem::take(&mut stats.times), std::mem::take(&mut stats.skipped))
        };
        times.sort_unstable();
        let display_p95 = (!times.is_empty()).then(|| times[(times.len() * 95).div_ceil(100) - 1]);
        let reading = Streaming {
            latency: self.trips.latency(now),
            bits_per_second: (self.bytes as f64 * 8.0 / secs).round() as u64,
            received: std::mem::take(&mut self.received),
            decoded: std::mem::take(&mut self.decoded),
            pictures_per_second: (times.len() as f64 / secs) as f32,
            display_p95,
            skipped,
            picture: self.picture,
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
            meter.received_picture();
            meter.presenting(1920, 1080, VideoCodec::H264, t)(true);
        }
        meter.received_picture();
        meter.presenting(1920, 1080, VideoCodec::H264, t)(false);
        meter.received_picture(); // buffered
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
    fn rates_read_as_people_write_them() {
        assert_eq!(megabits(8_420_000), "8.4 Mbit/s");
        assert_eq!(megabits(23_400_000), "23 Mbit/s");
        assert_eq!(megabits(12_000), "12 kbit/s");
        assert_eq!(megabits(0), "0.0 Mbit/s");
        assert_eq!(millis(ms(4)), "4 ms");
        assert_eq!(millis(Duration::from_micros(300)), "<1 ms");
    }
}
