//! Optional, local timestamps only. Join after shutdown, never by output ordinal
//! alone: one capture can have many submissions, and either FIFO can lose work.
use super::*;

pub(super) struct Input {
    pub serial: usize,
    pub begin: Instant,
    pub conversion: Option<Duration>,
    pub restarted: bool,
}

pub(super) struct Packet {
    pub stamp: Input,
    pub end: Instant,
    pub epoch: usize,
    pub engine: Engine,
    pub buffered: bool,
}

#[derive(Default)]
pub(super) struct Sender {
    pub captures: Vec<(u32, [Instant; 3])>,
    pub packets: Vec<Packet>,
}

#[derive(Default)]
pub(super) struct Receiver {
    pub packets: Vec<(Instant, Instant, usize)>, // Read, decode start, decoder generation.
    pub images: Vec<(usize, bool, Engine)>,      // Original packet, buffered, output engine.
}

const N: usize = 9;
const LIMIT: i64 = 20_000_000; // ns, strictly greater, before rounding

struct Image {
    id: u32,
    capture: usize,
    serial: usize,
    packet: usize,
    epochs: (usize, usize),
    engines: (Engine, Engine),
    buffered: bool,
    conversion: Option<Duration>,
    at: [Instant; N],
}

fn image(window: &Window, trace: &Trace, stats: &Output, i: usize) -> Image {
    let tx = trace.stages.as_ref().unwrap();
    let rx = stats.stages.as_ref().unwrap();
    let (packet, delayed, decoder) = rx.images[i];
    let id = trace.produced[packet].0;
    let capture = tx.captures.binary_search_by_key(&id, |c| c.0).unwrap();
    let [enter, selected, captured] = tx.captures[capture].1;
    let slot = window.start + tick(id, window.fps);
    let p = &tx.packets[packet];
    let (read, decode, generation) = rx.packets[packet];
    let at = [slot, enter, selected, captured, p.stamp.begin, p.end, read, decode, stats.times[i]];
    // Card::next can enter before the selected slot is due.
    assert!(slot <= selected && at[1..].is_sorted());
    Image {
        id,
        capture,
        serial: p.stamp.serial,
        packet,
        epochs: (p.epoch, generation),
        engines: (p.engine, decoder),
        buffered: delayed || p.buffered,
        conversion: p.stamp.conversion.filter(|&t| !p.stamp.restarted && t <= p.end - p.stamp.begin),
        at,
    }
}

// Signed differences of durations, not an extra timestamp or MFT-only time.
fn split(a: Option<Duration>, b: Option<Duration>, encode_delta: i64) -> Option<[i64; 2]> {
    let conversion = b?.as_nanos() as i64 - a?.as_nanos() as i64;
    Some([conversion, encode_delta - conversion])
}

#[derive(Default)]
struct Split {
    measured: usize,
    slow: usize,
    grow: [usize; 2],
    shrink: [usize; 2],
    larger: [usize; 2],
}

impl Split {
    fn add(&mut self, delta: [i64; 2], slow: bool) {
        self.measured += 1;
        if slow {
            self.slow += 1;
            for i in 0..2 {
                self.grow[i] += usize::from(delta[i] >= 1_000_000);
                self.shrink[i] += usize::from(delta[i] <= -1_000_000);
                self.larger[i] += usize::from(delta[i] > delta[1 - i].max(0));
            }
        }
    }
}

struct Example {
    gaps: [i64; N],
    ids: (u32, u32),
    delta: Option<[i64; 2]>,
}

// For the same two images throughout, delta = change in stage residence time.
// An earlier crossing can be cancelled and a later stage cross again.
#[derive(Default)]
struct Counts {
    pairs: usize,
    slow: usize,
    first: [usize; N],
    final_crossing: [usize; N],
    grow: [usize; N],
    shrink: [usize; N],
    examples: Vec<Example>,
}

impl Counts {
    fn add(&mut self, gaps: [i64; N], a: u32, b: u32, delta: Option<[i64; 2]>) {
        self.pairs += 1;
        if gaps[N - 1] <= LIMIT {
            return;
        }
        self.slow += 1;
        self.first[gaps.iter().position(|&g| g > LIMIT).unwrap()] += 1;
        self.final_crossing[gaps.iter().rposition(|&g| g <= LIMIT).map_or(0, |i| i + 1)] += 1;
        for i in 1..N {
            let delta = gaps[i] - gaps[i - 1];
            self.grow[i] += usize::from(delta >= 1_000_000);
            self.shrink[i] += usize::from(delta <= -1_000_000);
        }
        self.examples.push(Example { gaps, ids: (a, b), delta });
    }

    fn print(mut self, group: &str) {
        if self.pairs == 0 {
            return;
        }
        println!(
            "{group} over20={}/{} first={:?} final_crossing={:?} grow_ge1ms={:?} shrink_ge1ms={:?}",
            self.slow, self.pairs, self.first, self.final_crossing, self.grow, self.shrink
        );
        self.examples.sort_unstable_by_key(|e| -e.gaps[N - 1]);
        for Example { gaps, ids: (a, b), delta } in self.examples.iter().take(3) {
            let ms = |ns: i64| ns as f64 / 1e6;
            let parts = delta.map(|d| d.map(ms));
            println!("{group} ids={a}->{b} intervals_ms={:.3?} encode_delta_ms={parts:.3?}", gaps.map(ms));
        }
    }
}

