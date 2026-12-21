//! Motion after stillness through the real pipeline: two paired nodes on
//! localhost, the real sender loop, transport, flow control and frame rate
//! policy, and the viewer's decoding. A scripted 120 Hz screen stays still
//! for a second, then moves for 1.5 s (text scrolling, or a window dragged
//! sideways), six times. Each picture is stamped with its number, so the
//! viewer can tell which one arrived and when. By default the codecs are
//! stand-ins with hardware-like timing, and the test fails when one misses
//! its bar; MOTION_START_CODEC=real uses this computer's. Ignored by
//! default; docs/DEVELOPMENT.md lists the other settings.
//!
//! cargo test --release -p otherdesk-core --lib -- --ignored --nocapture --test-threads=1 motion_start::motion_start
use super::*;
use crate::node::{
    Node, NodeConfig,
    tests::{pair, wait_for},
};
use otherdesk_platform::{InputInjector, MemoryDesktops, MemoryScreens, Result as PlatformResult};

const HZ: u32 = 120;
const STILL: Duration = Duration::from_millis(1000);
const MOTION: Duration = Duration::from_millis(1500);
const BURSTS: usize = 6;
const START: Duration = Duration::from_millis(300);
const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
/// Picture numbers are 12 bits in squares this big along the top.
const SQUARE: usize = 16;
const BITS: usize = 12;

fn refresh() -> Duration {
    Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(HZ)))
}

/// White pages of dark word shapes: about as hard to encode as text.
fn page() -> Frame {
    let mut frame = Frame::filled(WIDTH, HEIGHT, [250, 250, 250, 255]);
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let stride = WIDTH as usize * 4;
    for line in (2 * SQUARE..HEIGHT as usize - 14).step_by(18) {
        let mut x = 20 + (random() % 40) as usize;
        while x < WIDTH as usize - 80 {
            let letters = 2 + (random() % 9) as usize;
            for _ in 0..letters {
                let shape = random();
                for dy in 0..11 {
                    for dx in 0..7 {
                        if (shape >> ((dy * 7 + dx) % 64)) & 1 == 1 {
                            let at = (line + dy) * stride + (x + dx) * 4;
                            frame.bgra[at..at + 3].fill(30);
                        }
                    }
                }
                x += 8;
            }
            x += 6 + (random() % 6) as usize;
        }
    }
    frame
}

fn stamp(frame: &mut Frame, id: usize) {
    let stride = frame.width as usize * 4;
    for row in frame.bgra.chunks_exact_mut(stride).take(SQUARE) {
        for bit in 0..BITS {
            let on = id & (1 << bit) != 0;
            row[bit * SQUARE * 4..(bit + 1) * SQUARE * 4].fill(if on { 255 } else { 0 });
        }
    }
}

fn read_stamp(frame: &Frame) -> usize {
    let stride = frame.width as usize * 4;
    (0..BITS)
        .filter(|bit| frame.bgra[SQUARE / 2 * stride + (bit * SQUARE + SQUARE / 2) * 4] > 127)
        .fold(0, |id, bit| id | 1 << bit)
}

/// The screen's script: when each picture appears, by number. Number 0 is
/// the still picture before the first motion.
struct Script {
    start: Mutex<Instant>,
    page: Frame,
    // A window dragged sideways over the page instead of the page scrolling.
    window: bool,
}

impl Script {
    fn picture(&self, id: usize) -> Frame {
        let mut frame = self.page.clone();
        let stride = WIDTH as usize * 4;
        if self.window {
            // 640x400 of the page's own text, dragged 9 px a frame, back
            // and forth: a window doesn't jump across the screen.
            let (w, h, y0) = (640usize, 400usize, 300usize);
            let span = WIDTH as usize - w - 80;
            let at = id * 9 % (2 * span);
            let x0 = 40 + if at < span { at } else { 2 * span - at };
            for y in 0..h {
                let to = (y0 + y) * stride + x0 * 4;
                let from = (2 * SQUARE + 40 + y) * stride + 200 * 4;
                frame.bgra.copy_within(from..from + w * 4, to);
                // A border, so the window reads as one.
                for x in [0, w - 1] {
                    frame.bgra[to + x * 4..to + x * 4 + 4].copy_from_slice(&[90, 60, 30, 255]);
                }
            }
        } else {
            let top = 2 * SQUARE * stride;
            frame.bgra[top..].rotate_left((id * 3 % (HEIGHT as usize - 2 * SQUARE)) * stride);
        }
        stamp(&mut frame, id);
        frame
    }
}

impl Script {
    fn start(&self) -> Instant {
        *self.start.lock().unwrap()
    }

    fn bursts(&self) -> Vec<(Instant, Instant)> {
        let start = self.start();
        (0..BURSTS as u32).map(|i| start + STILL + (STILL + MOTION) * i).map(|b| (b, b + MOTION)).collect()
    }

