//! Source-clock model, NOT a TCP implementation. A dirty frame can be admitted
//! between ticks, until replaced by a newer one. No presentation is modeled.
use super::{Adaptive, Flow, timing::Pacer};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(super) fn tick(id: u32, hz: u32) -> Duration {
    Duration::from_nanos(u64::from(id) * 1_000_000_000 / u64::from(hz))
}

pub(super) fn distribution(values: impl Iterator<Item = Duration>) -> String {
    let mut samples: Vec<_> = values.collect();
    if samples.is_empty() {
        return "n/a".into();
    }
    samples.sort_unstable();
    let ms = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1].as_secs_f64() * 1000.;
    format!("{:.3}/{:.3}/{:.3}/{:.3}", ms(50), ms(95), ms(99), ms(100))
}

// Count delivered IDs only. Include drain time and missing slots at either
// end; a late or blocked producer must not make its own target easier.
pub(super) fn report(start: Instant, seconds: u32, fps: u32, delivered: &[Instant], bytes: usize) {
    let slots = seconds * fps;
    let count = delivered.len();
    let elapsed = delivered.last().map_or(0., |last| (*last - start).as_secs_f64()).max(f64::from(seconds));
    println!(
        "ids={count}/{slots} pre_send_skip_pct={:.3} unique_fps={:.2} payload_mbps={:.2} interval_ms={}",
        100. * (1. - count as f64 / f64::from(slots)),
        count as f64 / elapsed,
        bytes as f64 * 8e-6 / elapsed,
        distribution(delivered.windows(2).map(|w| w[1] - w[0]))
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Profile {
    Lan,
    Burst,
    OrderedStall,
    SlowDecode,
}

#[derive(Default)]
struct Trace {
    delivered: Vec<Instant>,
    age: Vec<Duration>,
    queue: Vec<Duration>,
    recovery: Vec<Duration>,
    faults: usize,
    bytes: usize,
    paced: u32,
    blocked: u32,
    peak: usize,
}

fn simulate(fps: u32, ceiling: u32, seconds: u32, mode: Adaptive, credits: u8, profile: Profile) -> (Instant, Trace) {
    let mut flow = Flow::new(mode, credits, ceiling);
    let ms = Duration::from_millis(1);
    let start = Instant::now() + 2 * ms;
    flow.visible(true, start);
    let mut pending = VecDeque::new();
    let (mut wire, mut ordered, mut decoded) = (start, start, start);
    let mut pace = Pacer::new(start);
    let mut free = start;
    let mut next_fault = fps;
    let mut fault = None;
    let mut trace = Trace::default();
    'source: for id in 0..fps * seconds {
        let generated = start + tick(id, fps);
        let expires = start + tick(id + 1, fps);
        let mut now = generated.max(free);
        // Wake on a returned credit or pacing deadline. The source is
        // always changing and supplies its latest ID at acquisition.
        // Ignore sub-microsecond rounding differences between the clocks.
        loop {
            while pending.front().is_some_and(|&(ack, _)| ack <= now) {
                let (ack, cost) = pending.pop_front().unwrap();
                flow.ack(ack, cost, false);
            }
            let deadline = pace.deadline();
            let waiting = flow.waiting(now);
            if !waiting && now >= deadline {
                break;
            }
            now = if waiting { pending.front().unwrap().0.min(now + flow.period()) } else { deadline };
            if now + Duration::from_micros(1) >= expires {
                if waiting {
                    trace.blocked += 1;
                } else {
                    trace.paced += 1;
                }
                continue 'source;
            }
        }
        pace.advance(now, flow.period());
        // Identical synthetic workload across modes: QP changes are NOT
        // assumed to buy a given bitrate or quality on either processor.
        let phase = id % (4 * fps);
        let burst = profile == Profile::Burst && (fps..fps + fps / 4).contains(&phase);
        let bytes = if burst { 1_500_000 } else { 80_000 + (id * 7919 % 40_001) as usize };
        let encode = Duration::from_micros(1250 + u64::from(id * 73 % 501));
        let sent = now + encode;
        free = sent;
        while pending.front().is_some_and(|&(ack, _)| ack <= sent) {
            let (ack, cost) = pending.pop_front().unwrap();
            flow.ack(ack, cost, false);
        }
        flow.sent(sent, bytes, true, encode);
        // 1 Gbit/s goodput, ~2 ms unloaded RTT. Forward delivery remains
        // ordered through jitter and a forced 40 ms head-of-line hold. No
        // inference about loss probability or real TCP retransmission time.
        let wire_wait = wire.saturating_duration_since(sent);
        wire = wire.max(sent) + Duration::from_nanos(bytes as u64 * 8);
        let arrival = wire + Duration::from_micros(750 + u64::from(id * 193 % 501));
        ordered = ordered.max(arrival);
        let mut decode = Duration::from_micros(1250 + u64::from(id * 137 % 501));
        if id >= next_fault && matches!(profile, Profile::OrderedStall | Profile::SlowDecode) {
            next_fault += fps * 4;
            trace.faults += 1;
            fault = Some(generated);
            if profile == Profile::OrderedStall {
                ordered += 40 * ms;
            } else {
                decode += 40 * ms;
            }
        }
        decoded = decoded.max(ordered) + decode;
        let cost = decoded - ordered;
        pending.push_back((decoded + ms, cost));
        trace.peak = trace.peak.max(pending.len());
        trace.bytes += bytes;
        trace.delivered.push(decoded);
        trace.age.push(decoded - generated);
        trace.queue.push(wire_wait + (decoded - (arrival + decode)));
        // From the affected source ID until the first subsequent ID that
        // completes within one source period of admission (not presentation).
        if decoded - now <= tick(1, fps)
            && let Some(at) = fault.take()
        {
            trace.recovery.push(decoded - at);
        }
    }
    (start, trace)
}

#[test]
fn accounting_and_recovery() {
    assert_eq!(distribution((1..=100).map(Duration::from_millis)), "50.000/95.000/99.000/100.000");
    for fps in [60, 120] {
        let (_, trace) = simulate(fps, fps, 4, Adaptive::Off, 2, Profile::OrderedStall);
        assert_eq!(trace.delivered.len() as u32 + trace.paced + trace.blocked, 4 * fps);
        assert!(trace.delivered.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(trace.peak, 2);
        let (_, single) = simulate(fps, fps, 4, Adaptive::Off, 1, Profile::OrderedStall);
        assert!(single.blocked > 0 && single.peak == 1);
        assert_eq!((trace.faults, trace.recovery.len()), (1, 1));
        assert!(trace.recovery[0] > Duration::from_millis(40));
    }
    let (_, repeated) = simulate(120, 120, 12, Adaptive::Detail, 3, Profile::OrderedStall);
    assert_eq!((repeated.faults, repeated.recovery.len()), (3, 3));
    assert!(repeated.recovery.iter().all(|d| *d < Duration::from_secs(4)));
}

#[test]
#[ignore = "synthetic 1 Gbit/s model, real Flow, no sockets"]
fn transport_model() {
    const SECONDS: u32 = 12;
    println!("model 1000 Mbps RTT ~2 ms; ms=p50/p95/p99/max; admitted IDs, no packet drops or presentation");
    for (fps, ceiling) in [(60, 60), (120, 90), (120, 120)] {
        for profile in [Profile::Lan, Profile::Burst, Profile::OrderedStall, Profile::SlowDecode] {
            for (mode, credits) in [
                (Adaptive::Off, 2),
                (Adaptive::Detail, 1),
                (Adaptive::Detail, 2),
                (Adaptive::Detail, 3),
                (Adaptive::Motion, 2),
            ] {
                let (start, t) = simulate(fps, ceiling, SECONDS, mode, credits, profile);
                print!(
                    "model {fps}->{ceiling} {profile:?} {mode:?} cap={credits} peak={} paced={} blocked={} age_ms={} queue_ms={} recovered={}/{} recovery_ms={} ",
                    t.peak,
                    t.paced,
                    t.blocked,
                    distribution(t.age.into_iter()),
                    distribution(t.queue.into_iter()),
                    t.recovery.len(),
                    t.faults,
                    distribution(t.recovery.into_iter())
                );
                report(start, SECONDS, fps, &t.delivered, t.bytes);
            }
        }
    }
}
