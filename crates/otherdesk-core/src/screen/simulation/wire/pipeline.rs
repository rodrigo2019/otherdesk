//! Run the actual sender against a synthetic, latest-only capture. Observe
//! codec calls without draining, discarding packets or making retry decisions.
use super::*;
use otherdesk_platform::{InputInjector, Result as PlatformResult};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

mod stages;

struct Card {
    base: Frame,
    image: Frame,
    start: Instant,
    fps: u32,
    slots: u32,
    next: u32,
    trace: Option<Arc<Mutex<Trace>>>,
}

impl Capture for Card {
    fn refresh_hz(&self) -> Option<u32> {
        Some(self.fps)
    }

    fn next(&mut self, timeout: Duration) -> PlatformResult<bool> {
        let deadline = self.start + tick(self.next, self.fps);
        let enter = Instant::now();
        if let Some(wait) = deadline.checked_duration_since(enter) {
            thread::sleep(wait.min(timeout));
        }
        let selected = Instant::now();
        let id = ((selected - self.start).as_nanos() * u128::from(self.fps) / 1_000_000_000) as u32;
        if id < self.next || id >= self.slots {
            return Ok(false);
        }
        picture(&self.base, &mut self.image, id, self.fps);
        if let Some(trace) = &self.trace {
            let captured = Instant::now();
            trace.lock().unwrap().stages.as_mut().unwrap().captures.push((id, [enter, selected, captured]));
        }
        self.next = id + 1;
        Ok(true)
    }

    fn frame(&self) -> Option<&Frame> {
        (self.next != 0).then_some(&self.image)
    }
}

#[derive(Default)]
struct Trace {
    first_submission: Option<Instant>,
    open_attempts: usize,
    open_errors: usize,
    submitted: usize,
    pending: VecDeque<(u32, bool, Option<stages::Input>)>,
    produced: Vec<(u32, bool, usize)>, // Source ID, keyframe, encoder generation.
    stages: Option<stages::Sender>,
    abandoned: usize,
    errors: usize,
    failed_generation: Option<usize>,
    generations: usize,
    restarts: usize,
    engine: Engine,
}

impl Trace {
    fn abandon(&mut self) {
        self.abandoned += self.pending.len();
        self.pending.clear();
    }
}

struct Observed {
    codecs: Arc<dyn Screens>,
    trace: Arc<Mutex<Trace>>,
}

impl Screens for Observed {
    fn encoder_with(
        &self,
        w: u32,
        h: u32,
        options: &VideoOptions,
        acceleration: Acceleration,
        fps: u32,
    ) -> PlatformResult<Box<dyn Encoder>> {
        let result = self.codecs.encoder_with(w, h, options, acceleration, fps);
        let mut trace = self.trace.lock().unwrap();
        trace.open_attempts += 1;
        let enc = result.inspect_err(|e| {
            trace.open_errors += 1;
            eprintln!("encoder open error {:?} {acceleration:?} {fps} Hz: {e}", options.format);
        })?;
        let timed = trace.stages.is_some();
        Ok(Box::new(Probe { enc, first: true, restarted: false, trace: self.trace.clone(), timed }))
    }

    fn encoder(&self, w: u32, h: u32, options: &VideoOptions) -> PlatformResult<Box<dyn Encoder>> {
        self.codecs.encoder(w, h, options)
    }
    fn decoder(&self, format: VideoFormat) -> PlatformResult<Box<dyn Decoder>> {
        self.codecs.decoder(format)
    }
    fn capture(&self, _: Option<usize>) -> PlatformResult<Box<dyn Capture>> {
        Err(PlatformError::Unsupported)
    }
    fn viewer(&self, _: &str, _: Option<&DesktopId>) -> PlatformResult<Arc<dyn Viewer>> {
        Err(PlatformError::Unsupported)
    }
    fn injector(&self) -> PlatformResult<Box<dyn InputInjector>> {
        Err(PlatformError::Unsupported)
    }
}

struct Probe {
    enc: Box<dyn Encoder>,
    first: bool,
    restarted: bool,
    trace: Arc<Mutex<Trace>>,
    timed: bool,
}

impl Probe {
    // Only metadata is shadowed here. Production References owns the actual
    // key flags and queue. A restart supersedes UNSENT work only.
    fn record(
        &mut self,
        input: Option<(u32, bool)>,
        result: &PlatformResult<Vec<u8>>,
        call: Option<(Instant, Instant)>,
    ) {
        let mut t = self.trace.lock().unwrap();
        if let Some((id, key)) = input {
            self.restarted = self.enc.take_restart();
            if self.first || self.restarted {
                t.abandon();
                t.generations += usize::from(self.first);
                t.restarts += usize::from(self.restarted);
                self.first = false;
                assert!(key || self.restarted, "new encoder did not start with a keyframe");
            }
            t.submitted += 1;
            let stamp = call.map(|(begin, _)| stages::Input {
                begin,
                serial: t.submitted,
                conversion: self.enc.conversion_time(),
                restarted: self.restarted,
            });
            t.pending.push_back((id, key || self.restarted, stamp));
        }
        match result {
            Ok(packet) if !packet.is_empty() => {
                let (id, key, stamp) = t.pending.pop_front().expect("encoder output without an input");
                let generation = t.generations;
                t.produced.push((id, key, generation));
                t.engine = self.enc.engine();
                if let Some((_, end)) = call {
                    let stamp = stamp.unwrap();
                    let buffered = input.is_none() || stamp.serial != t.submitted;
                    let epoch = generation + t.restarts;
                    let engine = t.engine;
                    t.stages.as_mut().unwrap().packets.push(stages::Packet { stamp, end, epoch, engine, buffered });
                }
            }
            Err(e) => {
                t.errors += 1;
                t.failed_generation = Some(t.generations);
                eprintln!("encoder {:?} error (pending={}): {e}", self.enc.engine(), t.pending.len());
                // stream drops this encoder even when a retry is allowed.
                t.abandon();
            }
            _ => {}
        }
    }
}