    /// The newest picture at `t`, and when it appeared.
    fn newest(&self, t: Instant) -> (usize, Instant) {
        let per = MOTION.as_nanos() / refresh().as_nanos();
        let mut newest = (0, self.start());
        for (i, (b0, b1)) in self.bursts().into_iter().enumerate() {
            if t < b0 {
                break;
            }
            let n = ((t.min(b1 - Duration::from_nanos(1)) - b0).as_nanos() / refresh().as_nanos()).min(per - 1);
            newest = (1 + i * per as usize + n as usize, b0 + refresh() * n as u32);
        }
        newest
    }

    fn appeared(&self, id: usize) -> Instant {
        if id == 0 {
            return self.start();
        }
        let per = (MOTION.as_nanos() / refresh().as_nanos()) as usize;
        let (i, n) = ((id - 1) / per, (id - 1) % per);
        self.bursts()[i].0 + refresh() * n as u32
    }

    fn end(&self) -> Instant {
        self.bursts().last().unwrap().1
    }
}

/// Blocks until the script's next picture, as a desktop duplication does.
struct Scripted {
    script: Arc<Script>,
    seen: Option<usize>,
    frame: Option<Frame>,
}

impl Capture for Scripted {
    fn next(&mut self, timeout: Duration) -> PlatformResult<bool> {
        // A new picture wakes it at once; a timeout only on a tick of the
        // system timer, in whole milliseconds, as with DXGI.
        let tick = Duration::from_micros(15_625);
        let ms = Duration::from_millis(timeout.as_millis() as u64);
        let until = Instant::now() + tick * ms.as_nanos().div_ceil(tick.as_nanos()) as u32;
        loop {
            let now = Instant::now();
            let (id, _) = self.script.newest(now);
            if self.seen != Some(id) {
                self.seen = Some(id);
                self.frame = Some(self.script.picture(id));
                return Ok(true);
            }
            if now >= until {
                return Ok(false);
            }
            let next = self.script.bursts().into_iter().find_map(|(b0, b1)| {
                if now < b0 {
                    return Some(b0);
                }
                let n = (now - b0).as_nanos() / refresh().as_nanos() + 1;
                let at = b0 + refresh() * n as u32;
                (at < b1).then_some(at)
            });
            let wake = next.unwrap_or(until).min(until);
            std::thread::sleep(wake.saturating_duration_since(now));
        }
    }

    fn frame(&self) -> Option<&Frame> {
        self.frame.as_ref()
    }

    fn refresh_hz(&self) -> Option<u32> {
        Some(HZ)
    }
}

/// What the codecs did: when each call ended, how long it took, the
/// bytes it made and on what.
#[derive(Default)]
struct Calls(Mutex<Vec<(Instant, Duration, usize, Engine)>>, Mutex<usize>, Mutex<Vec<Instant>>);

impl Calls {
    fn add(&self, start: Instant, bytes: usize, engine: Engine) {
        let end = Instant::now();
        self.0.lock().unwrap().push((end, end - start, bytes, engine));
    }
    fn key(&self) {
        self.2.lock().unwrap().push(Instant::now());
    }
    /// A call that gave nothing back: the codec holds that picture.
    fn empty(&self) {
        *self.1.lock().unwrap() += 1;
    }
}

struct Timed<T>(T, Arc<Calls>);

impl Encoder for Timed<Box<dyn Encoder>> {
    fn take_restart(&mut self) -> bool {
        let restarted = self.0.take_restart();
        if restarted {
            println!("  (encoder restarted)");
        }
        restarted
    }
    fn accepts_texture(&self) -> bool {
        self.0.accepts_texture()
    }
    fn engine(&self) -> Engine {
        self.0.engine()
    }
    fn conversion_time(&self) -> Option<Duration> {
        self.0.conversion_time()
    }
    fn encode_video(&mut self, frame: &VideoFrame, keyframe: bool) -> PlatformResult<Vec<u8>> {
        if keyframe {
            self.1.key();
        }
        let start = Instant::now();
        let data = self.0.encode_video(frame, keyframe)?;
        self.1.add(start, data.len(), self.0.engine());
        if data.is_empty() {
            self.1.empty();
        }
        Ok(data)
    }
    fn encode(&mut self, frame: &Frame, keyframe: bool) -> PlatformResult<Vec<u8>> {
        if keyframe {
            self.1.key();
        }
        let start = Instant::now();
        let data = self.0.encode(frame, keyframe)?;
        self.1.add(start, data.len(), self.0.engine());
        if data.is_empty() {
            self.1.empty();
        }
        Ok(data)
    }
    fn pending(&mut self) -> PlatformResult<Vec<u8>> {
        let start = Instant::now();
        let data = self.0.pending()?;
        if !data.is_empty() {
            // Marked as no engine: a held picture coming out later.
            self.1.add(start, data.len(), Engine::Unknown);
        }
        Ok(data)
    }
    fn sharpen(&mut self, still: bool) {
        self.0.sharpen(still);
    }
    fn set_qp(&mut self, qp: u8) -> bool {
        self.0.set_qp(qp)
    }
    fn format(&self) -> VideoFormat {
        self.0.format()
    }
}