pub(super) fn report(window: &Window, trace: &Trace, stats: &Output, range: std::ops::Range<usize>) {
    assert_eq!(trace.stages.as_ref().unwrap().packets.len(), stats.packets);
    assert_eq!(stats.stages.as_ref().unwrap().images.len(), stats.times.len());
    let mut groups: [Counts; 4] = Default::default();
    let mut parts = Split::default();
    let (mut missed, mut skipped, mut repeats, mut buffered, mut transitions) = (0, 0, 0, 0, 0);
    let mut images = range.map(|i| image(window, trace, stats, i));
    let Some(mut a) = images.next() else { return };
    let engines = a.engines;
    for b in images {
        let slots = (b.id - a.id) as usize;
        let captures = b.capture - a.capture;
        missed += slots - captures;
        skipped += captures.saturating_sub(1);
        repeats += usize::from(slots == 0);
        let transition = a.epochs != b.epochs || a.engines != b.engines;
        transitions += usize::from(transition);
        let delayed = a.buffered || b.buffered;
        buffered += usize::from(delayed);
        let special = transition || delayed || b.serial != a.serial + 1 || b.packet != a.packet + 1 || slots == 0;
        let group = 2 * usize::from(special) + usize::from(slots > 1);
        let gaps = std::array::from_fn(|j| b.at[j].checked_duration_since(a.at[j]).unwrap().as_nanos() as i64);
        let delta = if group == 0 { split(a.conversion, b.conversion, gaps[5] - gaps[4]) } else { None };
        if let Some(d) = delta {
            parts.add(d, gaps[N - 1] > LIMIT);
        }
        groups[group].add(gaps, a.id, b.id, delta);
        a = b;
    }
    println!(
        "steady_trace first_engines={engines:?} transitions={transitions} buffered_pairs={buffered} repeated_ids={repeats} uncaptured_slots={missed} captured_not_output={skipped}"
    );
    println!("over20 stages=[slot,enter,selected,captured,encode,packet,read,decode,image]");
    println!(
        "consecutive encode_split=[conversion,rest] measured={}/{} measured_over20={}/{} grow_ge1ms={:?} shrink_ge1ms={:?} larger_positive={:?}",
        parts.measured, groups[0].pairs, parts.slow, groups[0].slow, parts.grow, parts.shrink, parts.larger
    );
    for (counts, group) in groups.into_iter().zip(["consecutive", "slot_gap", "exceptional", "exceptional_gap"]) {
        counts.print(group);
    }
}

#[test]
fn crossing_can_recover_and_recur_and_twenty_is_not_slow() {
    let mut counts = Counts::default();
    for ms in [[16, 22, 22, 22, 22, 17, 21, 21, 23], [16, 16, 16, 16, 16, 24, 20, 20, 20]] {
        counts.add(ms.map(|x| x * 1_000_000), 1, 2, None);
    }
    assert_eq!((counts.pairs, counts.slow), (2, 1));
    assert_eq!((counts.first[1], counts.final_crossing[6]), (1, 1));
    assert_eq!(counts.grow, [0, 1, 0, 0, 0, 0, 1, 0, 1]);
    assert_eq!(counts.shrink, [0, 0, 0, 0, 0, 1, 0, 0, 0]);
}

#[test]
fn conversion_and_rest_can_offset_each_other_and_missing_is_not_zero() {
    let short = Some(Duration::from_millis(1));
    let long = Some(Duration::from_millis(4));
    assert_eq!(split(None, long, 0), None);
    assert_eq!(split(short, None, 0), None);
    assert_eq!(split(short, long, 2_000_000), Some([3_000_000, -1_000_000]));
    assert_eq!(split(long, short, -2_000_000), Some([-3_000_000, 1_000_000]));
}

#[test]
fn repeated_source_uses_the_original_packet_even_when_decode_is_delayed() {
    let start = Instant::now();
    let window = Window { start, seconds: 4, fps: 60 };
    let at = |ms| start + Duration::from_millis(ms);
    let mut tx = Sender { captures: vec![(0, [start; 3])], ..Default::default() };
    let mut rx = Receiver::default();
    for i in 0..3 {
        let t = i as u64 * 10;
        let stamp = Input { begin: at(t), serial: i + 1, conversion: None, restarted: false };
        tx.packets.push(Packet { stamp, end: at(t + 1), epoch: i + 1, engine: Engine::Software, buffered: false });
        rx.packets.push((at(t + 2), at(t + 3), (i + 1).min(2)));
    }
    // Packet 0 discarded. Packet 2 releases packet 1, but remains pending itself.
    rx.images.push((1, true, Engine::Hardware));
    let trace = Trace { produced: vec![(0, true, 1); 3], stages: Some(tx), ..Default::default() };
    let stats = Output { times: vec![at(24)], stages: Some(rx), ..Default::default() };
    let frame = image(&window, &trace, &stats, 0);
    assert_eq!((frame.serial, frame.epochs, frame.buffered), (2, (2, 2), true));
    assert_eq!(frame.at[4..], [at(10), at(11), at(12), at(13), at(24)]);
}