impl Encoder for Probe {
    fn encode(&mut self, frame: &Frame, key: bool) -> PlatformResult<Vec<u8>> {
        if self.first {
            self.trace.lock().unwrap().first_submission.get_or_insert_with(Instant::now);
        }
        let begin = self.timed.then(Instant::now);
        let result = self.enc.encode(frame, key);
        let call = begin.map(|t| (t, Instant::now()));
        self.record(Some((marker(frame), key)), &result, call);
        result
    }
    fn pending(&mut self) -> PlatformResult<Vec<u8>> {
        let begin = self.timed.then(Instant::now);
        let result = self.enc.pending();
        self.record(None, &result, begin.map(|t| (t, Instant::now())));
        result
    }
    fn take_restart(&mut self) -> bool {
        std::mem::take(&mut self.restarted)
    }
    fn format(&self) -> VideoFormat {
        self.enc.format()
    }
    fn engine(&self) -> Engine {
        self.enc.engine()
    }
    fn conversion_time(&self) -> Option<Duration> {
        self.enc.conversion_time()
    }
    fn sharpen(&mut self, still: bool) {
        self.enc.sharpen(still);
    }
    fn set_qp(&mut self, qp: u8) -> bool {
        self.enc.set_qp(qp)
    }
}

#[test]
fn restart_keeps_prior_output_but_supersedes_buffered_inputs() {
    struct Delayed(u32);
    impl Encoder for Delayed {
        fn encode(&mut self, _: &Frame, _: bool) -> PlatformResult<Vec<u8>> {
            self.0 += 1;
            Ok(if self.0 == 2 { vec![1] } else { vec![] })
        }
        fn take_restart(&mut self) -> bool {
            self.0 == 3
        }
        fn conversion_time(&self) -> Option<Duration> {
            Some(Duration::from_micros(self.0.into()))
        }
        fn pending(&mut self) -> PlatformResult<Vec<u8>> {
            self.0 += 1;
            Ok(vec![3])
        }
    }
    let mut probe =
        Probe { enc: Box::new(Delayed(0)), first: true, restarted: false, trace: Arc::default(), timed: true };
    probe.trace.lock().unwrap().stages = Some(Default::default());
    let base = card(384, 32);
    let mut image = base.clone();
    for id in 1..=3 {
        picture(&base, &mut image, id, 60);
        probe.encode(&image, id == 1).unwrap();
        assert_eq!(probe.take_restart(), id == 3);
        assert!(!probe.take_restart());
    }
    probe.pending().unwrap();
    let trace = probe.trace.lock().unwrap();
    assert_eq!(trace.produced, [(1, true, 1), (3, true, 1)]);
    assert_eq!((trace.abandoned, trace.pending.len(), trace.restarts), (1, 0, 1));
    let packets = &trace.stages.as_ref().unwrap().packets;
    assert_eq!((packets[0].stamp.serial, packets[0].epoch), (1, 1));
    assert_eq!((packets[1].stamp.serial, packets[1].epoch), (3, 2));
    assert_eq!(packets[0].stamp.conversion, Some(Duration::from_micros(1)));
    assert_eq!(packets[1].stamp.conversion, Some(Duration::from_micros(3)));
    assert!(packets.iter().all(|p| p.buffered));
}

#[derive(Default)]
struct Output {
    packets: usize,
    first_packet: Option<Instant>,
    keys: usize,
    gpu: usize,
    errors: usize,
    discarded: usize,
    pending: VecDeque<(u32, usize, usize)>, // ID, generation, wire packet index.
    stages: Option<stages::Receiver>,
    first_images: Vec<(usize, Instant)>,
    times: Vec<Instant>,
    faults: Vec<Instant>,
    decode: Vec<Duration>,
    targets: Vec<(Instant, u32)>,
    decoder: Engine,
    last_engine_change: Option<Instant>,
    fallback_changes: usize,
    decoder_opens: usize,
}

impl Output {
    fn discard_pending(&mut self) {
        self.discarded += self.pending.len();
        self.pending.clear();
    }