impl Decoder for Timed<Box<dyn Decoder>> {
    fn set_fps(&mut self, fps: u32) {
        self.0.set_fps(fps);
    }
    fn engine(&self) -> Engine {
        self.0.engine()
    }
    fn conversion_time(&self) -> Option<Duration> {
        self.0.conversion_time()
    }
    fn decode_video(&mut self, data: &[u8], width: u32, height: u32) -> PlatformResult<Option<VideoFrame>> {
        let start = Instant::now();
        let frame = self.0.decode_video(data, width, height)?;
        self.1.add(start, data.len(), self.0.engine());
        if frame.is_none() {
            self.1.empty();
        }
        Ok(frame)
    }
    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> PlatformResult<Option<Frame>> {
        let start = Instant::now();
        let frame = self.0.decode(data, width, height)?;
        self.1.add(start, data.len(), self.0.engine());
        if frame.is_none() {
            self.1.empty();
        }
        Ok(frame)
    }
}

fn summary(all: &Calls) -> String {
    let empty = *all.1.lock().unwrap();
    let calls = all.0.lock().unwrap();
    let mut times: Vec<f64> = calls.iter().map(|c| c.1.as_secs_f64() * 1000.).collect();
    times.sort_by(f64::total_cmp);
    let at = |p: usize| times.get((times.len() * p).div_ceil(100).saturating_sub(1)).copied().unwrap_or(0.);
    // When each engine took over, and when the slowest call came, in ms
    // from the first call.
    let first = calls.first().map(|c| c.0);
    let since = |t: Instant| first.map_or(0, |f| t.saturating_duration_since(f).as_millis());
    let mut engines: Vec<(u128, Engine)> = Vec::new();
    for c in calls.iter().filter(|c| c.3 != Engine::Unknown) {
        if engines.last().is_none_or(|e| e.1 != c.3) {
            engines.push((since(c.0), c.3));
        }
    }
    let slowest = calls.iter().max_by_key(|c| c.1).map_or(0, |c| since(c.0));
    // Pictures the size of a keyframe of the whole screen.
    let huge = calls.iter().filter(|c| c.2 > 512 * 1024).count();
    format!(
        "{} calls ({empty} gave nothing, {huge} over 512 KB) on {engines:?}, ms p50 {:.1} p95 {:.1} max {:.1} at {slowest}",
        times.len(),
        at(50),
        at(95),
        at(100)
    )
}

/// Stands in for a hardware codec where this computer has none: it takes a
/// set time per picture, longer while clocks wake after a still screen,
/// and makes pictures of a set size, bigger as motion starts. It carries
/// only the picture's number.
#[derive(Clone, Copy)]
struct Synthetic {
    encode: f64,
    decode: f64,
    /// How many times longer the first pictures after stillness take.
    cold: f64,
    kb: f64,
}

/// Pictures after this long without work find the clocks down.
const WAKE: Duration = Duration::from_millis(300);
/// Clocks are up again this long after work resumes.
const RAMP: f64 = 150.;

struct Clock {
    last_work: Option<Instant>,
    last_change: Option<Instant>,
    woke: Instant,
    began: Instant,
    last: Option<usize>,
}

impl Clock {
    fn new() -> Self {
        Self { last_work: None, last_change: None, woke: Instant::now(), began: Instant::now(), last: None }
    }
    /// How much slower than normal this picture is, and how much bigger:
    /// three times as motion starts, a fortieth for the same picture again.
    /// Clocks follow work, any work: the same picture again keeps them up
    /// as well as a new one.
    fn factor(&mut self, id: usize, cold: f64) -> (f64, f64) {
        let now = Instant::now();
        if self.last_work.is_none_or(|t| now - t > WAKE) {
            self.woke = now;
        }
        self.last_work = Some(now);
        let size = if self.last == Some(id) {
            1. / 40.
        } else {
            if self.last_change.is_none_or(|t| now - t > WAKE) {
                self.began = now;
            }
            self.last_change = Some(now);
            self.last = Some(id);
            if now - self.began < Duration::from_millis(50) { 3. } else { 1. }
        };
        let warm = ((now - self.woke).as_secs_f64() * 1000. / RAMP).clamp(0., 1.);
        (cold + (1. - cold) * warm, size)
    }
}

fn busy(ms: f64) {
    let until = Instant::now() + Duration::from_secs_f64(ms.max(0.) / 1000.);
    if ms > 2. {
        std::thread::sleep(Duration::from_secs_f64((ms - 1.5) / 1000.));
    }
    while Instant::now() < until {
        std::hint::spin_loop();
    }
}

struct SyntheticEncoder(Synthetic, Clock);

