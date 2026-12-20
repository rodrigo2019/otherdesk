//! Reference benchmark for frame pacing. The real Flow, Policy, Credits and
//! Pacer run against a modeled host, link and viewer in virtual time: every
//! run gives the same numbers, with no screen, codec, clock or second
//! computer. Each scenario has a bar for smooth motion on 120 Hz displays,
//! and the test fails when one is missed. To see the report:
//!
//! cargo test -p otherdesk-core --lib cadence -- --nocapture
//!
//! The model: an animation at 120 Hz after a second of stillness, five
//! times. The host captures the newest picture when its slot is due, the
//! encoder takes a fixed time (longer while clocks wake up after idle), the
//! link has a rate, a round trip and random extra delay, the viewer decodes
//! in order and shows the newest decoded picture at each refresh. A picture
//! replaced before a refresh is skipped and reported as a busy display.
//! Delay is counted from when a picture appeared on the host's screen to
//! when the viewer's screen, which runs a little slower, shows it. Each
//! scenario runs several times with different random delays and display
//! phases.
use super::policy::{Credits, Policy};
use super::timing::Pacer;
use super::{Flow, Request, Submission, VideoCodec, VideoFormat};
use otherdesk_proto::{Adaptive, Engine, FrameFeedback, StreamProfile, StreamQuality, StreamTuning};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const HZ: u32 = 120;
const IDLE: Duration = Duration::from_millis(1000);
const MOTION: Duration = Duration::from_millis(1500);
const BURSTS: u32 = 5;
/// Processing comes up to speed over this long after idle.
const COLD: f64 = 150.;
/// The start of an animation, where a hitch is most visible.
const START: Duration = Duration::from_millis(300);
/// Each scenario runs this many times with different random delays and
/// display phases; the report gives the mean, and the worst gap and delay.
const RUNS: u64 = 8;

fn ms(x: f64) -> Duration {
    Duration::from_secs_f64(x.max(0.) / 1000.)
}

fn of(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.
}

struct Scenario {
    name: &'static str,
    mbps: f64,
    rtt: f64,
    /// Extra one-way delay, uniformly from zero to this, in order.
    jitter: f64,
    encode: f64,
    decode: f64,
    /// Processing takes this many times longer as motion starts after
    /// idle, easing to normal over `COLD` ms.
    cold: f64,
    /// The chance at each picture that the next four take four times as
    /// long to encode and decode, as when another program wants the GPU.
    stall: f64,
    /// A picture's size; the pictures in the first 50 ms of an animation
    /// are three times as big.
    kb: f64,
    bar: Bar,
}

/// Smooth enough: pictures shown a second over the whole animation, over its
/// first 300 ms and over the session's first 300 ms; the longest time one
/// picture stays on screen; the 95th percentile and the worst time from a
/// picture appearing on the host's screen to the viewer's screen.
#[derive(Clone, Copy)]
struct Bar {
    fps: f64,
    start: f64,
    first: f64,
    gap: f64,
    latency: f64,
    worst: f64,
}

#[derive(Debug, Default, Clone, Copy)]
struct Report {
    fps: f64,
    /// The lowest rate of any run.
    low: f64,
    start: f64,
    /// The first 300 ms of the session, before anything is measured.
    first: f64,
    gap: f64,
    /// Share of pictures held for more than one refresh.
    held: f64,
    latency: f64,
    worst: f64,
    mean: f64,
    /// Mean over each animation's first 300 ms.
    lag: f64,
    /// Changes of the target rate during motion.
    changes: usize,
}

/// A computer of this decade on a wired network, unbusy.
const LAN: Scenario = Scenario {
    name: "LAN, fast hardware",
    mbps: 1000.,
    rtt: 1.,
    jitter: 0.5,
    encode: 3.,
    decode: 2.5,
    cold: 1.,
    stall: 0.,
    kb: 40.,
    bar: Bar { fps: 115., start: 115., first: 100., gap: 17.5, latency: 16., worst: 17. },
};