    // A frame returned while joining the workers cannot repair a broken
    // stream at the source deadline. Nor can a report reset count as recovery.
    fn terminal(&self, end: Instant, failed_generation: Option<usize>) -> Result<Duration, &'static str> {
        let active = &self.times[..self.times.partition_point(|&t| t < end)];
        let last = *active.last().ok_or("no decoder output before the source deadline")?;
        let tail = end - last;
        if tail >= Duration::from_secs(1) {
            return Err("no decoder output in the final second");
        }
        if self.faults.iter().any(|&t| t >= last && t < end) || self.faults.last() >= self.times.last() {
            return Err("decoder did not recover with an image");
        }
        if let Some(failed) = failed_generation
            && !self.first_images.iter().any(|&(generation, at)| generation > failed && at < end)
        {
            return Err("no image from a replacement encoder before the source deadline");
        }
        Ok(tail)
    }
}

fn decode(
    screens: &Observed,
    updates: mpsc::Receiver<(Instant, ScreenUpdate)>,
    out: Outbox,
    progress: &AtomicUsize,
) -> Output {
    let mut stats = Output {
        stages: screens.trace.lock().unwrap().stages.as_ref().map(|_| Default::default()),
        ..Default::default()
    };
    let mut decoder: Option<Box<dyn Decoder>> = None;
    let mut previous: Option<StreamReport> = None;
    let mut known_encoder = None;
    let mut last_format = None;
    let mut failures = 0u8;
    let mut empty = 0u32;
    let mut last_feedback = None;
    for (arrival, update) in updates {
        let (width, height, keyframe, format, data) = match update {
            ScreenUpdate::Report(r) => {
                // Like watch, remember the last known engine across provisional reports.
                let changed = r.encoder != Engine::Unknown
                    && known_encoder.replace(r.encoder).is_some_and(|old| old != r.encoder);
                if changed || previous.is_some_and(|old| old.codec_fps != r.codec_fps) {
                    decoder = None;
                    stats.discard_pending();
                    last_feedback = None;
                    failures = 0;
                    empty = 0;
                }
                if r.fallback.is_some() && r.fallback != previous.and_then(|old| old.fallback) {
                    stats.fallback_changes += 1;
                }
                if let Some(target) = r.target_fps {
                    stats.targets.push((arrival, target));
                }
                if previous.is_none_or(|old| old.encoder != r.encoder) {
                    stats.last_engine_change = stats.last_engine_change.max(Some(arrival));
                }
                let state = |r: StreamReport| (r.encoder, r.codec_fps, r.target_fps, r.limited_by, r.fallback);
                if previous.map(state) != Some(state(r)) {
                    println!("sender (encoder, codec_hz, target_hz, limit, fallback)={:?}", state(r));
                }
                previous = Some(r);
                continue;
            }
            ScreenUpdate::Video { width, height, keyframe, format, data } => (width, height, keyframe, format, data),
            ScreenUpdate::Idle | ScreenUpdate::Pointer(_) | ScreenUpdate::Monitors { .. } => continue,
            _ => panic!("unexpected update in video-only stream"),
        };
        let (id, key, generation) = screens.trace.lock().unwrap().produced[stats.packets];
        assert_eq!(key, keyframe, "submission FIFO drift on ID {id}");
        stats.first_packet.get_or_insert(arrival);
        stats.keys += usize::from(key);
        stats.packets += 1;
        if last_format != Some(format) {
            last_format = Some(format);
            decoder = None;
            failures = 0;
            empty = 0;
            stats.discard_pending();
        }
        // Like watch, retry on the next packet, even a delta already in flight.
        if decoder.is_none() {
            match screens.codecs.decoder_with(format, Acceleration::Auto) {
                Ok(mut dec) => {
                    let nominal = previous.and_then(|r| r.codec_fps);
                    if let Some(fps) = nominal {
                        dec.set_fps(fps.clamp(1, 120));
                    }
                    decoder = Some(dec);
                    stats.decoder_opens += 1;
                    println!("decoder opened: {format:?} codec_hz={nominal:?}");
                }
                Err(e) => {
                    assert!(previous.is_some(), "decoder open failed before first report: {e}");
                    eprintln!("decoder open error: {e}");
                    stats.decoder = Engine::Unknown;
                }
            }
        }
        stats.pending.push_back((id, generation, stats.packets - 1));
        let (result, begin, end) = if let Some(dec) = decoder.as_mut() {
            let begin = Instant::now();
            let result = dec.decode_video(&data, width.into(), height.into());
            let end = Instant::now();
            stats.decode.push(end - begin);
            let engine = dec.engine();
            if engine != stats.decoder {
                stats.last_engine_change = Some(end);
                stats.decoder = engine;
            }
            (result, begin, end)
        } else {
            let now = Instant::now();
            (Err(PlatformError::Unsupported), now, now)
        };
        if let Some(stages) = &mut stats.stages {
            stages.packets.push((arrival, begin, stats.decoder_opens));
        }
        let error = result.is_err();
        if let Ok(Some(frame)) = result {
            let (expected, source_generation, packet) = stats.pending.pop_front().unwrap();
            if let Some(stages) = &mut stats.stages {
                stages.images.push((packet, packet + 1 != stats.packets, stats.decoder));
            }
            if stats.first_images.last().is_none_or(|&(g, _)| g != source_generation) {
                stats.first_images.push((source_generation, end));
            }
            match frame {
                VideoFrame::Cpu(f) => assert_eq!(marker(&f), expected, "decoded marker out of order"),
                VideoFrame::Gpu(_) => stats.gpu += 1,
            }
            stats.times.push(end);
            progress.fetch_add(1, Ordering::Relaxed);
            failures = 0;
            empty = 0;
        } else {
            empty = empty.saturating_add(1);
            if let Err(e) = result {
                eprintln!("decode error at ID {id}: {e}");
                stats.errors += 1;
                stats.discard_pending();
                failures = failures.saturating_add(1);
            }
            if error || empty > REFINE {
                stats.faults.push(end);
            }
        }
        let failed = decoder.is_none() || failures >= 2 || empty > REFINE;
        let info = FrameFeedback { format, decoder: stats.decoder, failed, scroll_base: false };
        let feedback = (previous.is_some() && (keyframe || last_feedback != Some(info))).then_some(info);
        if feedback.is_some() {
            last_feedback = feedback;
        }
        // Return credit even for buffered packets. No presentation samples.
        out.send(Message::FrameDone {
            decode_us: arrival.elapsed().as_micros().min(u32::MAX.into()) as u32,
            busy: false,
            feedback,
        })
        .unwrap();
        if error {
            decoder = None;
            out.send(Message::Keyframe).unwrap();
        }
    }
    stats
}