impl Encoder for SyntheticEncoder {
    fn engine(&self) -> Engine {
        Engine::Hardware
    }
    fn encode(&mut self, frame: &Frame, _keyframe: bool) -> PlatformResult<Vec<u8>> {
        let id = read_stamp(frame);
        let (factor, size) = self.1.factor(id, self.0.cold);
        busy(self.0.encode * factor);
        let mut data = vec![0u8; ((self.0.kb * size * 1024.) as usize).max(4)];
        data[..4].copy_from_slice(&(id as u32).to_le_bytes());
        Ok(data)
    }
    fn format(&self) -> VideoFormat {
        VideoFormat { codec: VideoCodec::H264, full_chroma: false }
    }
}

struct SyntheticDecoder(Synthetic, Clock);

impl Decoder for SyntheticDecoder {
    fn engine(&self) -> Engine {
        Engine::Hardware
    }
    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> PlatformResult<Option<Frame>> {
        let id = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
        let (factor, _) = self.1.factor(id, self.0.cold);
        busy(self.0.decode * factor);
        let mut frame = Frame::filled(width.min(256), height.min(SQUARE as u32), [0, 0, 0, 255]);
        stamp(&mut frame, id);
        Ok(Some(frame))
    }
}

/// The pictures shown, each when it first came, and when every picture
/// was shown, repeats too.
#[derive(Default)]
struct Sink(Mutex<Vec<(usize, Instant)>>, Mutex<Vec<Instant>>);

impl Sink {
    fn got(&self, id: usize, time: Instant) {
        self.1.lock().unwrap().push(time);
        let mut shown = self.0.lock().unwrap();
        if shown.last().is_none_or(|s| s.0 != id) {
            shown.push((id, time));
        }
    }
}

impl Viewer for Sink {
    fn show(&self, frame: Frame) {
        self.got(read_stamp(&frame), Instant::now());
    }
    /// A window draws a decoded texture as it is: read only the mark of
    /// one, not the whole picture.
    fn present_video(&self, frame: VideoFrame, done: Box<dyn FnOnce(bool) + Send>) {
        let time = Instant::now();
        match frame {
            VideoFrame::Cpu(f) => self.got(read_stamp(&f), time),
            VideoFrame::Gpu(f) => {
                let Ok(luma) = f.top_luma(SQUARE as u32) else { return done(false) };
                let width = f.width as usize;
                let id = (0..BITS)
                    .filter(|bit| luma[SQUARE / 2 * width + bit * SQUARE + SQUARE / 2] > 127)
                    .fold(0, |id, bit| id | 1 << bit);
                self.got(id, time);
            }
        }
        done(true);
    }
    fn refresh_hz(&self) -> Option<u32> {
        Some(HZ)
    }
    fn status(&self, _: &str) {}
    fn signal(&self, signal: Option<otherdesk_platform::Signal>) {
        if std::env::var_os("MOTION_START_SIGNAL").is_some()
            && let Some(signal) = signal
        {
            println!("  signal: {}", signal.detail);
        }
    }
    fn set_input(&self, _: Option<otherdesk_platform::InputSink>) {}
}

struct Local {
    script: Arc<Script>,
    memory: MemoryScreens,
    sink: Arc<Sink>,
    codecs: Arc<dyn Screens>,
    encodes: Arc<Calls>,
    decodes: Arc<Calls>,
    synthetic: Option<Synthetic>,
}

impl Screens for Local {
    fn capture(&self, _: Option<usize>) -> PlatformResult<Box<dyn Capture>> {
        Ok(Box::new(Scripted { script: self.script.clone(), seen: None, frame: None }))
    }
    fn encoder(&self, w: u32, h: u32, options: &VideoOptions) -> PlatformResult<Box<dyn Encoder>> {
        println!("  encoder {w}x{h} {:?}", options.format);
        let encoder: Box<dyn Encoder> = match self.synthetic {
            Some(s) if options.format.codec == VideoCodec::H264 && !options.format.full_chroma => {
                Box::new(SyntheticEncoder(s, Clock::new()))
            }
            Some(_) => return Err(PlatformError::Os("only plain H.264 here".into())),
            None => self.codecs.encoder(w, h, options)?,
        };
        Ok(Box::new(Timed(encoder, self.encodes.clone())))
    }
    fn decoder(&self, format: VideoFormat) -> PlatformResult<Box<dyn Decoder>> {
        println!("  decoder {:?} {:?}", format.codec, format.full_chroma);
        let decoder: Box<dyn Decoder> = match self.synthetic {
            Some(s) => Box::new(SyntheticDecoder(s, Clock::new())),
            None => self.codecs.decoder(format)?,
        };
        Ok(Box::new(Timed(decoder, self.decodes.clone())))
    }
    fn viewer(&self, _: &str, _: Option<&DesktopId>) -> PlatformResult<Arc<dyn Viewer>> {
        Ok(self.sink.clone())
    }
    fn injector(&self) -> PlatformResult<Box<dyn InputInjector>> {
        self.memory.injector()
    }
}

#[derive(Default)]
struct Burst {
    fps: f64,
    start: f64,
    gap: f64,
    held: f64,
    mean: f64,
    p95: f64,
    worst: f64,
}