const SCENARIOS: [Scenario; 8] = [
    LAN,
    Scenario {
        name: "LAN, cold clocks after idle",
        cold: 4.,
        bar: Bar { fps: 112., start: 105., first: 95., gap: 17.5, latency: 26., worst: 37. },
        ..LAN
    },
    Scenario {
        name: "LAN, brief stalls",
        stall: 0.015,
        bar: Bar { fps: 110., start: 108., first: 100., gap: 25.5, latency: 24., worst: 42. },
        ..LAN
    },
    Scenario {
        name: "LAN, uneven arrival",
        jitter: 6.,
        cold: 1.5,
        bar: Bar { fps: 100., start: 100., first: 92., gap: 17.5, latency: 20., worst: 25. },
        ..LAN
    },
    Scenario {
        name: "Wi-Fi",
        mbps: 200.,
        rtt: 6.,
        jitter: 8.,
        decode: 3.,
        cold: 2.,
        bar: Bar { fps: 88., start: 85., first: 78., gap: 25.5, latency: 32., worst: 42. },
        ..LAN
    },
    Scenario {
        name: "Encoder near 90 fps",
        encode: 10.,
        cold: 1.3,
        bar: Bar { fps: 88., start: 88., first: 75., gap: 17.5, latency: 31., worst: 34. },
        ..LAN
    },
    Scenario {
        name: "Decoder too slow for 90",
        decode: 14.,
        bar: Bar { fps: 58., start: 60., first: 60., gap: 25.5, latency: 37., worst: 46. },
        ..LAN
    },
    Scenario {
        name: "Link near its limit",
        mbps: 60.,
        rtt: 2.,
        jitter: 1.,
        bar: Bar { fps: 110., start: 100., first: 95., gap: 17.5, latency: 31., worst: 49. },
        ..LAN
    },
];