const WARMUP: u32 = 2;

struct Window {
    start: Instant,
    seconds: u32,
    fps: u32,
}

impl Window {
    fn end(&self) -> Instant {
        self.start + Duration::from_secs(self.seconds.into())
    }

    // ID coverage uses source slots; throughput uses decoder completion times.
    // Neither boundary depends on when the first picture happened to arrive.
    fn steady<'a>(&self, ids: &[u32], times: &'a [Instant]) -> Option<(usize, u32, &'a [Instant])> {
        if self.seconds <= WARMUP {
            return None;
        }
        let start = self.start + Duration::from_secs(WARMUP.into());
        let sent = ids.len() - ids.partition_point(|&id| id < WARMUP * self.fps);
        let slots = (self.seconds - WARMUP) * self.fps;
        let outputs = &times[times.partition_point(|&t| t < start)..times.partition_point(|&t| t < self.end())];
        Some((sent, slots, outputs))
    }
}

fn summarize(window: Window, stop: Instant, trace: &Trace, stats: Output, acks: usize) {
    let finish = Instant::now();
    let seconds = (finish - window.start).as_secs_f64();
    let slots = window.seconds * window.fps;
    let end = window.end();
    let terminal = stats.terminal(end, trace.failed_generation);
    let mut ids: Vec<_> = trace.produced.iter().map(|p| p.0).collect();
    assert!(ids.windows(2).all(|w| w[0] <= w[1]));
    assert!(ids.last().is_none_or(|&id| id < slots));
    ids.dedup();
    let last = stats.targets.last().map(|&(_, hz)| hz);
    let rates = |samples: &[(Instant, u32)]| {
        let mut hz: Vec<_> = samples.iter().map(|&(_, hz)| hz).collect();
        hz.sort_unstable();
        hz.dedup();
        hz
    };
    let stamp = |t: Option<Instant>| {
        t.map_or_else(|| "n/a".into(), |t| format!("{:.3}", (t - window.start).as_secs_f64() * 1000.))
    };
    let active = stats.times.partition_point(|&t| t < end);
    println!(
        "first_submission_ms={} first_packet_ms={} first_image_ms={} last_active_image_ms={} stop_ms={} shutdown_ms={:.3} drain_images={} encoder_open_attempts={} encoder_open_errors={}",
        stamp(trace.first_submission),
        stamp(stats.first_packet),
        stamp(stats.times.first().copied()),
        stamp(stats.times[..active].last().copied()),
        stamp(Some(stop)),
        (finish - stop).as_secs_f64() * 1000.,
        stats.times.len() - active,
        trace.open_attempts,
        trace.open_errors
    );
    println!(
        "wall_s={seconds:.3} adapted_hz={:?} last_target={last:?} encoder={:?} decoder={:?} keys={} reopens={} internal_restarts={} reported_fallback_changes={} decoder_reopens={} encoder_errors={} decoder_errors={}",
        rates(&stats.targets),
        trace.engine,
        stats.decoder,
        stats.keys,
        trace.generations.saturating_sub(1),
        trace.restarts,
        stats.fallback_changes,
        stats.decoder_opens.saturating_sub(1),
        trace.errors,
        stats.errors
    );
    println!(
        "slots={slots} submissions={} superseded={} encoder_pending={} wire_packets={} wire_fps={:.2} distinct_sent_ids={} pre_send_skip_pct={:.3} acks={acks}",
        trace.submitted,
        trace.abandoned,
        trace.pending.len(),
        stats.packets,
        stats.packets as f64 / seconds,
        ids.len(),
        100. * (1. - ids.len() as f64 / f64::from(slots))
    );
    let count = stats.times.len();
    println!(
        "decoded={count} decoded_fps={:.2} gpu_unverified={} decoder_pending={} decoder_discarded={} decode_ms={} output_interval_ms={} (p50/p95/p99/max; no presentation)",
        count as f64 / seconds,
        stats.gpu,
        stats.pending.len(),
        stats.discarded,
        distribution(stats.decode.iter().copied()),
        distribution(stats.times.windows(2).map(|w| w[1] - w[0]))
    );
    if let Some((sent, expected, outputs)) = window.steady(&ids, &stats.times) {
        let start = window.start + Duration::from_secs(WARMUP.into());
        let reports = &stats.targets[..stats.targets.partition_point(|&(t, _)| t < end)];
        // Carry forward the latest known target at the start of the window.
        let first = reports.partition_point(|&(t, _)| t <= start).saturating_sub(1);
        println!(
            "steady_s=[{WARMUP},{}) target_hz={:?} distinct_sent_ids={sent}/{expected} pre_send_skip_pct={:.3} decoded={} decoded_fps={:.2} output_interval_ms={}",
            window.seconds,
            rates(&reports[first..]),
            100. * (1. - sent as f64 / f64::from(expected)),
            outputs.len(),
            outputs.len() as f64 / f64::from(window.seconds - WARMUP),
            distribution(outputs.windows(2).map(|w| w[1] - w[0]))
        );
        let after: u32 = setting("AFTER", &WARMUP.to_string()).parse().unwrap();
        assert!((WARMUP..window.seconds).contains(&after));
        let boundary = window.start + Duration::from_secs(after.into());
        let first = stats.times.partition_point(|&t| t < boundary);
        if after != WARMUP {
            let sample = &stats.times[first..active];
            let gaps = sample.windows(2).map(|w| w[1] - w[0]);
            println!(
                "comparison_s=[{after},{}) last_engine_change_ms={} decoded={} decoded_fps={:.2} over20={} output_interval_ms={}",
                window.seconds,
                stamp(stats.last_engine_change),
                sample.len(),
                sample.len() as f64 / f64::from(window.seconds - after),
                gaps.clone().filter(|&g| g > Duration::from_millis(20)).count(),
                distribution(gaps)
            );
        }
        if trace.stages.is_some() {
            stages::report(&window, trace, &stats, first..active);
        }
    }
    assert_eq!(trace.submitted, trace.abandoned + trace.pending.len() + trace.produced.len());
    assert_eq!(trace.produced.len(), stats.packets);
    assert_eq!(stats.packets, acks);
    assert_eq!(stats.packets, count + stats.pending.len() + stats.discarded);
    assert!(stop >= end, "source stopped before the requested deadline");
    println!("terminal_gap_ms={:.3}", terminal.expect("unhealthy stream at shutdown").as_secs_f64() * 1000.);
}