fn measure(script: &Script, shown: &[(usize, Instant)]) -> Vec<Burst> {
    let held_after = refresh() * 3 / 2;
    let ms = |d: Duration| d.as_secs_f64() * 1000.;
    script
        .bursts()
        .into_iter()
        .map(|(b0, b1)| {
            // Pictures that appeared during this motion, as the viewer got them.
            let mine: Vec<(Instant, Instant)> = shown
                .iter()
                .map(|&(id, at)| (script.appeared(id), at))
                .filter(|&(appeared, _)| appeared >= b0 && appeared < b1)
                .collect();
            let early = mine.iter().filter(|(appeared, _)| *appeared < b0 + START).count();
            let mut delays: Vec<f64> = mine.iter().map(|&(appeared, at)| ms(at - appeared)).collect();
            delays.sort_by(f64::total_cmp);
            let gaps: Vec<Duration> = mine.windows(2).map(|w| w[1].1 - w[0].1).collect();
            Burst {
                fps: mine.len() as f64 / MOTION.as_secs_f64(),
                start: early as f64 / START.as_secs_f64(),
                gap: gaps.iter().copied().max().map_or(f64::MAX, ms),
                held: 100. * gaps.iter().filter(|&&g| g > held_after).count() as f64 / gaps.len().max(1) as f64,
                mean: delays.iter().sum::<f64>() / delays.len().max(1) as f64,
                p95: delays.get((delays.len() * 95).div_ceil(100).saturating_sub(1)).copied().unwrap_or(f64::MAX),
                worst: delays.last().copied().unwrap_or(f64::MAX),
            }
        })
        .collect()
}

/// Where in each motion the viewer waited long, and the slow encodes.
fn trace(script: &Script, shown: &[(usize, Instant)], calls: &Calls) {
    let ms = |d: Duration| d.as_secs_f64() * 1000.;
    let encodes = calls.0.lock().unwrap();
    for (i, (b0, b1)) in script.bursts().into_iter().enumerate() {
        let mine: Vec<_> = shown.iter().filter(|&&(id, _)| (b0..b1).contains(&script.appeared(id))).collect();
        let before: Vec<_> = encodes
            .iter()
            .filter(|c| c.0 < b0 && c.0 > b0 - STILL)
            .map(|c| format!("{}ms:{}B", ms(b0 - c.0) as u32, c.2))
            .collect();
        println!("  trace {}: encodes in the still before (time before motion: size): {}", i + 1, before.join(" "));
        let mut line = format!("  trace {}: first after {:.1} ms;", i + 1, mine.first().map_or(-1., |s| ms(s.1 - b0)));
        let mut around = Vec::new();
        for w in mine.windows(2) {
            let gap = w[1].1 - w[0].1;
            if gap > refresh() * 5 / 2 {
                line += &format!(" gap {:.0}@{:.0}", ms(gap), ms(w[1].1 - b0));
                // The encodes that ended from just before the gap to its end.
                let calls: Vec<_> = encodes
                    .iter()
                    .filter(|c| c.0 + refresh() >= w[0].1 && c.0 <= w[1].1)
                    .map(|c| format!("{:.0}ms/{}KB@{:.0}", ms(c.1), c.2 / 1024, ms(c.0 - b0)))
                    .collect();
                around.push(format!("[{:.0}: {}]", ms(w[1].1 - b0), calls.join(" ")));
            }
        }
        if !around.is_empty() {
            println!("  trace {}: encodes around gaps {}", i + 1, around.join(" "));
        }
        line += " | first calls";
        for &(end, took, bytes, engine) in encodes.iter().filter(|c| c.0 >= b0).take(8) {
            let pending = if engine == Engine::Unknown { "p" } else { "" };
            line += &format!(" {pending}{:.0}ms/{}KB@{:.0}", ms(took), bytes / 1024, ms(end - b0));
        }
        let keys: Vec<_> = calls
            .2
            .lock()
            .unwrap()
            .iter()
            .filter(|&&t| t >= b0 - STILL && t < b1)
            .map(|&t| ms(t - b0) as i64)
            .collect();
        println!("{line} | keyframes asked at {keys:?}");
    }
}