fn simulate(s: &Scenario, run: u64) -> Report {
    let base = Instant::now();
    let at = |t: Duration| base + t;
    // Rounded up, so a 1.5 s animation has exactly 180 pictures.
    let refresh = Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(HZ)));
    let bursts: Vec<(Duration, Duration)> =
        (0..BURSTS).map(|i| IDLE + (IDLE + MOTION) * i).map(|start| (start, start + MOTION)).collect();
    let end = bursts.last().unwrap().1 + IDLE;
    let cold = |t: Duration| {
        bursts.iter().find(|b| t >= b.0 && t < b.1 + IDLE / 2).map_or(1., |b| {
            let warm = (of(t - b.0) / COLD).clamp(0., 1.);
            s.cold + (1. - s.cold) * warm
        })
    };
    // The source's newest picture, and when the next one appears.
    let newest = |t: Duration| {
        bursts.iter().position(|b| t >= b.0 && t < b.1).map(|i| (i, (t - bursts[i].0).as_nanos() / refresh.as_nanos()))
    };
    let next_picture = |t: Duration, taken: Option<(usize, u128)>| {
        if newest(t).is_some_and(|n| Some(n) != taken) {
            return Some(t);
        }
        bursts.iter().find_map(|b| {
            if t < b.0 {
                return Some(b.0);
            }
            let next = b.0 + refresh * ((t - b.0).as_nanos() / refresh.as_nanos() + 1) as u32;
            (t < b.1 && next < b.1).then_some(next)
        })
    };

    let request = Request {
        most: (1920, 1080),
        quality: StreamQuality::Max,
        in_flight: 2,
        codecs: vec![VideoCodec::H264],
        match_screen: false,
        sound: None,
        places: false,
        adaptive: Some(Adaptive::Detail),
        tuning: Some(StreamTuning { profile: StreamProfile::Smooth, refresh_hz: Some(HZ), ..Default::default() }),
    };
    let mut policy = Policy::new(&request, Some(HZ));
    let mut flow = Flow::new(Adaptive::Detail, request.in_flight, 60);
    flow.set_fps(policy.effective());
    let mut credits = Credits::default();
    let mut pace = Pacer::new(base);
    let format = VideoFormat::default();
    let feedback = FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() };
    let mut seed = 0x9e37_79b9_7f4a_7c15u64.wrapping_add(run.wrapping_mul(0x2545_f491_4f6c_dd1d));
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };

    let mut t = Duration::ZERO;
    let mut taken = None;
    let mut dirty = None;
    let mut last_motion = None;
    let mut last_send: Option<Duration> = None;
    let mut stalled = 0u32;
    let (mut wire, mut arrived, mut decoder, mut answered) = (t, t, t, t);
    // The viewer's display drifts against the host's, as two monitors do.
    let viewer = Duration::from_nanos(8_342_000);
    let mut vsync = viewer.mul_f64((0.37 + 0.618 * run as f64).fract());
    let mut slot = None;
    let mut skipped = false;
    let mut shown: Vec<(Duration, Duration)> = Vec::new();
    let mut acks: VecDeque<(Duration, Duration, bool)> = VecDeque::new();
    let mut rates = vec![(t, 0u32, 0u32)];
    while t < end {
        while acks.front().is_some_and(|a| a.0 <= t) {
            let (when, decode, busy) = acks.pop_front().unwrap();
            flow.ack(at(when), decode, busy);
            credits.ack_at(at(when), decode, Some(feedback));
        }
        // A codec fallback would open another encoder: keep this one.
        let _ = credits.observe(&mut policy, format);
        flow.set_fps(policy.effective());
        let period = flow.period();
        let rate = (1. / period.as_secs_f64()).round() as u32;
        let ceiling = policy.effective();
        if rates.last().is_some_and(|r| (r.1, r.2) != (rate, ceiling)) {
            rates.push((t, rate, ceiling));
        }
        let next_ack = acks.front().map_or(end, |a| a.0);
        if flow.waiting(at(t)) {
            t = next_ack.min(t + period.min(Duration::from_millis(100)));
            continue;
        }
        let due = pace.deadline().saturating_duration_since(base);
        if t < due {
            t = due.min(next_ack);
            continue;
        }
        let picture = if let Some(captured) = dirty.take() {
            pace.captured(at(t), at(t), false, period);
            captured
        } else {
            let busy = last_motion.is_some_and(|m| t - m < Duration::from_millis(500));
            let timeout = if busy { period.min(Duration::from_millis(33)) } else { Duration::from_millis(100) };
            let ready = next_picture(t, taken).filter(|&p| p <= t + timeout);
            let done = ready.unwrap_or(t + timeout);
            let start = t;
            t = done;
            // When it appeared on the host's screen, not when it was taken.
            let shown = ready.and_then(|_| newest(t)).map(|(i, n)| bursts[i].0 + refresh * n as u32);
            pace.captured(at(start), at(done), ready.is_some(), period);
            if ready.is_none() {
                continue;
            }
            taken = newest(t);
            last_motion = Some(t);
            shown.unwrap_or(t)
        };
        if flow.waiting(at(t)) {
            dirty = Some(picture);
            continue;
        }
        let heavy = bursts.iter().any(|b| picture >= b.0 && picture < b.0 + Duration::from_millis(50));
        if stalled == 0 && s.stall > 0. && random() < s.stall {
            stalled = 4;
        }
        let stall = if stalled > 0 { 4. } else { 1. };
        stalled = stalled.saturating_sub(1);
        let encode = ms(s.encode * stall * cold(t));
        let spacing = period.min(Duration::from_millis(33)) / 2;
        let send = last_send.map_or(t + encode, |last| (t + encode).max(last + spacing));
        last_send = Some(send);
        let bytes = (s.kb * 1000. * if heavy { 3. } else { 1. }) as usize;
        wire = wire.max(send) + ms(bytes as f64 * 8. / (s.mbps * 1e6) * 1000.);
        let arrival = (wire + ms(s.rtt / 2. + s.jitter * random())).max(arrived);
        if arrival - arrived > Duration::from_millis(500) {
            skipped = false;
        }
        arrived = arrival;
        let start = arrival.max(decoder);
        decoder = start + ms(s.decode * stall * cold(start));
        while vsync <= decoder {
            if let Some(captured) = slot.take() {
                shown.push((vsync, captured));
            }
            vsync += viewer;
        }
        let busy = std::mem::take(&mut skipped);
        skipped = slot.replace(picture).is_some();
        answered = (decoder + ms(s.rtt / 2.)).max(answered);
        acks.push_back((answered, decoder - arrival, busy));
        flow.sent(at(send), bytes, true, encode);
        credits.sent(
            at(send),
            Submission { motion: true, cost: encode, local: encode, ..Default::default() },
            Some(Engine::Hardware),
        );
        t = send;
    }
    if let Some(captured) = slot {
        shown.push((vsync, captured));
    }

    if std::env::var_os("CADENCE_TRACE").is_some() {
        let trace: Vec<String> = rates.iter().map(|(t, r, c)| format!("{:.0}:{r}/{c}", of(*t))).collect();
        println!("{}: {}", s.name, trace.join(" "));
    }
    if std::env::var_os("CADENCE_SLOWEST").is_some() {
        let mut slowest: Vec<_> = shown
            .iter()
            .filter_map(|(v, c)| bursts.iter().find(|b| *c >= b.0 && *c < b.1).map(|b| (of(*v - *c), of(*c - b.0))))
            .collect();
        slowest.sort_by(|x, y| y.0.total_cmp(&x.0));
        let top: Vec<String> = slowest.iter().take(30).map(|(l, at)| format!("{l:.1}@{at:.0}")).collect();
        println!("{} slowest: {}", s.name, top.join(" "));
    }
    let mut report = Report::default();
    let (mut frames, mut early, mut held, mut intervals) = (0, 0, 0, 0);
    let (mut latency, mut lag) = (Vec::new(), Vec::new());
    for (i, &(b0, b1)) in bursts.iter().enumerate() {
        let mine: Vec<_> = shown.iter().filter(|(_, c)| *c >= b0 && *c < b1).collect();
        let starting = mine.iter().filter(|(_, c)| *c < b0 + START).count();
        if i == 0 {
            report.first = starting as f64 / START.as_secs_f64();
            continue;
        }
        frames += mine.len();
        early += starting;
        for pair in mine.windows(2) {
            let gap = pair[1].0 - pair[0].0;
            report.gap = report.gap.max(of(gap));
            intervals += 1;
            held += usize::from(gap > viewer * 3 / 2);
        }
        latency.extend(mine.iter().map(|(v, c)| of(*v - *c)));
        lag.extend(mine.iter().filter(|(_, c)| *c < b0 + START).map(|(v, c)| of(*v - *c)));
    }
    let measured = f64::from(BURSTS - 1);
    report.fps = frames as f64 / (measured * MOTION.as_secs_f64());
    report.start = early as f64 / (measured * START.as_secs_f64());
    report.held = 100. * held as f64 / intervals.max(1) as f64;
    latency.sort_by(f64::total_cmp);
    report.latency = latency.get((latency.len() * 95).div_ceil(100).saturating_sub(1)).copied().unwrap_or(f64::MAX);
    report.worst = latency.last().copied().unwrap_or(f64::MAX);
    report.mean = latency.iter().sum::<f64>() / latency.len().max(1) as f64;
    report.lag = lag.iter().sum::<f64>() / lag.len().max(1) as f64;
    report.changes = rates
        .windows(2)
        .filter(|w| w[0].1 != w[1].1 && bursts[1..].iter().any(|b| w[1].0 >= b.0 && w[1].0 < b.1))
        .count();
    report
}