fn exercise(request: Request, fps: u32, seconds: u32) {
    let (w, h) = request.most;
    let slots = fps * seconds;
    let screens = Observed { codecs: otherdesk_platform::system_screens().unwrap(), trace: Arc::default() };
    let base = card(w, h);
    let (mut host, mut viewer) = encrypted();
    let closer = host.reader.tcp().try_clone().unwrap();
    let from = FromWatcher {
        no_scroll: AtomicBool::new(true),
        keyframe: AtomicBool::new(true),
        flow: Mutex::new(Flow::new(Adaptive::Detail, request.in_flight, fps.min(60))),
        ..Default::default()
    };
    let (out, messages) = Outbox::channel();
    let (ready, updates) = mpsc::sync_channel(0);
    let progress = AtomicUsize::new(0);
    let image = Frame::new(w, h);
    let trace = (setting("TRACE", "0") == "1").then(|| {
        screens.trace.lock().unwrap().stages = Some(Default::default());
        screens.trace.clone()
    });
    let start = Instant::now();
    let window = Window { start, seconds, fps };
    let capture = Card { base, image, start, fps, slots, next: 0, trace };
    thread::scope(|scope| {
        let writer = scope.spawn(move || {
            for msg in messages {
                write_message(&mut viewer.writer, &msg).unwrap();
            }
            write_message(&mut viewer.writer, &Message::Visible(false)).unwrap();
        });
        let feedback = scope.spawn(|| {
            let mut acks = 0;
            loop {
                match read_message(&mut host.reader).unwrap() {
                    Message::FrameDone { decode_us, feedback, .. } => {
                        let decode = Duration::from_micros(decode_us.into());
                        from.credits().ack(decode, feedback);
                        from.flow().ack(Instant::now(), decode, false);
                        acks += 1;
                    }
                    Message::Keyframe => from.keyframe.store(true, Ordering::SeqCst),
                    Message::Visible(false) => return acks,
                    Message::Input(_) => {
                        *from.input_at.lock().unwrap() = Some(Instant::now());
                        continue;
                    }
                    _ => panic!("unexpected feedback"),
                }
                from.wake.notify_one();
            }
        });
        let reader = scope.spawn(move || {
            loop {
                let update = read_update(&mut viewer.reader).unwrap();
                // No pings in this harness. Idle is a real stream update.
                if matches!(update, ScreenUpdate::Pong) {
                    break;
                }
                ready.send((Instant::now(), update)).unwrap();
            }
        });
        let events = out.clone();
        let receiver = scope.spawn(|| decode(&screens, updates, out, &progress));
        let sender = scope.spawn(|| {
            let video = ToWatcher(Mutex::new(host.writer));
            let result = stream(&screens, Box::new(capture), &video, &from, &request);
            video.put(&ScreenUpdate::Pong).unwrap();
            result
        });
        let (mut last, mut changed) = (0, start);
        let mut heartbeat = start;
        let mut next_report = 30;
        let mut stalled = false;
        for (id, now) in clock(start, 125, seconds) {
            let count = progress.load(Ordering::Relaxed);
            if last != count {
                last = count;
                changed = now;
                if now - heartbeat >= Duration::from_secs(2) {
                    println!("{HEARTBEAT}");
                    heartbeat = now;
                }
                if (now - start).as_secs() >= next_report {
                    println!(
                        "elapsed_s={} decoded={count} avg_fps={:.2}",
                        next_report,
                        count as f64 / (now - start).as_secs_f64()
                    );
                    next_report += 30;
                }
            }
            stalled = now - changed >= Duration::from_secs(5);
            if stalled
                || sender.is_finished()
                || reader.is_finished()
                || receiver.is_finished()
                || feedback.is_finished()
                || writer.is_finished()
            {
                break;
            }
            if events.send(Message::Input(InputEvent::MouseTo { x: id as u16, y: (id >> 16) as u16 })).is_err() {
                break;
            }
        }
        if !stalled && !sender.is_finished() {
            thread::sleep(window.end().saturating_duration_since(Instant::now()).min(tick(1, 125)));
        }
        let stop = Instant::now();
        drop(events);
        from.done.store(true, Ordering::SeqCst);
        from.wake.notify_all();
        if stalled {
            eprintln!("no decoder progress for 5s after {last} outputs");
            let _ = closer.shutdown(Shutdown::Both);
        }
        let result = sender.join().unwrap();
        reader.join().unwrap();
        let stats = receiver.join().unwrap();
        writer.join().unwrap();
        let acks = feedback.join().unwrap();
        let trace = screens.trace.lock().unwrap();
        if let Err(e) = result {
            panic!("stream failed: {e}; encoder opens={} errors={}", trace.open_attempts, trace.open_errors);
        }
        summarize(window, stop, &trace, stats, acks);
        assert!(!stalled);
    });
}