#[test]
#[ignore = "loopback TCP and this computer's H.264 encoder and decoder"]
fn motion_start() {
    let page = page();
    assert_eq!(
        read_stamp(&{
            let mut f = page.clone();
            stamp(&mut f, 0xa5c);
            f
        }),
        0xa5c
    );
    // MOTION_START_CODEC=real uses this computer's codecs; otherwise one
    // that stands in for a hardware codec at these times.
    // (name, codec, bar: frames shown a second over the motion and over
    // its first 300 ms, longest gap and worst delay in ms, each the median
    // of the six animations: the stand-ins keep time with the computer's
    // clock, which a busy computer stretches now and then). Only stand-ins
    // have bars: real codecs vary with the computer's state.
    type Bar = Option<[f64; 4]>;
    let codecs: Vec<(&str, Option<Synthetic>, Bar)> = if std::env::var("MOTION_START_CODEC").as_deref() == Ok("real") {
        vec![("this computer's codecs", None, None)]
    } else {
        vec![
            (
                "hardware-like, warm",
                Some(Synthetic { encode: 3., decode: 2.5, cold: 1., kb: 40. }),
                Some([115., 112., 20., 22.]),
            ),
            (
                "hardware-like, clocks wake after stillness",
                Some(Synthetic { encode: 3., decode: 2.5, cold: 4., kb: 40. }),
                Some([115., 112., 20., 22.]),
            ),
            (
                "hardware-like, near 90 fps",
                Some(Synthetic { encode: 9., decode: 3., cold: 1.5, kb: 60. }),
                Some([84., 80., 25., 32.]),
            ),
        ]
    };
    let modes: Vec<Adaptive> = match std::env::var("MOTION_START_MODES").as_deref() {
        Ok("detail") => vec![Adaptive::Detail],
        Ok("motion") => vec![Adaptive::Motion],
        _ => vec![Adaptive::Detail, Adaptive::Motion, Adaptive::Off],
    };
    // MOTION_START_CONTENT=scroll or window; both by default.
    let contents: Vec<bool> = match std::env::var("MOTION_START_CONTENT").as_deref() {
        Ok("scroll") => vec![false],
        Ok("window") => vec![true],
        _ => vec![false, true],
    };
    // MOTION_START_RATE=fixed (120 chosen by number) or auto (the Smooth
    // profile, which adapts); both by default. Only the fixed rate has bars.
    let rates: Vec<bool> = match std::env::var("MOTION_START_RATE").as_deref() {
        Ok("fixed") => vec![true],
        Ok("auto") => vec![false],
        _ => vec![true, false],
    };
    let mut missed = Vec::new();
    for (name, synthetic, bar) in codecs {
        for window in contents.iter().copied() {
            for (adaptive, fixed) in modes.iter().flat_map(|&m| rates.iter().map(move |&f| (m, f))) {
                let bar = bar.filter(|_| fixed);
                let rate = if fixed { "Smooth, fixed 120" } else { "Smooth, auto" };
                println!("== {name}, {}, {rate}", if window { "a window dragged" } else { "a page scrolled" });
                // Still until the clock is set below.
                let script = Arc::new(Script {
                    start: Mutex::new(Instant::now() + Duration::from_secs(3600)),
                    page: page.clone(),
                    window,
                });
                let local = Arc::new(Local {
                    script: script.clone(),
                    memory: MemoryScreens::new(),
                    sink: Arc::default(),
                    codecs: otherdesk_platform::system_screens().unwrap(),
                    encodes: Arc::default(),
                    decodes: Arc::default(),
                    synthetic,
                });
                let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
                let desktops = MemoryDesktops::new(&["Main", "Host"]);
                let node = |home, name: &str| {
                    Node::start(
                        NodeConfig {
                            name: name.to_owned(),
                            home,
                            port: Some(0),
                            discovery: false,
                            local_only: true,
                            clipboard: None,
                            screens: Some(local.clone()),
                            desktops: Some(Box::new(desktops.clone())),
                            mounter: None,
                            updater: None,
                        },
                        |_| {},
                    )
                    .unwrap()
                };
                let a = node(ha.path().to_owned(), "watcher");
                let b = node(hb.path().to_owned(), "host");
                let mut settings = a.settings();
                settings.stream.sound = false;
                // Smooth either way (one video stream, 120 fps): Auto adapts,
                // 120 chosen by number is fixed.
                settings.stream.set_profile(otherdesk_proto::StreamProfile::Smooth);
                if fixed {
                    settings.stream.fps = otherdesk_proto::FrameRate::Fps120;
                }
                settings.stream.adaptive = adaptive;
                a.set_settings(settings).unwrap();
                pair(&a, &b);
                a.set_desktop(&desktops.id(1), Some(b.id())).unwrap();
                desktops.switch_to(1);
                wait_for("first picture", || !local.sink.0.lock().unwrap().is_empty());
                // The session starts on a still screen; the first motion comes a
                // second later.
                *script.start.lock().unwrap() = Instant::now();
                std::thread::sleep(script.end().saturating_duration_since(Instant::now()) + Duration::from_millis(300));
                let shown = local.sink.0.lock().unwrap().clone();
                let every = local.sink.1.lock().unwrap().clone();
                desktops.switch_to(0);
                a.set_desktop(&desktops.id(1), None).unwrap();

                println!("{adaptive:?}: {} pictures shown", shown.len());
                println!("  encode: {}", summary(&local.encodes));
                println!("  decode: {}", summary(&local.decodes));
                println!(
                    "  {:<8} {:>7} {:>7} {:>8} {:>7} {:>8} {:>8} {:>8}",
                    "motion", "fps", "start", "gap ms", "held%", "mean ms", "p95 ms", "max ms"
                );
                if std::env::var_os("MOTION_START_TRACE").is_some() {
                    if let Some(first) = local.encodes.0.lock().unwrap().first() {
                        let start = *script.start.lock().unwrap();
                        println!("  still screen from {} ms", start.saturating_duration_since(first.0).as_millis());
                    }
                    trace(&script, &shown, &local.encodes);
                }
                let bursts = measure(&script, &shown);
                for (i, burst) in bursts.iter().enumerate() {
                    println!(
                        "  {:<8} {:>7.1} {:>7.1} {:>8.1} {:>7.1} {:>8.1} {:>8.1} {:>8.1}",
                        i + 1,
                        burst.fps,
                        burst.start,
                        burst.gap,
                        burst.held,
                        burst.mean,
                        burst.p95,
                        burst.worst
                    );
                }
                let median = |f: fn(&Burst) -> f64| {
                    let mut v: Vec<f64> = bursts.iter().map(f).collect();
                    v.sort_by(f64::total_cmp);
                    (v[(v.len() - 1) / 2] + v[v.len() / 2]) / 2.
                };
                let got = [median(|b| b.fps), median(|b| b.start), median(|b| b.gap), median(|b| b.worst)];
                // Pictures shown a second on the still screen, repeats
                // too, leaving the first 200 ms after each motion.
                let mut since = script.start() + Duration::from_millis(200);
                let (mut count, mut span) = (0, Duration::ZERO);
                for (b0, b1) in script.bursts() {
                    count += every.iter().filter(|&&t| t >= since && t < b0).count();
                    span += b0.saturating_duration_since(since);
                    since = b1 + Duration::from_millis(200);
                }
                let still = count as f64 / span.as_secs_f64();
                println!("  still screen: {still:.1} pictures shown a second");
                if let Some(bar) = bar {
                    println!("  median   {:>7.1} {:>7.1} {:>8.1} {:>34.1}", got[0], got[1], got[2], got[3]);
                    if got[0] < bar[0] || got[1] < bar[1] || got[2] > bar[2] || got[3] > bar[3] {
                        missed.push(format!("{name}, {adaptive:?}, {rate}, window {window}: {got:?} against {bar:?}"));
                    }
                    // A fixed rate holds on a still screen as well as in
                    // motion (an encoder too slow for 120 limits both).
                    if still < bar[0] {
                        missed.push(format!("{name}, {adaptive:?}, {rate}, window {window}: {still:.1} fps still"));
                    }
                }
            }
        }
    }
    assert!(missed.is_empty(), "missed the bar: {missed:#?}");
}