#[test]
fn cadence_reference() {
    println!(
        "{:<28} {:>7} {:>7} {:>7} {:>7} {:>8} {:>7} {:>8} {:>8} {:>8} {:>8} {:>7}",
        "scenario",
        "fps",
        "low",
        "start",
        "first",
        "gap ms",
        "held%",
        "start ms",
        "mean ms",
        "p95 ms",
        "max ms",
        "changes"
    );
    let mut missed = Vec::new();
    for s in &SCENARIOS {
        let runs: Vec<Report> = (0..RUNS).map(|run| simulate(s, run)).collect();
        let mean = |f: fn(&Report) -> f64| runs.iter().map(f).sum::<f64>() / runs.len() as f64;
        let most = |f: fn(&Report) -> f64| runs.iter().map(f).fold(f64::MIN, f64::max);
        let r = Report {
            fps: mean(|r| r.fps),
            low: runs.iter().map(|r| r.fps).fold(f64::MAX, f64::min),
            start: mean(|r| r.start),
            first: mean(|r| r.first),
            gap: most(|r| r.gap),
            held: mean(|r| r.held),
            latency: mean(|r| r.latency),
            worst: most(|r| r.worst),
            mean: mean(|r| r.mean),
            lag: mean(|r| r.lag),
            changes: runs.iter().map(|r| r.changes).max().unwrap_or(0),
        };
        let b = s.bar;
        let ok = r.fps >= b.fps
            && r.start >= b.start
            && r.first >= b.first
            && r.gap <= b.gap
            && r.latency <= b.latency
            && r.worst <= b.worst;
        println!(
            "{:<28} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>8.1} {:>7.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>7} {}",
            s.name,
            r.fps,
            r.low,
            r.start,
            r.first,
            r.gap,
            r.held,
            r.lag,
            r.mean,
            r.latency,
            r.worst,
            r.changes,
            if ok { "ok" } else { "BELOW BAR" }
        );
        println!(
            "{:<28} {:>7.0} {:>7} {:>7.0} {:>7.0} {:>8.1} {:>7} {:>8} {:>8} {:>8.0} {:>8.0}",
            "  bar", b.fps, "", b.start, b.first, b.gap, "", "", "", b.latency, b.worst
        );
        if !ok {
            missed.push(s.name);
        }
    }
    assert!(missed.is_empty(), "below the bar: {missed:?}");
}