const HEARTBEAT: &str = "stream: decoder progressing";

// Even a scoped thread cannot interrupt a hung native codec. Isolate only
// this ignored test, so a hard timeout cannot terminate unrelated tests.
pub(super) fn run(request: Request, fps: u32, seconds: u32) {
    if setting("WORKER", "0") == "1" {
        return exercise(request, fps, seconds);
    }
    println!(
        "stream {} debug={} protocol={PROTOCOL_VERSION} NODELAY Noise H264 {:?} nominal_hz={fps} seconds={seconds} credits={} tuning={:?}",
        std::env::consts::ARCH,
        cfg!(debug_assertions),
        request.most,
        request.in_flight,
        request.tuning
    );
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([thread::current().name().unwrap(), "--exact", "--ignored", "--nocapture"])
        .env("OTHERDESK_BENCH_WORKER", "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut summarized = false;
        for line in output.lines().map_while(Result::ok) {
            if line == HEARTBEAT {
                let _ = tx.send(());
            } else {
                summarized |= line.starts_with("decoded=");
                println!("{line}");
            }
        }
        summarized
    });
    let deadline = Instant::now() + Duration::from_secs(u64::from(seconds) + 15);
    let mut progress = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if rx.try_iter().count() > 0 {
            progress = Instant::now();
        }
        if Instant::now() >= deadline || progress.elapsed() >= Duration::from_secs(15) {
            let _ = child.kill();
            child.wait().unwrap();
            reader.join().unwrap();
            panic!("stream worker exceeded duration + 15s or stopped making progress for 15s");
        }
        thread::sleep(Duration::from_millis(50));
    };
    let summarized = reader.join().unwrap();
    assert!(status.success(), "stream worker exited with {status}");
    assert!(summarized, "stream worker did not report decoded frames");
}

#[test]
fn terminal_failure_cannot_be_hidden_by_drain() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut stats = Output { times: vec![at(1000), at(3010)], ..Default::default() };
    assert!(stats.terminal(at(3000), None).is_err()); // Last two seconds silent, then a late picture.
    stats.times.insert(1, at(2900));
    stats.faults.push(at(2950));
    assert!(stats.terminal(at(3000), None).is_err()); // Recovered only after the deadline.
    stats.times.insert(2, at(2980));
    stats.pending.push_back((1, 1, 1));
    assert_eq!(stats.terminal(at(3000), None), Ok(Duration::from_millis(20)));
    stats.faults.push(at(3020));
    assert!(stats.terminal(at(3000), None).is_err()); // An error in the drain itself.
}

#[test]
fn steady_uses_source_slots_and_a_fixed_half_open_output_window() {
    let start = Instant::now();
    let window = Window { start, seconds: 4, fps: 120 };
    let times = [1999, 2000, 3800, 3999, 4000, 4020].map(|ms| start + Duration::from_millis(ms));
    let ids = [0, 239, 240, 479];
    assert_eq!(window.steady(&ids, &times), Some((2, 240, &times[1..4])));
    assert_eq!(window.steady(&[], &[]), Some((0, 240, &times[..0])));
    assert!(Window { seconds: 2, ..window }.steady(&ids, &times).is_none());
}