/// The encoder alone, after a still second: how long the first moving
/// pictures take and when they come out, with the quantizer changes the
/// sender makes and without them, kept busy while still or not.
///
/// cargo test --release -p otherdesk-core --lib -- --ignored --nocapture encoder_after_stillness
#[test]
#[ignore = "this computer's H.264 encoder"]
fn encoder_after_stillness() {
    let screens = otherdesk_platform::system_screens().unwrap();
    let options = VideoOptions {
        format: VideoFormat { codec: VideoCodec::H264, full_chroma: false },
        rate: otherdesk_platform::Rate::Quality { qp: 18 },
        still_qp: 4,
    };
    let page = page();
    let picture = |id: usize| {
        let mut frame = page.clone();
        let stride = WIDTH as usize * 4;
        let top = 2 * SQUARE * stride;
        frame.bgra[top..].rotate_left((id * 3 % (HEIGHT as usize - 2 * SQUARE)) * stride);
        stamp(&mut frame, id);
        frame
    };
    let ms = |d: Duration| d.as_secs_f64() * 1000.;
    // (name, change quantizers as the sender does, keep busy while still every, stillness)
    let variants: [(&str, bool, Option<Duration>, Duration); 4] = [
        ("as the sender does", true, None, STILL),
        ("no quantizer changes", false, None, STILL),
        ("busy every 100 ms while still", true, Some(Duration::from_millis(100)), STILL),
        ("warm (still for 50 ms)", true, None, Duration::from_millis(50)),
    ];
    for (name, change, busy, still) in variants {
        let mut enc = screens.encoder(WIDTH, HEIGHT, &options).unwrap();
        println!("== {name} ({:?})", enc.engine());
        let mut id = 0;
        let mut outputs = 0usize;
        let encode = |enc: &mut Box<dyn Encoder>, id: usize, key: bool| {
            let start = Instant::now();
            let data = enc.encode(&picture(id), key).unwrap();
            let took = start.elapsed();
            let extra = enc.pending().unwrap();
            (took, data.len() + extra.len(), !data.is_empty() as usize + !extra.is_empty() as usize)
        };
        encode(&mut enc, id, true);
        for cycle in 0..5 {
            // The last moving picture made sharper three times, then still.
            if change {
                enc.sharpen(true);
                enc.set_qp(4);
            }
            for _ in 0..REFINE {
                std::thread::sleep(Duration::from_millis(30));
                outputs += encode(&mut enc, id, false).2;
            }
            let until = Instant::now() + still;
            while Instant::now() < until {
                let step = busy.unwrap_or(still).min(until - Instant::now());
                std::thread::sleep(step);
                if busy.is_some() && Instant::now() < until {
                    outputs += encode(&mut enc, id, false).2;
                }
            }
            if change {
                enc.sharpen(false);
                enc.set_qp(18);
            }
            let start = Instant::now();
            let mut line = format!("  {}:", cycle + 1);
            let mut late = Duration::ZERO;
            for n in 0..30u32 {
                let due = start + refresh() * n;
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                late = late.max(Instant::now() - due);
                id += 1;
                let (took, bytes, out) = encode(&mut enc, id, false);
                outputs += out;
                if n < 8 {
                    line += &format!(" {:.1}ms/{}KB{}", ms(took), bytes / 1024, if out == 0 { "(held)" } else { "" });
                }
            }
            println!("{line} | latest start {:.1} ms behind", ms(late));
        }
        assert!(outputs > 0, "the encoder gave nothing");
    }
}

