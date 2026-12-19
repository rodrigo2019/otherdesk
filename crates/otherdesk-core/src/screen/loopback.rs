//! Exercise two paired nodes on localhost. Only the codecs use the OS.
//! Synthetic source and in-memory viewer, no screen or input access.
use super::*;
use crate::node::{
    Node, NodeConfig,
    tests::{pair, wait_for},
};
use otherdesk_platform::{InputInjector, InputSink, MemoryDesktops, MemoryScreens, Result as PlatformResult};

#[derive(Default)]
struct Sink(Mutex<Vec<(usize, Instant)>>);

impl Viewer for Sink {
    fn show(&self, frame: Frame) {
        let time = Instant::now();
        // Read a frame counter from the centres of eight large monochrome
        // squares, which survive the video round trip.
        let mut id = 0;
        for bit in 0..8 {
            let at = (8 * frame.width as usize + bit * 16 + 8) * 4;
            if frame.bgra[at] > 127 {
                id |= 1 << bit;
            }
        }
        let mut received = self.0.lock().unwrap();
        if received.last().is_none_or(|r| r.0 != id) {
            received.push((id, time));
        }
    }
    fn status(&self, _: &str) {}
    fn set_input(&self, _: Option<InputSink>) {}
}

struct Inspect(Box<dyn Decoder>, Arc<std::sync::atomic::AtomicUsize>);

impl Decoder for Inspect {
    fn decode(&mut self, data: &[u8], w: u32, h: u32) -> PlatformResult<Option<Frame>> {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.decode(data, w, h)
    }
}

struct Local {
    packets: Arc<std::sync::atomic::AtomicUsize>,
    source: MemoryScreens,
    sink: Arc<Sink>,
    codecs: Arc<dyn Screens>,
}

impl Screens for Local {
    fn capture(&self, monitor: Option<usize>) -> PlatformResult<Box<dyn Capture>> {
        self.source.capture(monitor)
    }
    fn encoder(&self, w: u32, h: u32, options: &VideoOptions) -> PlatformResult<Box<dyn Encoder>> {
        self.codecs.encoder(w, h, options)
    }
    fn decoder(&self, format: VideoFormat) -> PlatformResult<Box<dyn Decoder>> {
        println!("decoder {format:?}");
        Ok(Box::new(Inspect(self.codecs.decoder(format)?, self.packets.clone())))
    }
    fn viewer(&self, _: &str, _: Option<&DesktopId>) -> PlatformResult<Arc<dyn Viewer>> {
        Ok(self.sink.clone())
    }
    fn injector(&self) -> PlatformResult<Box<dyn InputInjector>> {
        self.source.injector()
    }
}

fn sample(src: &Frame, id: usize) -> Frame {
    let mut f = src.clone();
    let stride = f.width as usize * 4;
    let margin = f.height as usize / 10;
    let y = (20 * (id / 4) + [0, 4, 9, 15][id % 4]) % (f.height as usize - 2 * margin);
    f.bgra[margin * stride..(f.height as usize - margin) * stride].rotate_left(y * stride);
    for row in f.bgra.chunks_exact_mut(stride).take(16) {
        for bit in 0..8 {
            row[bit * 64..bit * 64 + 64].fill(if id & (1 << bit) == 0 { 0 } else { 255 });
        }
    }
    f
}

#[test]
#[ignore = "requires OTHERDESK_BENCH_SCREEN, loopback TCP and Windows H.264"]
fn adaptive_loopback() {
    let bytes = std::fs::read(std::env::var_os("OTHERDESK_BENCH_SCREEN").expect("PNG required")).unwrap();
    let src = decode_png(&bytes, (4096, 4096), 128 * 1024 * 1024).unwrap();
    assert!(scroll::supported(&src) && src.width.is_multiple_of(2) && src.height.is_multiple_of(2));
    for adaptive in [Adaptive::Off, Adaptive::Detail, Adaptive::Detail, Adaptive::Off] {
        let local = Arc::new(Local {
            packets: Arc::default(),
            source: MemoryScreens::new(),
            sink: Arc::default(),
            codecs: otherdesk_platform::system_screens().unwrap(),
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
        settings.stream.adaptive = adaptive;
        settings.stream.sound = false;
        a.set_settings(settings).unwrap();
        pair(&a, &b);
        local.source.set_screen(sample(&src, 0));
        a.set_desktop(&desktops.id(1), Some(b.id())).unwrap();
        desktops.switch_to(1);
        wait_for("first picture", || !local.sink.0.lock().unwrap().is_empty());
        std::thread::sleep(Duration::from_millis(750));
        const N: usize = 240;
        local.packets.store(0, Ordering::Relaxed);
        let start = Instant::now();
        let mut sent = vec![start];
        for id in 1..=N {
            let frame = sample(&src, id);
            let target = start + Duration::from_secs_f64(id as f64 / 60.);
            std::thread::sleep(target.saturating_duration_since(Instant::now()));
            sent.push(Instant::now());
            local.source.set_screen(frame);
        }
        wait_for("last picture", || local.sink.0.lock().unwrap().last().is_some_and(|r| r.0 == N));
        let times = local.sink.0.lock().unwrap().clone();
        assert_eq!(times[0].0, 0);
        assert!(times.windows(2).all(|w| w[0].0 < w[1].0));
        let mut delays: Vec<_> = times[1..].iter().map(|&(id, t)| t - sent[id]).collect();
        delays.sort_unstable();
        let count = delays.len();
        println!(
            "{adaptive:?}: {count}/{N} unique frames, {} video packets, {:.1} fps, p50 {:?}, p95 {:?}, max {:?}",
            local.packets.load(Ordering::Relaxed),
            count as f64 / times.last().unwrap().1.duration_since(start).as_secs_f64(),
            delays[count / 2],
            delays[(count * 95).div_ceil(100) - 1],
            delays[count - 1]
        );
        desktops.switch_to(0);
        a.set_desktop(&desktops.id(1), None).unwrap();
    }
}