#[test]
fn rejected_encoder_open_is_not_a_restart() {
    let screens = Observed { codecs: Arc::new(otherdesk_platform::MemoryScreens::new()), trace: Arc::default() };
    let options = VideoOptions::default();
    assert!(screens.encoder_with(384, 32, &options, Acceleration::Disabled, 60).is_err());
    let mut enc = screens.encoder_with(384, 32, &options, Acceleration::Auto, 60).unwrap();
    enc.encode(&card(384, 32), true).unwrap();
    let trace = screens.trace.lock().unwrap();
    assert_eq!((trace.open_attempts, trace.open_errors, trace.generations, trace.restarts), (2, 1, 1, 0));
    assert!(trace.failed_generation.is_none());
}

#[test]
fn failed_encode_or_pending_requires_a_new_generation_image_before_drain() {
    let end = Instant::now() + Duration::from_secs(1);
    let last = end - Duration::from_millis(20);
    for pending in [false, true] {
        let screens = Observed { codecs: Arc::new(otherdesk_platform::MemoryScreens::new()), trace: Arc::default() };
        let enc = screens.encoder(384, 32, &VideoOptions::default()).unwrap();
        let mut probe = Probe { enc, first: true, restarted: false, trace: screens.trace.clone(), timed: false };
        probe.record(Some((1, true)), &Ok(vec![1]), None);
        let mut stats = Output { times: vec![last], first_images: vec![(1, last)], ..Default::default() };
        if pending {
            probe.record(Some((2, false)), &Ok(vec![]), None);
            let t = screens.trace.lock().unwrap();
            assert_eq!(t.pending.len(), 1);
            assert!(stats.terminal(end, t.failed_generation).is_ok());
        }
        probe.record((!pending).then_some((2, false)), &Err(PlatformError::Unsupported), None);
        let failed = {
            let t = screens.trace.lock().unwrap();
            assert_eq!((t.submitted, t.produced.len(), t.abandoned, t.pending.len(), t.errors), (2, 1, 1, 0, 1));
            t.failed_generation
        };
        assert!(stats.terminal(end, failed).is_err());
        let mut retry = screens.encoder_with(384, 32, &VideoOptions::default(), Acceleration::Auto, 60).unwrap();
        retry.encode(&card(384, 32), true).unwrap();
        let t = screens.trace.lock().unwrap();
        assert_eq!((t.submitted, t.produced.len(), t.abandoned, t.pending.len()), (3, 2, 1, 0));
        let generation = t.produced[1].2;
        assert!(stats.terminal(end, failed).is_err()); // A new packet alone is not an image.
        stats.times.push(end);
        stats.first_images.push((generation, end));
        assert!(stats.terminal(end, failed).is_err());
        assert!(stats.terminal(end + Duration::from_millis(1), failed).is_ok());
    }
}

#[test]
fn decoder_retries_on_delta_and_resets_only_for_nominal_rate() {
    let screens = Observed { codecs: Arc::new(otherdesk_platform::MemoryScreens::new()), trace: Arc::default() };
    screens.trace.lock().unwrap().stages = Some(Default::default());
    let (tx, updates) = mpsc::channel();
    let (out, messages) = Outbox::channel();
    let base = card(384, 32);
    let mut frame = base.clone();
    // A corrupt packet, an in-flight delta, a pacing change and a codec change.
    for (id, codec, target, keyframe) in
        [(0, 120, 60, true), (1, 120, 60, false), (2, 120, 90, false), (3, 60, 60, true)]
    {
        let report = StreamReport { codec_fps: Some(codec), target_fps: Some(target), ..Default::default() };
        tx.send((Instant::now(), ScreenUpdate::Report(report))).unwrap();
        picture(&base, &mut frame, id, 120);
        let data = if id == 0 { vec![] } else { frame.bgra.clone() };
        let update = ScreenUpdate::Video { width: 384, height: 32, keyframe, format: VideoFormat::default(), data };
        screens.trace.lock().unwrap().produced.push((id, keyframe, 1));
        tx.send((Instant::now(), update)).unwrap();
    }
    drop(tx);
    let stats = decode(&screens, updates, out, &AtomicUsize::new(0));
    assert_eq!((stats.decoder_opens, stats.errors, stats.discarded, stats.times.len()), (3, 1, 1, 3));
    assert_eq!(stats.faults.len(), 1);
    assert_eq!(stats.first_images, [(1, stats.times[0])]);
    assert_eq!(stats.stages.unwrap().images.iter().map(|i| i.0).collect::<Vec<_>>(), [1, 2, 3]);
    let messages: Vec<_> = messages.collect();
    assert_eq!(messages.len(), 5);
    assert!(matches!(messages[1], Message::Keyframe));
    assert!(matches!(messages[2], Message::FrameDone { feedback: None, .. }));
    assert!(matches!(messages[3], Message::FrameDone { feedback: None, .. }));
    assert!(matches!(messages[4], Message::FrameDone { feedback: Some(_), .. }));
}