/// Whether this computer's encoder is slower when it is asked for fewer
/// pictures a second: a GPU lowers its clocks when it has less to do.
///
/// cargo test --release -p otherdesk-core --lib -- --ignored --nocapture encoder_at_each_rate
#[test]
#[ignore = "this computer's H.264 encoder"]
fn encoder_at_each_rate() {
    let screens = otherdesk_platform::system_screens().unwrap();
    let options = VideoOptions {
        format: VideoFormat { codec: VideoCodec::H264, full_chroma: false },
        rate: otherdesk_platform::Rate::Quality { qp: 18 },
        still_qp: 4,
    };
    let page = page();
    let stride = WIDTH as usize * 4;
    let mut enc = screens.encoder(WIDTH, HEIGHT, &options).unwrap();
    println!("== {:?}", enc.engine());
    let mut id = 0usize;
    for round in 0..3 {
        for fps in [120u32, 90, 60, 120] {
            let period = Duration::from_secs(1) / fps;
            let mut times = Vec::new();
            let until = Instant::now() + Duration::from_secs(2);
            let mut next = Instant::now();
            while Instant::now() < until {
                id += 1;
                let mut frame = page.clone();
                frame.bgra[2 * SQUARE * stride..].rotate_left((id * 3 % (HEIGHT as usize - 2 * SQUARE)) * stride);
                // Until the picture comes out.
                let start = Instant::now();
                let mut data = enc.encode(&frame, false).unwrap();
                while data.is_empty() && start.elapsed() < Duration::from_millis(200) {
                    std::thread::sleep(Duration::from_micros(200));
                    data = enc.pending().unwrap();
                }
                times.push(start.elapsed().as_secs_f64() * 1000.);
                next += period;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
            // The last second, once the clocks have settled.
            let mut last = times.split_off(times.len() / 2);
            last.sort_by(f64::total_cmp);
            println!(
                "  round {} at {fps} fps: p50 {:.1} p90 {:.1} ms",
                round + 1,
                last[last.len() / 2],
                last[last.len() * 9 / 10]
            );
        }
    }
}

/// Slots a fixed rate gets from this computer's own screen capture, as
/// 0.6.0 waited (in the capture, skipping a slot after a late picture)
/// and as it waits now.
#[test]
#[ignore = "this computer's screen capture"]
fn fixed_slots_on_this_screen() {
    let screens = otherdesk_platform::system_screens().unwrap();
    let mut capture = screens.capture(None).unwrap();
    // As with a hardware encoder: the picture stays on the GPU.
    capture.set_gpu(true);
    let wake = timing::Wake::default();
    for fps in [30u32, 60, 120] {
        let gap = Duration::from_secs(1) / fps;
        for precise in [false, true] {
            let begin = Instant::now();
            let mut pace = timing::Pacer::new(begin);
            let (mut slots, mut pictures, mut late) = (0u32, 0u32, Duration::ZERO);
            while begin.elapsed() < Duration::from_secs(2) {
                // As the sender's own wait does, before each slot.
                while Instant::now() < pace.deadline() {
                    wake.wait(pace.deadline().saturating_duration_since(Instant::now()));
                }
                let slot_end = pace.deadline() + gap;
                let changed = if precise {
                    next_by(capture.as_mut(), slot_end, &wake).unwrap()
                } else {
                    capture.next(slot_end.saturating_duration_since(Instant::now())).unwrap()
                };
                let end = Instant::now();
                pictures += u32::from(changed);
                if !changed {
                    late = late.max(end.saturating_duration_since(slot_end));
                }
                if precise {
                    pace.due(fixed_next(slot_end, end, gap));
                } else if changed {
                    pace.advance(end, gap);
                } else {
                    pace.due(end);
                }
                slots += 1;
            }
            let secs = begin.elapsed().as_secs_f64();
            println!(
                "{fps} fps, {}: {:.1} slots a second ({:.1} new pictures), {:.1} ms late at most",
                if precise { "now" } else { "0.6.0" },
                f64::from(slots) / secs,
                f64::from(pictures) / secs,
                late.as_secs_f64() * 1000.
            );
        }
    }
}