#[test]
fn known_encoder_change_retires_only_buffered_rx_images_across_unknown() {
    use Engine::{Hardware, Software, Unknown};

    struct Buffered(VecDeque<Frame>);
    impl Decoder for Buffered {
        fn decode(&mut self, data: &[u8], width: u32, height: u32) -> PlatformResult<Option<Frame>> {
            let [id, release] = data else { return Err(PlatformError::Unsupported) };
            let base = card(width, height);
            let mut frame = base.clone();
            picture(&base, &mut frame, u32::from(*id), 60);
            self.0.push_back(frame);
            Ok(if *release == 1 { self.0.pop_front() } else { None })
        }
    }
    struct Codecs;
    impl Screens for Codecs {
        fn decoder(&self, _: VideoFormat) -> PlatformResult<Box<dyn Decoder>> {
            Ok(Box::new(Buffered(VecDeque::new())))
        }
        fn encoder(&self, _: u32, _: u32, _: &VideoOptions) -> PlatformResult<Box<dyn Encoder>> {
            unreachable!()
        }
        fn capture(&self, _: Option<usize>) -> PlatformResult<Box<dyn Capture>> {
            unreachable!()
        }
        fn viewer(&self, _: &str, _: Option<&DesktopId>) -> PlatformResult<Arc<dyn Viewer>> {
            unreachable!()
        }
        fn injector(&self) -> PlatformResult<Box<dyn InputInjector>> {
            unreachable!()
        }
    }

    let screens = Observed { codecs: Arc::new(Codecs), trace: Arc::default() };
    screens.trace.lock().unwrap().stages = Some(Default::default());
    let (tx, updates) = mpsc::channel();
    let (out, messages) = Outbox::channel();
    let send = |id, encoder, target, generation, keyframe, data| {
        let r = StreamReport { encoder, codec_fps: Some(60), target_fps: Some(target), ..Default::default() };
        tx.send((Instant::now(), ScreenUpdate::Report(r))).unwrap();
        let update = ScreenUpdate::Video { width: 384, height: 32, keyframe, format: VideoFormat::default(), data };
        screens.trace.lock().unwrap().produced.push((id, keyframe, generation));
        tx.send((Instant::now(), update)).unwrap();
    };
    // A key, target change, TX generation and Unknown must not flush the three buffered packets.
    send(0, Software, 60, 1, true, vec![0, 1]);
    send(1, Software, 60, 1, false, vec![1, 0]);
    send(2, Software, 30, 1, true, vec![2, 0]);
    send(3, Unknown, 30, 2, false, vec![3, 0]);
    // Same nominal rate, format and TX generation. The new decoder buffers its first delta.
    send(4, Hardware, 30, 2, false, vec![4, 0]);
    send(5, Unknown, 30, 2, false, vec![5, 1]);
    drop(tx);
    let stats = decode(&screens, updates, out, &AtomicUsize::new(0));
    assert_eq!((stats.decoder_opens, stats.errors, stats.discarded, stats.packets), (2, 0, 3, 6));
    assert!(stats.faults.is_empty());
    assert_eq!(stats.times.len(), 2);
    assert_eq!(stats.first_images, [(1, stats.times[0]), (2, stats.times[1])]);
    assert_eq!(stats.pending, [(5, 2, 5)]);
    let stages = stats.stages.unwrap();
    assert_eq!(stages.images, [(0, false, Unknown), (4, true, Unknown)]);
    assert_eq!(stages.packets.iter().map(|p| p.2).collect::<Vec<_>>(), [1, 1, 1, 1, 2, 2]);
    let credits: Vec<_> = messages
        .map(|msg| match msg {
            Message::FrameDone { feedback, .. } => feedback.map(|f| f.failed),
            other => panic!("unexpected message: {other:?}"),
        })
        .collect();
    assert_eq!(credits, [Some(false), None, Some(false), None, Some(false), None]);
}

#[test]
fn only_a_known_encoder_change_breaks_the_error_streak_at_fixed_rate() {
    use Engine::{Hardware, Software, Unknown};
    let screens = Observed { codecs: Arc::new(otherdesk_platform::MemoryScreens::new()), trace: Arc::default() };
    let (tx, updates) = mpsc::channel();
    let (out, mut messages) = Outbox::channel();
    for (id, encoder) in [Software, Unknown, Hardware, Hardware].into_iter().enumerate() {
        let r = StreamReport { encoder, codec_fps: Some(60), ..Default::default() };
        tx.send((Instant::now(), ScreenUpdate::Report(r))).unwrap();
        let update = ScreenUpdate::Video {
            width: 384,
            height: 32,
            keyframe: true,
            format: VideoFormat::default(),
            data: vec![],
        };
        screens.trace.lock().unwrap().produced.push((id as u32, true, 1));
        tx.send((Instant::now(), update)).unwrap();
    }
    drop(tx);
    let stats = decode(&screens, updates, out, &AtomicUsize::new(0));
    assert_eq!((stats.errors, stats.discarded, stats.faults.len()), (4, 4, 4));
    for expected in [false, true, false, true] {
        let Message::FrameDone { feedback: Some(info), .. } = messages.next().unwrap() else { panic!() };
        assert_eq!(info.failed, expected);
        assert!(matches!(messages.next(), Some(Message::Keyframe)));
    }
    assert!(messages.next().is_none());
}
